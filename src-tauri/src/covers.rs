//! Direct cover delivery: the image URL carries its source, and a cache miss
//! downloads it in the asynchronous protocol handler. A bounded in-memory LRU
//! cache serves hot thumbnails without disk syscalls, backed by the validated
//! on-disk cover cache.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha1::{Digest, Sha1};
use tauri::http::{Request, Response};

use crate::app::data_dir;

type FetchLocks = HashMap<String, Arc<tokio::sync::Mutex<()>>>;

fn fetch_locks() -> &'static parking_lot::Mutex<FetchLocks> {
    static LOCKS: LazyLock<parking_lot::Mutex<FetchLocks>> =
        LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));
    &LOCKS
}

/// Only simultaneous requests share a lock; finished keys hold no memory.
struct ActiveFetch<'a> {
    key: &'a str,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl<'a> ActiveFetch<'a> {
    fn new(key: &'a str) -> Self {
        let mut locks = fetch_locks().lock();
        let lock = match locks.get(key) {
            Some(lock) => lock.clone(),
            None => {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(key.to_owned(), lock.clone());
                lock
            }
        };
        Self { key, lock }
    }
}

impl Drop for ActiveFetch<'_> {
    fn drop(&mut self) {
        let mut locks = fetch_locks().lock();
        if Arc::strong_count(&self.lock) == 2 {
            locks.remove(self.key);
        }
    }
}

const CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
const COVER_FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const COVER_CACHE_MAGIC: &[u8; 8] = b"SPTCOV02";
const COVER_CACHE_HEADER: usize = 16;
const MAX_COVER_BYTES: usize = 10 * 1024 * 1024;
const COVER_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
const COVER_CACHE_PRUNE_TARGET: u64 = 224 * 1024 * 1024;
const UNINITIALIZED_CACHE_SIZE: u64 = u64::MAX;
const THUMB_JPEG_QUALITY: u8 = 88;
const HTTP_CONCURRENCY: usize = 16;
const MEMORY_CACHE_MAX_BYTES: usize = 12 * 1024 * 1024;

/// Running byte estimate of the cover cache directory. Initialized lazily on
/// the first write so startup pays zero directory walks, and avoids scanning
/// thousands of files until the estimate exceeds [`COVER_CACHE_MAX_BYTES`].
static ESTIMATED_CACHE_BYTES: AtomicU64 = AtomicU64::new(UNINITIALIZED_CACHE_SIZE);
static PRUNE_RUNNING: AtomicBool = AtomicBool::new(false);
static COVERS_DIR: OnceLock<PathBuf> = OnceLock::new();
static PRODUCTION_COVER_DIR: OnceLock<PathBuf> = OnceLock::new();

fn production_covers_dir() -> &'static Path {
    COVERS_DIR
        .get_or_init(|| data_dir().join("covers"))
        .as_path()
}

fn http_semaphore() -> &'static tokio::sync::Semaphore {
    static SEMAPHORE: LazyLock<tokio::sync::Semaphore> =
        LazyLock::new(|| tokio::sync::Semaphore::new(HTTP_CONCURRENCY));
    &SEMAPHORE
}

struct BlockingSemaphore {
    available: StdMutex<usize>,
    ready: Condvar,
}

struct BlockingPermit<'a> {
    semaphore: &'a BlockingSemaphore,
}

impl BlockingSemaphore {
    fn new(permits: usize) -> Self {
        Self {
            available: StdMutex::new(permits),
            ready: Condvar::new(),
        }
    }

    fn acquire(&self) -> BlockingPermit<'_> {
        let mut available = self.available.lock().unwrap_or_else(|e| e.into_inner());
        while *available == 0 {
            available = self.ready.wait(available).unwrap_or_else(|e| e.into_inner());
        }
        *available -= 1;
        BlockingPermit { semaphore: self }
    }
}

impl Drop for BlockingPermit<'_> {
    fn drop(&mut self) {
        let mut available = self
            .semaphore
            .available
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *available += 1;
        self.semaphore.ready.notify_one();
    }
}

fn resize_semaphore() -> &'static BlockingSemaphore {
    static SEMAPHORE: LazyLock<BlockingSemaphore> = LazyLock::new(|| {
        let permits = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(2);
        BlockingSemaphore::new(permits)
    });
    &SEMAPHORE
}

struct MemoryCache {
    entries: HashMap<Arc<str>, (Arc<[u8]>, u64)>,
    order: BTreeMap<u64, Arc<str>>,
    total_bytes: usize,
    max_bytes: usize,
    clock: u64,
}

impl MemoryCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            total_bytes: 0,
            max_bytes,
            clock: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<[u8]>> {
        let (bytes, tick) = self.entries.get_mut(key)?;
        let old_tick = *tick;
        self.clock += 1;
        *tick = self.clock;
        let result = Arc::clone(bytes);
        if let Some(arc_key) = self.order.remove(&old_tick) {
            self.order.insert(self.clock, arc_key);
        }
        Some(result)
    }

    fn insert(&mut self, key: &str, bytes: Arc<[u8]>) {
        let len = bytes.len();
        if len > self.max_bytes {
            return;
        }
        if let Some((old_bytes, old_tick)) = self.entries.remove(key) {
            self.order.remove(&old_tick);
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes.len());
        }
        while self.total_bytes.saturating_add(len) > self.max_bytes {
            let Some((_, oldest_key)) = self.order.pop_first() else {
                break;
            };
            if let Some((evicted, _)) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
            }
        }
        self.clock += 1;
        let arc_key: Arc<str> = Arc::from(key);
        self.order.insert(self.clock, Arc::clone(&arc_key));
        self.entries.insert(arc_key, (bytes, self.clock));
        self.total_bytes = self.total_bytes.saturating_add(len);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }
}

fn memory_cache() -> &'static parking_lot::Mutex<MemoryCache> {
    static CACHE: LazyLock<parking_lot::Mutex<MemoryCache>> =
        LazyLock::new(|| parking_lot::Mutex::new(MemoryCache::new(MEMORY_CACHE_MAX_BYTES)));
    &CACHE
}

fn memory_cache_get(key: &str) -> Option<Arc<[u8]>> {
    memory_cache().lock().get(key)
}

fn memory_cache_insert(key: &str, bytes: Arc<[u8]>) {
    memory_cache().lock().insert(key, bytes);
}

/// Drops all in-memory cover thumbnails (called when clearing the cover cache).
pub(crate) fn clear_memory_cache() {
    memory_cache().lock().clear();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoverBucket {
    Full,
    W96,
    W320,
}

impl CoverBucket {
    fn from_query(query: Option<&str>) -> Self {
        let Some(query) = query else {
            return Self::Full;
        };
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == "w" {
                return match value.as_ref() {
                    "96" => Self::W96,
                    "320" => Self::W320,
                    _ => Self::Full,
                };
            }
        }
        Self::Full
    }

    fn max_dim(self) -> Option<u32> {
        match self {
            Self::Full => None,
            Self::W96 => Some(96),
            Self::W320 => Some(320),
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Full => "",
            Self::W96 => "_w96",
            Self::W320 => "_w320",
        }
    }
}

/// Resets the cover cache size estimate after an explicit cache clear.
pub fn reset_cache_size_estimate(cleared: bool) {
    ESTIMATED_CACHE_BYTES.store(
        if cleared { 0 } else { UNINITIALIZED_CACHE_SIZE },
        Ordering::Release,
    );
}

fn ensure_cover_dir(parent: &Path) -> std::io::Result<()> {
    if PRODUCTION_COVER_DIR.get().is_some_and(|dir| dir == parent) {
        return Ok(());
    }
    std::fs::create_dir_all(parent)?;
    if parent == production_covers_dir() {
        let _ = PRODUCTION_COVER_DIR.set(parent.to_path_buf());
    }
    Ok(())
}

fn record_cache_remove(removed_bytes: u64) {
    let _ = ESTIMATED_CACHE_BYTES.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
        (current != UNINITIALIZED_CACHE_SIZE).then(|| current.saturating_sub(removed_bytes))
    });
}

fn is_allowed_cover_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.strip_suffix(".scdn.co").is_some_and(|prefix| !prefix.is_empty())
        || host.strip_suffix(".spotifycdn.com").is_some_and(|prefix| !prefix.is_empty())
}

fn validate_cover_url(parsed: &url::Url) -> Result<(), String> {
    if parsed.scheme() != "https" {
        return Err("cover source must be an HTTPS URL".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return Err("cover source URL contains unsupported credentials or port".to_owned());
    }
    let Some(host) = parsed.host_str() else {
        return Err("cover source URL has no host".to_owned());
    };
    if !is_allowed_cover_host(host) {
        return Err("cover source host is not an allowed Spotify CDN".to_owned());
    }
    Ok(())
}

fn http_client() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(COVER_FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 3 {
                    attempt.error("too many cover redirects")
                } else if let Err(reason) = validate_cover_url(attempt.url()) {
                    attempt.error(reason)
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .expect("default cover HTTP client configuration is valid")
    });
    &CLIENT
}

fn cache_key(url: &str) -> String {
    format!("{:x}", Sha1::digest(url.as_bytes()))
}

fn source_url(uri: &tauri::http::Uri) -> Result<String, String> {
    // convertFileSrc encodes the complete source as one path segment. Decode
    // that segment once; encoded '+' and '&' remain part of the source URL.
    let encoded = uri.path().trim_start_matches('/');
    let source = url::form_urlencoded::parse(encoded.as_bytes())
        .next()
        .map(|(source, _)| source.into_owned())
        .ok_or_else(|| "cover source is missing".to_owned())?;
    let parsed = url::Url::parse(&source).map_err(|error| error.to_string())?;
    validate_cover_url(&parsed)?;
    Ok(source)
}

fn cached_image(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let (valid_bytes, file_len) = {
        let mut file = std::fs::File::open(path).ok()?;
        let file_len = file.metadata().ok()?.len();
        let body = (|| -> Option<Vec<u8>> {
            if file_len < COVER_CACHE_HEADER as u64 {
                return None;
            }
            let mut header = [0u8; COVER_CACHE_HEADER];
            file.read_exact(&mut header).ok()?;
            if &header[..8] != COVER_CACHE_MAGIC {
                return None;
            }
            let expected_len =
                u64::from_le_bytes(header[8..COVER_CACHE_HEADER].try_into().ok()?);
            if expected_len > MAX_COVER_BYTES as u64
                || expected_len.checked_add(COVER_CACHE_HEADER as u64) != Some(file_len)
            {
                return None;
            }
            let mut body = vec![0u8; expected_len as usize];
            file.read_exact(&mut body).ok()?;
            sniff_content_type(&body)?;
            Some(body)
        })();
        (body, file_len)
    };
    if let Some(body) = valid_bytes {
        Some(body)
    } else {
        if std::fs::remove_file(path).is_ok() {
            record_cache_remove(file_len);
        }
        None
    }
}

fn write_cover(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_cover_with(path, bytes, |source, destination| {
        renderer_engine::atomic::replace_file_atomically(source, destination, false)
    })?;
    if let Some(parent) = path.parent() {
        maybe_schedule_prune(parent.to_path_buf(), (bytes.len() + COVER_CACHE_HEADER) as u64);
    }
    Ok(())
}

fn maybe_schedule_prune(dir: PathBuf, written_bytes: u64) {
    let needs_scan = match ESTIMATED_CACHE_BYTES.fetch_update(
        Ordering::AcqRel,
        Ordering::Acquire,
        |current| {
            (current != UNINITIALIZED_CACHE_SIZE)
                .then(|| current.saturating_add(written_bytes).min(UNINITIALIZED_CACHE_SIZE - 1))
        },
    ) {
        Ok(previous) => previous.saturating_add(written_bytes) > COVER_CACHE_MAX_BYTES,
        Err(_) => true,
    };
    if !needs_scan {
        return;
    }
    if PRUNE_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || {
            struct Guard;
            impl Drop for Guard {
                fn drop(&mut self) {
                    PRUNE_RUNNING.store(false, Ordering::Release);
                }
            }
            let _guard = Guard;
            if let Some(total) = prune_cover_cache(&dir, COVER_CACHE_MAX_BYTES, COVER_CACHE_PRUNE_TARGET) {
                ESTIMATED_CACHE_BYTES.store(total.min(UNINITIALIZED_CACHE_SIZE - 1), Ordering::Release);
            }
        });
    } else {
        PRUNE_RUNNING.store(false, Ordering::Release);
    }
}

fn prune_cover_cache(dir: &Path, max_bytes: u64, target_bytes: u64) -> Option<u64> {
    let Ok(entries) = std::fs::read_dir(dir) else { return None; };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue; };
        if !kind.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "tmp") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else { continue; };
        let len = metadata.len();
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        total = total.saturating_add(len);
        files.push((path, len, modified));
    }
    if total <= max_bytes {
        return Some(total);
    }
    files.sort_by_key(|(_, _, modified)| *modified);
    for (path, len, _) in files {
        if total <= target_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
    Some(total)
}

fn png_has_iend(bytes: &[u8]) -> bool {
    if bytes.len() < 8 + 12 {
        return false;
    }
    let mut offset = 8usize;
    while let Some(header) = bytes.get(offset..offset + 8) {
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let chunk_type = &header[4..8];
        let Some(next) = offset.checked_add(12).and_then(|end| end.checked_add(length)) else {
            return false;
        };
        if next > bytes.len() {
            return false;
        }
        if chunk_type == b"IEND" {
            return true;
        }
        offset = next;
    }
    false
}

/// Validates image magic, header dimensions, and container completeness without
/// running full RGBA pixel decompression on every cover cache miss.
fn validate_image_structure(bytes: &[u8]) -> Result<(), String> {
    let Some(content_type) = sniff_content_type(bytes) else {
        return Err("cover source returned a non-image body".to_owned());
    };
    let (width, height) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "cover source returned an invalid image".to_owned())?
        .into_dimensions()
        .map_err(|_| "cover source returned an incomplete or invalid image".to_owned())?;
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return Err("cover source returned invalid image dimensions".to_owned());
    }
    let complete = match content_type {
        "image/png" => png_has_iend(bytes),
        "image/jpeg" => {
            bytes.len() >= 4
                && bytes[bytes.len().saturating_sub(16)..]
                    .windows(2)
                    .any(|pair| pair == [0xFF, 0xD9])
        }
        "image/webp" => {
            bytes.len() >= 12 && {
                let riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                u64::from(riff_size) + 8 <= bytes.len() as u64
            }
        }
        "image/gif" => bytes.len() >= 14 && bytes.last() == Some(&0x3B),
        _ => false,
    };
    if !complete {
        return Err("cover source returned an incomplete or invalid image".to_owned());
    }
    Ok(())
}

fn write_cover_with(
    path: &Path,
    bytes: &[u8],
    replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    use std::io::Write as _;
    let parent = path.parent().expect("cover cache path has a parent");
    ensure_cover_dir(parent).map_err(|error| error.to_string())?;
    // Only complete, decoded downloads are published. The envelope rejects
    // old raw entries and incomplete bodies without decoding every cache hit.
    let temp = path.with_extension("tmp");
    let result = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(COVER_CACHE_MAGIC)?;
        file.write_all(&(bytes.len() as u64).to_le_bytes())?;
        file.write_all(bytes)?;
        drop(file);
        replace(&temp, path)
    })();
    if result.is_err() { let _ = std::fs::remove_file(&temp); }
    result.map_err(|error| format!("could not cache cover: {error}"))
}

async fn download_cover_bytes(source: &str) -> Result<Vec<u8>, String> {
    let _permit = http_semaphore()
        .acquire()
        .await
        .map_err(|_| "cover download semaphore closed".to_owned())?;
    let mut response = http_client()
        .get(source)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?;
    if response.content_length().is_some_and(|len| len > MAX_COVER_BYTES as u64) {
        return Err("cover image exceeds size limit".to_owned());
    }
    let initial_capacity = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(MAX_COVER_BYTES));
    let mut bytes = Vec::with_capacity(initial_capacity);
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if bytes.len().saturating_add(chunk.len()) > MAX_COVER_BYTES {
            return Err("cover image exceeds size limit".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn resize_cover_jpeg(bytes: &[u8], max_dim: u32) -> Result<Option<Vec<u8>>, String> {
    let (width, height) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("could not inspect cover image: {error}"))?
        .into_dimensions()
        .map_err(|error| format!("could not read cover dimensions: {error}"))?;
    if width <= max_dim && height <= max_dim {
        return Ok(None);
    }
    let _permit = resize_semaphore().acquire();
    let decoded = image::load_from_memory(bytes)
        .map_err(|error| format!("could not decode cover image for resize: {error}"))?;
    let resized = decoded.resize(max_dim, max_dim, image::imageops::FilterType::Triangle);
    let rgb = resized.to_rgb8();
    let mut encoded = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, THUMB_JPEG_QUALITY)
        .encode_image(&rgb)
        .map_err(|error| format!("could not encode cover thumbnail: {error}"))?;
    Ok(Some(encoded))
}

fn finalize_bucket_from_full(full: Vec<u8>, thumb_path: &Path, max_dim: u32) -> Vec<u8> {
    match resize_cover_jpeg(&full, max_dim) {
        Ok(Some(resized)) => {
            if let Err(error) = write_cover(thumb_path, &resized) {
                eprintln!("Spotifine: {error}");
            }
            resized
        }
        Ok(None) => {
            // Source is already <= max_dim: persist directly under thumb_path so
            // subsequent requests hit on the first disk probe without re-reading full
            // or re-parsing dimensions.
            if let Err(error) = write_cover(thumb_path, &full) {
                eprintln!("Spotifine: {error}");
            }
            full
        }
        Err(error) => {
            eprintln!("Spotifine: {error}");
            full
        }
    }
}

async fn image_bytes_for_bucket(
    directory: &Path,
    source: &str,
    base_key: &str,
    bucket: CoverBucket,
) -> Result<Arc<[u8]>, String> {
    let etag_key: Cow<'_, str> = match bucket {
        CoverBucket::Full => Cow::Borrowed(base_key),
        _ => Cow::Owned(format!("{base_key}{}", bucket.suffix())),
    };
    if let Some(bytes) = memory_cache_get(&etag_key) {
        return Ok(bytes);
    }

    let active = ActiveFetch::new(&etag_key);
    let _guard = active.lock.lock().await;
    if let Some(bytes) = memory_cache_get(&etag_key) {
        return Ok(bytes);
    }

    let max_dim = bucket.max_dim();
    let full_path = directory.join(base_key);
    let thumb_path = max_dim.map(|_| directory.join(etag_key.as_ref()));

    // Blocking hop 1: probe target bucket on disk; on a thumb miss, also check
    // full_path and resize + persist thumb immediately in the same blocking job.
    let probe_full = full_path.clone();
    let probe_thumb = thumb_path.clone();
    if let Some(bytes) = tokio::task::spawn_blocking(move || match (probe_thumb, max_dim) {
        (Some(thumb_path), Some(max_dim)) => {
            if let Some(thumb) = cached_image(&thumb_path) {
                return Some(thumb);
            }
            cached_image(&probe_full)
                .map(|full| finalize_bucket_from_full(full, &thumb_path, max_dim))
        }
        _ => cached_image(&probe_full),
    })
    .await
    .map_err(|error| error.to_string())?
    {
        let arc: Arc<[u8]> = Arc::from(bytes);
        memory_cache_insert(&etag_key, Arc::clone(&arc));
        return Ok(arc);
    }

    // Deduplicate concurrent downloads of the same source across different buckets
    // (lock ordering is always thumb_key -> base_key, never reversed).
    let base_active = (bucket != CoverBucket::Full).then(|| ActiveFetch::new(base_key));
    let mut base_contended = false;
    let _base_guard = match &base_active {
        Some(active) => match active.lock.try_lock() {
            Ok(guard) => Some(guard),
            Err(_) => {
                base_contended = true;
                Some(active.lock.lock().await)
            }
        },
        None => None,
    };

    if base_contended {
        if let (Some(thumb_path_clone), Some(max_dim)) = (thumb_path.clone(), max_dim) {
            if let Some(full) = memory_cache_get(base_key) {
                let resized = tokio::task::spawn_blocking(move || {
                    finalize_bucket_from_full(full.to_vec(), &thumb_path_clone, max_dim)
                })
                .await
                .map_err(|error| error.to_string())?;
                let arc: Arc<[u8]> = Arc::from(resized);
                memory_cache_insert(&etag_key, Arc::clone(&arc));
                return Ok(arc);
            }
            let retry_full = full_path.clone();
            if let Some(resized) = tokio::task::spawn_blocking(move || {
                cached_image(&retry_full)
                    .map(|full| finalize_bucket_from_full(full, &thumb_path_clone, max_dim))
            })
            .await
            .map_err(|error| error.to_string())?
            {
                let arc: Arc<[u8]> = Arc::from(resized);
                memory_cache_insert(&etag_key, Arc::clone(&arc));
                return Ok(arc);
            }
        }
    }

    let downloaded = download_cover_bytes(source).await?;

    // Blocking hop 2: validate, persist full, and (when resizing) produce + persist thumb.
    let served = tokio::task::spawn_blocking(move || {
        validate_image_structure(&downloaded)?;
        if let Err(error) = write_cover(&full_path, &downloaded) {
            eprintln!("Spotifine: {error}");
        }
        let served = match (thumb_path, max_dim) {
            (Some(thumb_path), Some(max_dim)) => {
                finalize_bucket_from_full(downloaded, &thumb_path, max_dim)
            }
            _ => downloaded,
        };
        Ok::<_, String>(served)
    })
    .await
    .map_err(|error| error.to_string())??;

    let arc: Arc<[u8]> = Arc::from(served);
    memory_cache_insert(&etag_key, Arc::clone(&arc));
    Ok(arc)
}

#[cfg(test)]
async fn image_bytes(directory: &Path, source: &str, key: &str) -> Result<Vec<u8>, String> {
    image_bytes_for_bucket(directory, source, key, CoverBucket::Full)
        .await
        .map(|bytes| bytes.to_vec())
}

/// Fast synchronous check for a `w=320` cover already resident in the in-memory LRU.
#[cfg(windows)]
pub(crate) fn cached_w320_in_memory(url: &str) -> Option<Arc<[u8]>> {
    let parsed = url::Url::parse(url).ok()?;
    validate_cover_url(&parsed).ok()?;
    let key = format!("{}{}", cache_key(url), CoverBucket::W320.suffix());
    memory_cache_get(&key)
}

/// Returns `w=320` cover bytes from the local cover cache (fetching and caching on miss).
#[cfg(windows)]
pub(crate) async fn cached_or_fetch_w320(url: &str) -> Result<Arc<[u8]>, String> {
    let parsed = url::Url::parse(url).map_err(|error| error.to_string())?;
    validate_cover_url(&parsed)?;
    let base_key = cache_key(url);
    image_bytes_for_bucket(production_covers_dir(), url, &base_key, CoverBucket::W320).await
}

fn etag_matches(key: &str, if_none_match: Option<&str>) -> bool {
    let etag = format!("\"{key}\"");
    if_none_match.is_some_and(|value| {
        value.split(',').any(|tag| {
            let tag = tag.trim();
            tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag
        })
    })
}

fn not_modified_response(key: &str) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(304)
        .header("Cache-Control", CACHE_CONTROL)
        .header("ETag", format!("\"{key}\""))
        .header("Access-Control-Allow-Origin", "*")
        .body(Cow::Borrowed(&[][..]))
        .expect("cover 304 response headers are valid")
}

fn image_response(bytes: Vec<u8>, key: &str, if_none_match: Option<&str>) -> Response<Cow<'static, [u8]>> {
    if etag_matches(key, if_none_match) {
        return not_modified_response(key);
    }
    Response::builder()
        .status(200)
        .header("Cache-Control", CACHE_CONTROL)
        .header("ETag", format!("\"{key}\""))
        .header("Access-Control-Allow-Origin", "*")
        .header("Content-Type", sniff_content_type(&bytes).expect("only validated image bytes are served"))
        .body(Cow::Owned(bytes))
        .expect("cover response headers are valid")
}

fn error_response(status: u16, message: String) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(status)
        .header("Cache-Control", "no-store")
        .header("Access-Control-Allow-Origin", "*")
        .body(Cow::Owned(message.into_bytes()))
        .expect("cover error response is valid")
}

pub async fn serve_cover(request: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let source = match source_url(request.uri()) {
        Ok(source) => source,
        Err(error) => return error_response(400, error),
    };
    let base_key = cache_key(&source);
    let bucket = CoverBucket::from_query(request.uri().query());
    let etag_key = format!("{base_key}{}", bucket.suffix());
    let if_none_match = request
        .headers()
        .get("If-None-Match")
        .and_then(|value| value.to_str().ok());
    // Revalidate before reading any cached bytes from disk.
    if etag_matches(&etag_key, if_none_match) {
        return not_modified_response(&etag_key);
    }
    match image_bytes_for_bucket(production_covers_dir(), &source, &base_key, bucket).await {
        Ok(bytes) => image_response(bytes.to_vec(), &etag_key, None),
        Err(error) => error_response(502, error),
    }
}

fn sniff_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_png_color(color: [u8; 4]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(1, 1, image::Rgba(color)))
            .write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    fn test_png() -> Vec<u8> {
        test_png_color([255, 0, 0, 255])
    }

    #[test]
    fn source_urls_round_trip_queries_and_encoded_characters() {
        for source in [
            "https://i.scdn.co/image/a+b.jpg?size=640&name=a%20b",
            "https://mosaic.scdn.co/640/abc",
            "https://image-cdn-ak.spotifycdn.com/image/actual",
        ] {
            let encoded: String = url::form_urlencoded::byte_serialize(source.as_bytes()).collect();
            let uri = format!("http://cover.localhost/{encoded}").parse().unwrap();
            assert_eq!(source_url(&uri).unwrap(), source);
        }
        for rejected in [
            "file://secret",
            "http://i.scdn.co/image/insecure",
            "https://example.com/art/evil.jpg",
            "https://127.0.0.1/internal",
            "https://i.scdn.co:8443/image/port",
            "https://user@i.scdn.co/image/creds",
            "https://scdn.co/bare",
            "https://notscdn.co/spoof",
        ] {
            let encoded: String = url::form_urlencoded::byte_serialize(rejected.as_bytes()).collect();
            let uri = format!("http://cover.localhost/{encoded}").parse().unwrap();
            assert!(source_url(&uri).is_err(), "{rejected} must be rejected");
        }
    }

    #[test]
    fn cover_cache_prune_evicts_oldest_files_down_to_target() {
        let directory = std::env::temp_dir().join(format!("renderer-cover-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let old = directory.join("old");
        let mid = directory.join("mid");
        let fresh = directory.join("fresh");
        std::fs::write(&old, vec![1u8; 60]).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        std::fs::write(&mid, vec![2u8; 60]).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        std::fs::write(&fresh, vec![3u8; 60]).unwrap();
        prune_cover_cache(&directory, 150, 100);
        assert!(!old.exists(), "oldest entry should be evicted first");
        assert!(!mid.exists(), "second oldest entry should be evicted to reach target");
        assert!(fresh.exists(), "newest entry should remain");
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn image_responses_revalidate_without_sending_pixels() {
        let bytes = b"GIF89a".to_vec();
        let first = image_response(bytes.clone(), "image-key", None);
        assert_eq!(first.status(), 200);
        assert_eq!(first.body().as_ref(), bytes);
        assert_eq!(first.headers()["Content-Type"], "image/gif");
        let second = image_response(bytes.clone(), "image-key", Some("W/\"image-key\""));
        assert_eq!(second.status(), 304);
        assert!(second.body().is_empty());
        assert_eq!(image_response(bytes, "image-key", Some("\"other\"")).status(), 200);
    }

    #[tokio::test]
    async fn a_missing_or_corrupt_cover_is_fetched_and_then_survives_offline() {
        let png = test_png();
        let (source, server) = one_image_server(png.clone()).await;
        let key = cache_key(&source);
        let directory = std::env::temp_dir().join(format!("renderer-cover-{}-{key}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(&key), b"<html>error</html>").unwrap();
        assert_eq!(image_bytes(&directory, &source, &key).await.unwrap(), png);
        server.await.unwrap();
        assert_eq!(image_bytes(&directory, &source, &key).await.unwrap(), png);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn interrupted_supported_cache_body_is_rejected_and_failed_publish_keeps_good_image() {
        let directory = std::env::temp_dir().join(format!("renderer-cover-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("key");
        let png = test_png();
        write_cover(&path, &png).unwrap();
        assert_eq!(cached_image(&path).unwrap(), png);
        let result = write_cover_with(&path, &test_png_color([0, 0, 255, 255]), |_, _| {
            Err(std::io::Error::other("injected replacement failure"))
        });
        assert!(result.is_err());
        assert_eq!(cached_image(&path).unwrap(), png);
        let mut interrupted = std::fs::read(&path).unwrap();
        interrupted.truncate(COVER_CACHE_HEADER + 8);
        std::fs::write(&path, interrupted).unwrap();
        assert!(cached_image(&path).is_none());
        assert!(!path.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    async fn one_image_server(bytes: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}/image", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            socket.read(&mut request).await.unwrap();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).as_bytes()).await.unwrap();
            socket.write_all(&bytes).await.unwrap();
        });
        (source, server)
    }

    #[tokio::test]
    async fn valid_download_is_served_when_cache_directory_is_unwritable() {
        let png = test_png();
        let (source, server) = one_image_server(png.clone()).await;
        let key = cache_key(&source);
        let directory = std::env::temp_dir().join(format!("renderer-cover-write-failure-{}-{key}", std::process::id()));
        std::fs::write(&directory, b"not a directory").unwrap();
        let downloaded = image_bytes(&directory, &source, &key).await.unwrap();
        let response = image_response(downloaded, &key, None);
        assert_eq!(response.status(), 200);
        assert_eq!(response.body().as_ref(), png);
        server.await.unwrap();
        std::fs::remove_file(directory).unwrap();
    }

    #[tokio::test]
    async fn header_only_download_is_not_served_or_persisted() {
        let (source, server) = one_image_server(vec![0xFF, 0xD8, 0xFF]).await;
        let key = cache_key(&source);
        let directory = std::env::temp_dir().join(format!("renderer-cover-truncated-{}-{key}", std::process::id()));
        assert!(image_bytes(&directory, &source, &key).await.is_err());
        assert!(!directory.join(&key).exists());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn truncated_validated_cache_refetches_complete_pixels_and_then_works_offline() {
        let png = test_png();
        let (source, server) = one_image_server(png.clone()).await;
        let key = cache_key(&source);
        let directory = std::env::temp_dir().join(format!("renderer-cover-refetch-{}-{key}", std::process::id()));
        let path = directory.join(&key);
        write_cover(&path, &png).unwrap();
        let mut damaged = std::fs::read(&path).unwrap();
        damaged.truncate(COVER_CACHE_HEADER + 8);
        std::fs::write(&path, damaged).unwrap();
        assert_eq!(image_bytes(&directory, &source, &key).await.unwrap(), png);
        server.await.unwrap();
        assert_eq!(image_bytes(&directory, &source, &key).await.unwrap(), png);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn test_png_sized(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba([20, 120, 220, 255]),
        ))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
        bytes.into_inner()
    }

    #[tokio::test]
    async fn cover_buckets_parse_only_supported_widths_and_cache_resized_jpegs() {
        assert_eq!(CoverBucket::from_query(None), CoverBucket::Full);
        assert_eq!(CoverBucket::from_query(Some("w=96")), CoverBucket::W96);
        assert_eq!(CoverBucket::from_query(Some("foo=1&w=320")), CoverBucket::W320);
        assert_eq!(CoverBucket::from_query(Some("w=128")), CoverBucket::Full);
        assert_eq!(CoverBucket::from_query(Some("w=abc")), CoverBucket::Full);

        // Large image is resized to JPEG and cached under `<key>_w96`.
        let large = test_png_sized(640, 640);
        let (source, server) = one_image_server(large).await;
        let key = cache_key(&source);
        let directory = std::env::temp_dir().join(format!(
            "renderer-cover-bucket-{}-{key}",
            std::process::id()
        ));
        let thumb = image_bytes_for_bucket(&directory, &source, &key, CoverBucket::W96)
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(sniff_content_type(&thumb), Some("image/jpeg"));
        let dims = image::ImageReader::new(std::io::Cursor::new(thumb.as_ref()))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!(dims, (96, 96));
        assert!(directory.join(format!("{key}_w96")).exists());
        // Memory LRU hit and post-clear disk hit both serve exact cached thumbnail bytes.
        assert_eq!(
            image_bytes_for_bucket(&directory, &source, &key, CoverBucket::W96)
                .await
                .unwrap(),
            thumb
        );
        clear_memory_cache();
        assert_eq!(
            image_bytes_for_bucket(&directory, &source, &key, CoverBucket::W96)
                .await
                .unwrap(),
            thumb
        );
        // ETag includes bucket suffix so 304 matches accurately.
        let etag_key = format!("{key}{}", CoverBucket::W96.suffix());
        assert_eq!(
            image_response(thumb.to_vec(), &etag_key, Some(&format!("\"{key}_w96\""))).status(),
            304
        );
        assert_eq!(
            image_response(thumb.to_vec(), &etag_key, Some(&format!("\"{key}\""))).status(),
            200
        );

        // Source already <= target width serves original bytes without re-encoding
        // and persists them under `<key>_w96` so later probes hit directly.
        let small = test_png_sized(64, 64);
        let (small_source, small_server) = one_image_server(small.clone()).await;
        let small_key = cache_key(&small_source);
        let served = image_bytes_for_bucket(&directory, &small_source, &small_key, CoverBucket::W96)
            .await
            .unwrap();
        small_server.await.unwrap();
        assert_eq!(served.as_ref(), small.as_slice());
        let small_thumb_path = directory.join(format!("{small_key}_w96"));
        assert!(small_thumb_path.exists());
        assert_eq!(cached_image(&small_thumb_path).unwrap(), small);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn memory_lru_evicts_least_recently_used_and_clears() {
        let mut cache = MemoryCache::new(10);
        cache.insert("a", Arc::from([1u8; 4]));
        cache.insert("b", Arc::from([2u8; 4]));
        // Touch "a" so "b" becomes least recently used.
        assert_eq!(cache.get("a").as_deref(), Some(&[1u8; 4][..]));
        cache.insert("c", Arc::from([3u8; 4]));
        assert!(cache.get("b").is_none(), "LRU entry must be evicted");
        assert_eq!(cache.get("a").as_deref(), Some(&[1u8; 4][..]));
        assert_eq!(cache.get("c").as_deref(), Some(&[3u8; 4][..]));
        assert_eq!(cache.total_bytes, 8);
        cache.clear();
        assert_eq!(cache.total_bytes, 0);
        assert!(cache.get("a").is_none());
    }
}
