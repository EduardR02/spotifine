mod keys;
mod receive;

pub use self::keys::{AudioKeyFailure, KeySource, audio_key, forget_audio_key};

use std::{
    cmp::min,
    collections::HashSet,
    fs,
    io::{self, Read, Seek, SeekFrom},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    sync::{Condvar, Mutex, RwLock},
    time::Duration,
};

use futures_util::{StreamExt, future::IntoStream};
use hyper::{Response, StatusCode, body::Incoming, header::CONTENT_RANGE};
use hyper_util::client::legacy::ResponseFuture;

use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::sync::{Semaphore, mpsc, oneshot};

use librespot_core::{Error, FileId, Session, SpotifyUri, cache::Cache, cdn_url::CdnUrl};

use self::receive::audio_file_fetch;

use crate::range_set::{Range, RangeSet};

pub type AudioFileResult = Result<(), librespot_core::Error>;

/// An observation of a song's persistent audio file.
#[derive(Debug)]
pub enum AudioCacheEvent {
    Stored { track_uri: SpotifyUri, file_id: FileId, downloaded: bool, epoch: u64 },
    /// The file is gone from the cache. `track_uri` names the song a decoder
    /// rejected it for; a file the size limit pruned has no song in hand, so
    /// it is `None` there and the listener maps the file itself.
    Removed { track_uri: Option<SpotifyUri>, file_id: FileId, epoch: u64 },
}

static AUDIO_CACHE_EVENT_SENDER: OnceLock<mpsc::UnboundedSender<AudioCacheEvent>> = OnceLock::new();
// A clear advances this epoch while holding the same lock as cache commits.
// Pending loaders capture it before resolving metadata or opening audio.
static CACHE_COMMIT_EPOCH: Mutex<u64> = Mutex::new(0);

/// The audio cache's size bound. Renderer patch: it lives here instead of in
/// librespot-core's `Cache`, whose limiter deletes the least recently used
/// files inside `save_file` and tells nobody which. Kept here, every file it
/// prunes is announced as [`AudioCacheEvent::Removed`], so a listener holding
/// download marks knows exactly which went, without re-checking every mark
/// against the disk after every download.
///
/// One bound per process, for the cache root it was installed on; a cache
/// rooted elsewhere is unbounded here, exactly as an uninstalled one is.
static AUDIO_LIMIT: Mutex<Option<AudioLimit>> = Mutex::new(None);

struct CachedFiles {
    root: std::path::PathBuf,
    files: HashSet<FileId>,
}

/// Authoritative in-memory set of cached audio files for the installed cache
/// root, updated O(1) on commits, removals, prunes, and clears so bulk cache
/// probes avoid filesystem `stat` syscalls.
static CACHED_FILES: RwLock<Option<CachedFiles>> = RwLock::new(None);

/// Runs `f` with a read-locked view of the authoritative cached `FileId` set
/// when `install_audio_cache` has been called for `cache`'s root; otherwise
/// passes `None` so callers (such as isolated unit tests) fall back to disk.
pub fn with_cached_files<R>(
    cache: &Cache,
    f: impl FnOnce(Option<&HashSet<FileId>>) -> R,
) -> R {
    let root = cache_root(cache);
    let guard = CACHED_FILES
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let set = guard
        .as_ref()
        .filter(|entry| root.as_ref() == Some(&entry.root))
        .map(|entry| &entry.files);
    f(set)
}

fn record_cached_file(cache: &Cache, file_id: FileId) {
    let Some(root) = cache_root(cache) else { return };
    {
        let guard = CACHED_FILES
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_ref() {
            Some(entry) if entry.root == root && entry.files.contains(&file_id) => return,
            Some(entry) if entry.root == root => {}
            _ => return,
        }
    }
    let mut guard = CACHED_FILES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = guard.as_mut().filter(|entry| entry.root == root) {
        entry.files.insert(file_id);
    }
}

fn forget_cached_file(cache: &Cache, file_id: FileId) {
    let Some(root) = cache_root(cache) else { return };
    let mut guard = CACHED_FILES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = guard.as_mut().filter(|entry| entry.root == root) {
        entry.files.remove(&file_id);
    }
}

fn clear_cached_files(cache: &Cache) {
    let Some(root) = cache_root(cache) else { return };
    let mut guard = CACHED_FILES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = guard.as_mut().filter(|entry| entry.root == root) {
        entry.files.clear();
    }
}

struct AudioLimit {
    root: std::path::PathBuf,
    limit: u64,
    in_use: u64,
    /// Least recently used first; the counter orders equal timestamps.
    order: std::collections::BTreeMap<(std::time::SystemTime, u64), FileId>,
    files: std::collections::HashMap<FileId, (u64, (std::time::SystemTime, u64))>,
    next: u64,
}

impl AudioLimit {
    fn stamp(&mut self, at: std::time::SystemTime) -> (std::time::SystemTime, u64) {
        self.next += 1;
        (at, self.next)
    }

    fn insert(&mut self, file_id: FileId, size: u64, at: std::time::SystemTime) {
        self.remove(file_id);
        let key = self.stamp(at);
        self.order.insert(key, file_id);
        self.files.insert(file_id, (size, key));
        self.in_use += size;
    }

    fn touch(&mut self, file_id: FileId) {
        let Some(&(size, key)) = self.files.get(&file_id) else { return };
        self.order.remove(&key);
        let key = self.stamp(std::time::SystemTime::now());
        self.order.insert(key, file_id);
        self.files.insert(file_id, (size, key));
    }

    fn remove(&mut self, file_id: FileId) {
        if let Some((size, key)) = self.files.remove(&file_id) {
            self.order.remove(&key);
            self.in_use -= size;
        }
    }

    /// The next file to delete, least recently used first, while over the bound.
    fn pop_over_limit(&mut self) -> Option<FileId> {
        if self.in_use <= self.limit { return None; }
        let (_, file_id) = self.order.pop_first()?;
        if let Some((size, _)) = self.files.remove(&file_id) { self.in_use -= size; }
        Some(file_id)
    }
}

const STAGING_DIR: &str = "staging";

fn cache_root(cache: &Cache) -> Option<std::path::PathBuf> {
    let sample = cache.file_path(FileId::from_raw(&[0; 20]))?;
    Some(sample.parent()?.parent()?.to_path_buf())
}

fn clean_staging_dir(root: &std::path::Path) {
    let staging = root.join(STAGING_DIR);
    let Ok(entries) = fs::read_dir(&staging) else { return };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Runs `apply` on the bound of `cache`'s root, if one is installed there.
fn with_limit<R>(cache: &Cache, apply: impl FnOnce(&mut AudioLimit) -> R) -> Option<R> {
    let root = cache_root(cache)?;
    let mut limit = AUDIO_LIMIT.lock().expect("audio limit mutex poisoned");
    limit.as_mut().filter(|limit| limit.root == root).map(apply)
}

/// Deletes over-limit files, least recently used first, announcing each one
/// that is actually gone. A failed deletion does not remove a survivor.
fn prune_over_limit(cache: &Cache, epoch: u64, mut on_removed: impl FnMut(FileId)) {
    while let Some(file_id) = with_limit(cache, AudioLimit::pop_over_limit).flatten() {
        let Some(path) = cache.file_path(file_id) else { continue };
        match fs::remove_file(&path) {
            Ok(()) => {
                forget_cached_file(cache, file_id);
                keys::forget_cached_audio_key(cache, file_id);
                if let Some(sender) = AUDIO_CACHE_EVENT_SENDER.get() {
                    let _ = sender.send(AudioCacheEvent::Removed { track_uri: None, file_id, epoch });
                }
                on_removed(file_id);
            }
            Err(error) => warn!("Could not prune cached audio {path:?}: {error}"),
        }
    }
}

/// Opens the audio cache for this process: lists what it holds and, with a
/// `limit`, bounds it there from now on, pruning at once if it is already over
/// (a lowered limit). Answers the files that remain. Install the event sender
/// first so the startup prunes are announced too.
pub fn install_audio_cache(cache: &Cache, limit: Option<u64>) -> HashSet<FileId> {
    let Some(root) = cache_root(cache) else { return HashSet::new() };
    clean_staging_dir(&root);
    let mut files = HashSet::new();
    let mut bound = limit.map(|limit| AudioLimit {
        root: root.clone(), limit, in_use: 0,
        order: Default::default(), files: Default::default(), next: 0,
    });
    if let Ok(shards) = fs::read_dir(&root) {
        for shard in shards.flatten() {
            if !shard.file_type().is_ok_and(|kind| kind.is_dir()) { continue; }
            let Ok(entries) = fs::read_dir(shard.path()) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(file_id) = cache_file_id(&root, &path) else { continue };
                if let Some(bound) = &mut bound {
                    if let Ok(metadata) = entry.metadata() {
                        let accessed = metadata.accessed().or_else(|_| metadata.modified())
                            .unwrap_or_else(|_| std::time::SystemTime::now());
                        bound.insert(file_id, metadata.len(), accessed);
                    }
                }
                files.insert(file_id);
            }
        }
    }
    if let Some(bound) = bound {
        *AUDIO_LIMIT.lock().expect("audio limit mutex poisoned") = Some(bound);
        prune_over_limit(cache, cache_epoch(), |file_id| { files.remove(&file_id); });
    }
    *CACHED_FILES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CachedFiles {
        root,
        files: files.clone(),
    });
    files
}

/// Deletes one cached audio file and drops it from the size bound.
pub fn remove_audio_file(cache: &Cache, file_id: FileId) -> Result<(), Error> {
    cache.remove_file(file_id)?;
    with_limit(cache, |limit| limit.remove(file_id));
    forget_cached_file(cache, file_id);
    Ok(())
}

pub fn cache_epoch() -> u64 {
    *CACHE_COMMIT_EPOCH.lock().expect("cache commit mutex poisoned")
}

pub fn advance_cache_epoch() -> u64 {
    let mut epoch = CACHE_COMMIT_EPOCH.lock().expect("cache commit mutex poisoned");
    *epoch = epoch.wrapping_add(1);
    *epoch
}

/// Deletes only this cache's audio directory, the songs' kept audio keys with
/// it. Shared limiter state is updated through Cache::remove_file for
/// recognized content-addressed entries.
pub fn clear_cached_audio(cache: &Cache) -> Result<(), Error> {
    let mut epoch = CACHE_COMMIT_EPOCH.lock().expect("cache commit mutex poisoned");
    *epoch = epoch.wrapping_add(1);
    keys::forget_all_audio_keys();
    let Some(sample) = cache.file_path(FileId::from_raw(&[0; 20])) else { return Ok(()); };
    let root = sample.parent().and_then(|parent| parent.parent())
        .ok_or_else(|| Error::failed_precondition("audio cache has no root directory"))?;
    if fs::symlink_metadata(root).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(Error::failed_precondition("audio cache root is a symbolic link"));
    }
    let result = match fs::read_dir(root) {
        Ok(entries) => clear_audio_directory(cache, root, root, entries),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    };
    if result.is_ok() {
        clear_cached_files(cache);
    }
    result
}

fn clear_audio_directory(cache: &Cache, root: &std::path::Path, directory: &std::path::Path, entries: fs::ReadDir) -> Result<(), Error> {
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if directory == root && entry.file_name() == "cache-version" { continue; }
        if directory == root && entry.file_name() == STAGING_DIR {
            clean_staging_dir(root);
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() && !kind.is_symlink() {
            clear_audio_directory(cache, root, &path, fs::read_dir(&path)?)?;
            fs::remove_dir(&path)?;
        } else if let Some(file_id) = cache_file_id(root, &path) {
            remove_audio_file(cache, file_id)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn cache_file_id(root: &std::path::Path, path: &std::path::Path) -> Option<FileId> {
    let relative = path.strip_prefix(root).ok()?;
    let mut components = relative.iter();
    let shard = components.next()?.to_str()?.as_bytes();
    let name = components.next()?.to_str()?.as_bytes();
    if components.next().is_some() || shard.len() != 2 || name.len() != 38 { return None; }
    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }
    let mut bytes = [0; 20];
    bytes[0] = digit(shard[0])? * 16 + digit(shard[1])?;
    for (index, pair) in name.chunks_exact(2).enumerate() {
        bytes[index + 1] = digit(pair[0])? * 16 + digit(pair[1])?;
    }
    Some(FileId::from_raw(&bytes))
}

pub fn remove_cached_audio(session: &Session, track_uri: &SpotifyUri, file_id: FileId, epoch: u64) -> Result<(), Error> {
    let active = CACHE_COMMIT_EPOCH.lock().expect("cache commit mutex poisoned");
    if *active != epoch {
        return Err(Error::aborted("audio cache was cleared"));
    }
    let cache = session.cache().ok_or_else(|| Error::failed_precondition("audio cache unavailable"))?;
    remove_audio_file(cache, file_id)?;
    if let Some(sender) = AUDIO_CACHE_EVENT_SENDER.get() {
        let _ = sender.send(AudioCacheEvent::Removed { track_uri: Some(track_uri.clone()), file_id, epoch });
    }
    Ok(())
}

/// Installs the process-wide cache event destination once, before loading audio.
pub fn install_cache_event_sender(sender: mpsc::UnboundedSender<AudioCacheEvent>) {
    assert!(
        AUDIO_CACHE_EVENT_SENDER.set(sender).is_ok(),
        "audio cache event sender already installed"
    );
}

fn send_cache_event(track_uri: &SpotifyUri, file_id: FileId, downloaded: bool, epoch: u64) {
    if let Some(sender) = AUDIO_CACHE_EVENT_SENDER.get() {
        if matches!(track_uri, SpotifyUri::Track { .. }) {
            let _ = sender.send(AudioCacheEvent::Stored {
                track_uri: track_uri.clone(), file_id, downloaded, epoch,
            });
        }
    }
}

const DOWNLOAD_STATUS_POISON_MSG: &str = "audio download status mutex should not be poisoned";

#[derive(Error, Debug)]
pub enum AudioFileError {
    #[error("other end of channel disconnected")]
    Channel,
    #[error("required header not found")]
    Header,
    #[error("streamer received no data")]
    NoData,
    #[error("no output available")]
    Output,
    #[error("invalid status code {0}")]
    StatusCode(StatusCode),
    #[error("wait timeout exceeded")]
    WaitTimeout,
}

impl From<AudioFileError> for Error {
    fn from(err: AudioFileError) -> Self {
        match err {
            AudioFileError::Channel => Error::aborted(err),
            AudioFileError::Header => Error::unavailable(err),
            AudioFileError::NoData => Error::unavailable(err),
            AudioFileError::Output => Error::aborted(err),
            AudioFileError::StatusCode(_) => Error::failed_precondition(err),
            AudioFileError::WaitTimeout => Error::deadline_exceeded(err),
        }
    }
}

#[derive(Clone)]
pub struct AudioFetchParams {
    /// The minimum size of a block that is requested from the Spotify servers in one request.
    /// This is the block size that is typically requested while doing a `seek()` on a file.
    /// The Symphonia decoder requires this to be a power of 2 and > 32 kB.
    /// Note: smaller requests can happen if part of the block is downloaded already.
    pub minimum_download_size: usize,

    /// The minimum network throughput that we expect. Together with the minimum download size,
    /// this will determine the time we will wait for a response.
    pub minimum_throughput: usize,

    /// The ping time that is used for calculations before a ping time was actually measured.
    pub initial_ping_time_estimate: Duration,

    /// If the measured ping time to the Spotify server is larger than this value, it is capped
    /// to avoid run-away block sizes and pre-fetching.
    pub maximum_assumed_ping_time: Duration,

    /// Before playback starts, this many seconds of data must be present.
    /// Note: the calculations are done using the nominal bitrate of the file. The actual amount
    /// of audio data may be larger or smaller.
    pub read_ahead_before_playback: Duration,

    /// While playing back, this many seconds of data ahead of the current read position are
    /// requested.
    /// Note: the calculations are done using the nominal bitrate of the file. The actual amount
    /// of audio data may be larger or smaller.
    pub read_ahead_during_playback: Duration,

    /// If the amount of data that is pending (requested but not received) is less than a certain amount,
    /// data is pre-fetched in addition to the read ahead settings above. The threshold for requesting more
    /// data is calculated as `<pending bytes> < PREFETCH_THRESHOLD_FACTOR * <ping time> * <nominal data rate>`
    pub prefetch_threshold_factor: f32,

    /// The time we will wait to obtain status updates on downloading.
    pub download_timeout: Duration,
}

impl Default for AudioFetchParams {
    fn default() -> Self {
        let minimum_download_size = 64 * 1024;
        let minimum_throughput = 8 * 1024;
        Self {
            minimum_download_size,
            minimum_throughput,
            initial_ping_time_estimate: Duration::from_millis(500),
            maximum_assumed_ping_time: Duration::from_millis(1500),
            read_ahead_before_playback: Duration::from_secs(1),
            read_ahead_during_playback: Duration::from_secs(5),
            prefetch_threshold_factor: 4.0,
            download_timeout: Duration::from_secs(
                (minimum_download_size / minimum_throughput) as u64,
            ),
        }
    }
}

static AUDIO_FETCH_PARAMS: OnceLock<AudioFetchParams> = OnceLock::new();

impl AudioFetchParams {
    pub fn set(params: AudioFetchParams) -> Result<(), AudioFetchParams> {
        AUDIO_FETCH_PARAMS.set(params)
    }

    pub fn get() -> &'static AudioFetchParams {
        AUDIO_FETCH_PARAMS.get_or_init(AudioFetchParams::default)
    }
}

pub enum AudioFile {
    Cached(fs::File),
    Streaming(AudioFileStreaming),
}

#[derive(Debug)]
pub struct StreamingRequest {
    streamer: IntoStream<ResponseFuture>,
    initial_response: Option<Response<Incoming>>,
    offset: usize,
    length: usize,
}

#[derive(Debug)]
pub enum StreamLoaderCommand {
    Fetch(Range), // signal the stream loader to fetch a range of the file
    Close,        // terminate and don't load any more data
}

#[derive(Clone)]
pub struct StreamLoaderController {
    channel_tx: Option<mpsc::UnboundedSender<StreamLoaderCommand>>,
    stream_shared: Option<Arc<AudioFileShared>>,
    file_size: usize,
}

impl StreamLoaderController {
    pub fn len(&self) -> usize {
        self.file_size
    }

    pub fn is_empty(&self) -> bool {
        self.file_size == 0
    }

    pub fn range_available(&self, range: Range) -> bool {
        if let Some(ref shared) = self.stream_shared {
            let download_status = shared
                .download_status
                .lock()
                .expect(DOWNLOAD_STATUS_POISON_MSG);

            range.length
                <= download_status
                    .downloaded
                    .contained_length_from_value(range.start)
        } else {
            range.length <= self.len() - range.start
        }
    }

    pub fn range_to_end_available(&self) -> bool {
        match self.stream_shared {
            Some(ref shared) => {
                let read_position = shared.read_position();
                self.range_available(Range::new(read_position, self.len() - read_position))
            }
            None => true,
        }
    }

    pub fn ping_time(&self) -> Option<Duration> {
        self.stream_shared.as_ref().map(|shared| shared.ping_time())
    }

    fn send_stream_loader_command(&self, command: StreamLoaderCommand) {
        if let Some(ref channel) = self.channel_tx {
            // Ignore the error in case the channel has been closed already.
            // This means that the file was completely downloaded.
            let _ = channel.send(command);
        }
    }

    pub fn fetch(&self, range: Range) {
        // signal the stream loader to fetch a range of the file
        self.send_stream_loader_command(StreamLoaderCommand::Fetch(range));
    }

    pub fn fetch_blocking(&self, mut range: Range) -> AudioFileResult {
        // signal the stream loader to tech a range of the file and block until it is loaded.

        // ensure the range is within the file's bounds.
        if range.start >= self.len() {
            range.length = 0;
        } else if range.end() > self.len() {
            range.length = self.len() - range.start;
        }

        self.fetch(range);

        if let Some(ref shared) = self.stream_shared {
            let mut download_status = shared
                .download_status
                .lock()
                .expect(DOWNLOAD_STATUS_POISON_MSG);
            let download_timeout = AudioFetchParams::get().download_timeout;

            while range.length
                > download_status
                    .downloaded
                    .contained_length_from_value(range.start)
            {
                let (new_download_status, wait_result) = shared
                    .cond
                    .wait_timeout(download_status, download_timeout)
                    .expect(DOWNLOAD_STATUS_POISON_MSG);

                download_status = new_download_status;
                if wait_result.timed_out() {
                    return Err(AudioFileError::WaitTimeout.into());
                }

                if range.length
                    > (download_status
                        .downloaded
                        .union(&download_status.requested)
                        .contained_length_from_value(range.start))
                {
                    // For some reason, the requested range is neither downloaded nor requested.
                    // This could be due to a network error. Request it again.
                    self.fetch(range);
                }
            }
        }

        Ok(())
    }

    pub fn fetch_next_and_wait(
        &self,
        request_length: usize,
        wait_length: usize,
    ) -> AudioFileResult {
        match self.stream_shared {
            Some(ref shared) => {
                let start = shared.read_position();

                let request_range = Range {
                    start,
                    length: request_length,
                };
                self.fetch(request_range);

                let wait_range = Range {
                    start,
                    length: wait_length,
                };
                self.fetch_blocking(wait_range)
            }
            None => Ok(()),
        }
    }

    pub fn set_random_access_mode(&self) {
        // optimise download strategy for random access
        if let Some(ref shared) = self.stream_shared {
            shared.set_download_streaming(false)
        }
    }

    pub fn set_stream_mode(&self) {
        // optimise download strategy for streaming
        if let Some(ref shared) = self.stream_shared {
            shared.set_download_streaming(true)
        }
    }

    pub fn close(&self) {
        // terminate stream loading and don't load any more data for this file.
        self.send_stream_loader_command(StreamLoaderCommand::Close);
    }

    pub fn from_local_file(file_size: u64) -> Self {
        Self {
            channel_tx: None,
            stream_shared: None,
            file_size: file_size as usize,
        }
    }
}

pub struct AudioFileStreaming {
    read_file: fs::File,
    position: u64,
    stream_loader_command_tx: mpsc::UnboundedSender<StreamLoaderCommand>,
    shared: Arc<AudioFileShared>,
}

struct AudioFileDownloadStatus {
    requested: RangeSet,
    downloaded: RangeSet,
}

struct AudioFileShared {
    cdn_url: String,
    file_size: usize,
    bytes_per_second: usize,
    cond: Condvar,
    download_status: Mutex<AudioFileDownloadStatus>,
    download_streaming: AtomicBool,
    download_slots: Semaphore,
    ping_time_ms: AtomicUsize,
    read_position: AtomicUsize,
    throughput: AtomicUsize,
}

impl AudioFileShared {
    fn is_download_streaming(&self) -> bool {
        self.download_streaming.load(Ordering::Acquire)
    }

    fn set_download_streaming(&self, streaming: bool) {
        self.download_streaming.store(streaming, Ordering::Release)
    }

    fn ping_time(&self) -> Duration {
        let ping_time_ms = self.ping_time_ms.load(Ordering::Acquire);
        if ping_time_ms > 0 {
            Duration::from_millis(ping_time_ms as u64)
        } else {
            AudioFetchParams::get().initial_ping_time_estimate
        }
    }

    fn set_ping_time(&self, duration: Duration) {
        self.ping_time_ms
            .store(duration.as_millis() as usize, Ordering::Release)
    }

    fn throughput(&self) -> usize {
        self.throughput.load(Ordering::Acquire)
    }

    fn set_throughput(&self, throughput: usize) {
        self.throughput.store(throughput, Ordering::Release)
    }

    fn read_position(&self) -> usize {
        self.read_position.load(Ordering::Acquire)
    }

    fn set_read_position(&self, position: u64) {
        self.read_position
            .store(position as usize, Ordering::Release)
    }
}

// A per-load capability, not a mutable session setting: a preloaded episode
// must not borrow the persistent cache from a concurrently playing song.
fn audio_cache(session: &Session, track_uri: &SpotifyUri) -> Option<Arc<Cache>> {
    if matches!(track_uri, SpotifyUri::Track { .. }) {
        session.cache().cloned()
    } else {
        None
    }
}

async fn cache_completed_download(
    file_id: FileId,
    track_uri: SpotifyUri,
    cache: Option<Arc<Cache>>,
    complete_rx: oneshot::Receiver<NamedTempFile>,
    epoch: u64,
) {
    let Ok(file) = complete_rx.await else {
        return;
    };
    debug!("Downloading file {file_id} complete");

    // Always consume completion, even for episodes, so the temporary file is
    // dropped normally rather than causing the downloader's send to fail.
    let Some(cache) = cache else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || {
        commit_completed_download(file_id, track_uri, &cache, file, epoch);
    })
    .await;
}

fn commit_staged_file(cache: &Cache, file_id: FileId, file: NamedTempFile) -> io::Result<()> {
    let Some(dest) = cache.file_path(file_id) else {
        return Ok(());
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    match file.persist(&dest) {
        Ok(_) => Ok(()),
        Err(mut persist_err) => {
            if dest.is_file() {
                return Ok(());
            }
            cache
                .save_file(file_id, &mut persist_err.file)
                .map(|_| ())
                .map_err(|error| io::Error::other(error.to_string()))
        }
    }
}

fn commit_completed_download(
    file_id: FileId,
    track_uri: SpotifyUri,
    cache: &Cache,
    file: NamedTempFile,
    epoch: u64,
) {
    let active = CACHE_COMMIT_EPOCH.lock().expect("cache commit mutex poisoned");
    if *active != epoch {
        return;
    }
    let Some(cache_id) = cache.file_path(file_id) else {
        return;
    };
    // The bound is this crate's (see `AUDIO_LIMIT`): the core cache
    // has none, so a failed save prunes nothing and needs no report.
    let size = file.as_file().metadata().map(|metadata| metadata.len());
    if let Err(e) = commit_staged_file(cache, file_id, file) {
        error!("Error caching file {file_id} to {cache_id:?}: {e}");
    } else {
        debug!("File {file_id} cached to {cache_id:?}");
        record_cached_file(cache, file_id);
        send_cache_event(&track_uri, file_id, true, epoch);
        if let Ok(size) = size {
            with_limit(cache, |limit| {
                limit.insert(file_id, size, std::time::SystemTime::now())
            });
            prune_over_limit(cache, epoch, |_| {});
        }
    }
}

impl AudioFile {
    pub async fn open(
        session: &Session,
        file_id: FileId,
        bytes_per_second: usize,
        track_uri: &SpotifyUri,
        epoch: u64,
    ) -> Result<AudioFile, Error> {
        let cache = audio_cache(session, track_uri);
        {
            let active = CACHE_COMMIT_EPOCH.lock().expect("cache commit mutex poisoned");
            if *active != epoch {
                return Err(Error::aborted("audio cache was cleared"));
            }
            if let Some((cache, file)) = cache.as_ref().and_then(|cache| Some((cache, cache.file(file_id)?))) {
                debug!("File {file_id} already in cache");
                record_cached_file(cache, file_id);
                with_limit(cache, |limit| limit.touch(file_id));
                send_cache_event(track_uri, file_id, false, epoch);
                return Ok(AudioFile::Cached(file));
            }
        }

        debug!("Downloading file {file_id}");

        let (complete_tx, complete_rx) = oneshot::channel();

        let staging_dir = cache
            .as_deref()
            .and_then(cache_root)
            .map(|root| root.join(STAGING_DIR));
        let streaming = AudioFileStreaming::open_with_staging(
            session.clone(),
            file_id,
            complete_tx,
            bytes_per_second,
            staging_dir,
        );

        session.spawn(cache_completed_download(
            file_id,
            track_uri.clone(),
            cache,
            complete_rx,
            epoch,
        ));

        Ok(AudioFile::Streaming(streaming.await?))
    }

    pub fn get_stream_loader_controller(&self) -> Result<StreamLoaderController, Error> {
        let controller = match self {
            AudioFile::Streaming(stream) => StreamLoaderController {
                channel_tx: Some(stream.stream_loader_command_tx.clone()),
                stream_shared: Some(stream.shared.clone()),
                file_size: stream.shared.file_size,
            },
            AudioFile::Cached(file) => StreamLoaderController {
                channel_tx: None,
                stream_shared: None,
                file_size: file.metadata()?.len() as usize,
            },
        };

        Ok(controller)
    }

    pub fn is_cached(&self) -> bool {
        matches!(self, AudioFile::Cached { .. })
    }
}

impl AudioFileStreaming {
    pub async fn open(
        session: Session,
        file_id: FileId,
        complete_tx: oneshot::Sender<NamedTempFile>,
        bytes_per_second: usize,
    ) -> Result<AudioFileStreaming, Error> {
        Self::open_with_staging(session, file_id, complete_tx, bytes_per_second, None).await
    }

    async fn open_with_staging(
        session: Session,
        file_id: FileId,
        complete_tx: oneshot::Sender<NamedTempFile>,
        bytes_per_second: usize,
        staging_dir: Option<std::path::PathBuf>,
    ) -> Result<AudioFileStreaming, Error> {
        let cdn_url = CdnUrl::new(file_id).resolve_audio(&session).await?;

        let minimum_download_size = AudioFetchParams::get().minimum_download_size;

        let mut response_streamer_url = None;
        let urls = cdn_url.try_get_urls()?;
        for url in &urls {
            // When the audio file is really small, this `download_size` may turn out to be
            // larger than the audio file we're going to stream later on. This is OK; requesting
            // `Content-Range` > `Content-Length` will return the complete file with status code
            // 206 Partial Content.
            let mut streamer =
                session
                    .spclient()
                    .stream_from_cdn(*url, 0, minimum_download_size)?;

            // Get the first chunk with the headers to get the file size.
            // The remainder of that chunk with possibly also a response body is then
            // further processed in `audio_file_fetch`.
            let streamer_result = tokio::time::timeout(Duration::from_secs(10), streamer.next())
                .await
                .map_err(|_| AudioFileError::WaitTimeout.into())
                .and_then(|x| x.ok_or_else(|| AudioFileError::NoData.into()))
                .and_then(|x| x.map_err(Error::from));

            match streamer_result {
                Ok(r) => {
                    response_streamer_url = Some((r, streamer, url));
                    break;
                }
                Err(e) => warn!("Fetching {url} failed with error {e:?}, trying next"),
            }
        }

        let Some((response, streamer, url)) = response_streamer_url else {
            return Err(Error::unavailable(format!(
                "{} URLs failed, none left to try",
                urls.len()
            )));
        };

        trace!("Streaming from {url}");

        let code = response.status();
        if code != StatusCode::PARTIAL_CONTENT {
            debug!("Opening audio file expected partial content but got: {code}");
            return Err(AudioFileError::StatusCode(code).into());
        }

        let header_value = response
            .headers()
            .get(CONTENT_RANGE)
            .ok_or(AudioFileError::Header)?;
        let str_value = header_value.to_str()?;
        let hyphen_index = str_value.find('-').unwrap_or_default();
        let slash_index = str_value.find('/').unwrap_or_default();
        let upper_bound: usize = str_value[hyphen_index + 1..slash_index].parse()?;
        let file_size = str_value[slash_index + 1..].parse()?;

        let initial_request = StreamingRequest {
            streamer,
            initial_response: Some(response),
            offset: 0,
            length: upper_bound + 1,
        };

        let shared = Arc::new(AudioFileShared {
            cdn_url: url.to_string(),
            file_size,
            bytes_per_second,
            cond: Condvar::new(),
            download_status: Mutex::new(AudioFileDownloadStatus {
                requested: RangeSet::new(),
                downloaded: RangeSet::new(),
            }),
            download_streaming: AtomicBool::new(false),
            download_slots: Semaphore::new(2),
            ping_time_ms: AtomicUsize::new(0),
            read_position: AtomicUsize::new(0),
            throughput: AtomicUsize::new(0),
        });

        let fallback_dir = session.config().tmp_dir.clone();
        let (write_file, read_file) =
            tokio::task::spawn_blocking(move || -> io::Result<(NamedTempFile, fs::File)> {
                let write_file = match staging_dir {
                    Some(dir) if fs::create_dir_all(&dir).is_ok() => {
                        NamedTempFile::new_in(&dir)
                            .or_else(|_| NamedTempFile::new_in(&fallback_dir))?
                    }
                    _ => NamedTempFile::new_in(&fallback_dir)?,
                };
                write_file.as_file().set_len(file_size as u64)?;
                let read_file = write_file.reopen()?;
                Ok((write_file, read_file))
            })
            .await
            .map_err(|error| Error::aborted(format!("audio staging worker failed: {error}")))??;

        let (stream_loader_command_tx, stream_loader_command_rx) =
            mpsc::unbounded_channel::<StreamLoaderCommand>();

        session.spawn(audio_file_fetch(
            session.clone(),
            shared.clone(),
            initial_request,
            write_file,
            stream_loader_command_rx,
            complete_tx,
        ));

        // Speculatively prefetch the Ogg tail in parallel with the head + audio
        // key so Symphonia's container probe avoids a serial CDN round-trip.
        if file_size > minimum_download_size {
            let tail_len = 65_536.min(file_size);
            let _ = stream_loader_command_tx.send(StreamLoaderCommand::Fetch(Range::new(
                file_size.saturating_sub(tail_len),
                tail_len,
            )));
        }

        Ok(AudioFileStreaming {
            read_file,
            position: 0,
            stream_loader_command_tx,
            shared,
        })
    }
}

impl Read for AudioFileStreaming {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let offset = self.position as usize;

        if offset >= self.shared.file_size {
            return Ok(0);
        }

        let length = min(output.len(), self.shared.file_size - offset);
        if length == 0 {
            return Ok(0);
        }

        let read_ahead_during_playback = AudioFetchParams::get().read_ahead_during_playback;
        let length_to_request = if self.shared.is_download_streaming() {
            let length_to_request = length
                + (read_ahead_during_playback.as_secs_f32() * self.shared.bytes_per_second as f32)
                    as usize;

            // Due to the read-ahead stuff, we potentially request more than the actual request demanded.
            min(length_to_request, self.shared.file_size - offset)
        } else {
            length
        };

        let mut ranges_to_request = RangeSet::new();
        ranges_to_request.add_range(&Range::new(offset, length_to_request));

        let mut download_status = self
            .shared
            .download_status
            .lock()
            .expect(DOWNLOAD_STATUS_POISON_MSG);

        ranges_to_request.subtract_range_set(&download_status.downloaded);
        ranges_to_request.subtract_range_set(&download_status.requested);

        for &range in ranges_to_request.iter() {
            self.stream_loader_command_tx
                .send(StreamLoaderCommand::Fetch(range))
                .map_err(|err| io::Error::new(io::ErrorKind::BrokenPipe, err))?;
        }

        let download_timeout = AudioFetchParams::get().download_timeout;
        while !download_status.downloaded.contains(offset) {
            let (new_download_status, wait_result) = self
                .shared
                .cond
                .wait_timeout(download_status, download_timeout)
                .expect(DOWNLOAD_STATUS_POISON_MSG);

            download_status = new_download_status;
            if wait_result.timed_out() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    Error::deadline_exceeded(AudioFileError::WaitTimeout),
                ));
            }

            // A failed streamer removes its unfinished range from requested
            // and wakes us. In random-access mode nothing else schedules that
            // data, so waiting again without requesting it would only time out.
            if !download_status.downloaded.contains(offset)
                && !download_status.requested.contains(offset)
            {
                self.stream_loader_command_tx
                    .send(StreamLoaderCommand::Fetch(Range::new(offset, length_to_request)))
                    .map_err(|err| io::Error::new(io::ErrorKind::BrokenPipe, err))?;
            }
        }
        let available_length = download_status
            .downloaded
            .contained_length_from_value(offset);

        drop(download_status);

        self.position = self.read_file.seek(SeekFrom::Start(offset as u64))?;
        let read_len = min(length, available_length);
        let read_len = self.read_file.read(&mut output[..read_len])?;

        self.position += read_len as u64;
        self.shared.set_read_position(self.position);

        Ok(read_len)
    }
}

impl Seek for AudioFileStreaming {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        // If we are already at this position, we don't need to switch download mode.
        // These checks and locks are less expensive than interrupting streaming.
        let current_position = self.position as i64;
        let requested_pos = match pos {
            SeekFrom::Start(pos) => pos as i64,
            SeekFrom::End(pos) => self.shared.file_size as i64 - pos - 1,
            SeekFrom::Current(pos) => current_position + pos,
        };
        if requested_pos == current_position {
            return Ok(current_position as u64);
        }

        // Again if we have already downloaded this part.
        let available = self
            .shared
            .download_status
            .lock()
            .expect(DOWNLOAD_STATUS_POISON_MSG)
            .downloaded
            .contains(requested_pos as usize);

        let mut was_streaming = false;
        if !available {
            // Ensure random access mode if we need to download this part.
            // Checking whether we are streaming now is a micro-optimization
            // to save an atomic load.
            was_streaming = self.shared.is_download_streaming();
            if was_streaming {
                self.shared.set_download_streaming(false);
            }
        }

        self.position = self.read_file.seek(pos)?;
        self.shared.set_read_position(self.position);

        if !available && was_streaming {
            self.shared.set_download_streaming(true);
        }

        Ok(self.position)
    }
}

impl Read for AudioFile {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        match *self {
            AudioFile::Cached(ref mut file) => file.read(output),
            AudioFile::Streaming(ref mut file) => file.read(output),
        }
    }
}

impl Seek for AudioFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match *self {
            AudioFile::Cached(ref mut file) => file.seek(pos),
            AudioFile::Streaming(ref mut file) => file.seek(pos),
        }
    }
}

#[cfg(test)]
mod streaming_read_tests {
    use std::io::Write;

    use super::*;

    const AUDIO: &[u8] = b"header and audio samples";

    fn pending_read(
        offset: usize,
        streaming: bool,
    ) -> (NamedTempFile, AudioFileStreaming, mpsc::UnboundedReceiver<StreamLoaderCommand>) {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(AUDIO).unwrap();
        let shared = Arc::new(AudioFileShared {
            cdn_url: String::new(),
            file_size: AUDIO.len(),
            bytes_per_second: 1,
            cond: Condvar::new(),
            download_status: Mutex::new(AudioFileDownloadStatus {
                requested: RangeSet::new(),
                downloaded: RangeSet::new(),
            }),
            download_streaming: AtomicBool::new(streaming),
            download_slots: Semaphore::new(1),
            ping_time_ms: AtomicUsize::new(0),
            read_position: AtomicUsize::new(offset),
            throughput: AtomicUsize::new(0),
        });
        let (stream_loader_command_tx, receiver) = mpsc::unbounded_channel();
        let reader = AudioFileStreaming {
            read_file: file.reopen().unwrap(),
            position: offset as u64,
            stream_loader_command_tx,
            shared,
        };
        (file, reader, receiver)
    }

    #[tokio::test]
    async fn failed_pending_range_is_requested_again_before_read_timeout() {
        // Decoder startup uses random access; steady playback uses streaming.
        // Both must recover when the range covering this read fails.
        for (offset, streaming) in [(0, false), (7, false), (7, true)] {
            let (_file, mut reader, mut commands) = pending_read(offset, streaming);
            let shared = reader.shared.clone();
            let read = tokio::task::spawn_blocking(move || {
                let mut output = [0; 4];
                let length = reader.read(&mut output)?;
                Ok::<_, io::Error>((length, output, reader.position))
            });
            let Some(StreamLoaderCommand::Fetch(range)) = commands.recv().await else {
                panic!("read did not request missing audio");
            };
            {
                // receive_data releases the failed remainder under this same
                // mutex. Acquiring it after Fetch also ensures read is waiting.
                let mut status = shared.download_status.lock().expect(DOWNLOAD_STATUS_POISON_MSG);
                status.requested.add_range(&range);
                status.requested.subtract_range(&range);
                shared.cond.notify_all();
            }
            let retry = tokio::time::timeout(Duration::from_secs(1), commands.recv()).await;
            {
                // Complete even on regression so the reader never remains
                // blocked merely to wait out the production download timeout.
                let mut status = shared.download_status.lock().expect(DOWNLOAD_STATUS_POISON_MSG);
                status.downloaded.add_range(&Range::new(offset, 4));
                shared.cond.notify_all();
            }
            let (length, output, position) = read.await.unwrap().unwrap();
            let Ok(Some(StreamLoaderCommand::Fetch(retry))) = retry else {
                panic!("failed range was not re-requested before the timeout");
            };
            assert_eq!(retry.start, offset);
            assert_eq!(retry.length, range.length);
            assert_eq!(length, 4);
            assert_eq!(&output, &AUDIO[offset..offset + 4]);
            assert_eq!(position, (offset + 4) as u64);
        }
    }

    #[tokio::test]
    async fn failed_range_reports_closed_downloader_instead_of_waiting_again() {
        let (_file, mut reader, mut commands) = pending_read(0, false);
        let shared = reader.shared.clone();
        let read = tokio::task::spawn_blocking(move || reader.read(&mut [0; 4]));
        assert!(matches!(commands.recv().await, Some(StreamLoaderCommand::Fetch(_))));
        drop(commands);
        {
            let _status = shared.download_status.lock().expect(DOWNLOAD_STATUS_POISON_MSG);
            shared.cond.notify_all();
        }
        assert_eq!(read.await.unwrap().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }
}

#[cfg(test)]
mod cache_event_tests {
    use std::{io::Write, path::PathBuf};

    use librespot_core::SessionConfig;

    use super::*;

    fn completed_file() -> oneshot::Receiver<NamedTempFile> {
        let mut file = NamedTempFile::new().expect("completed download");
        file.write_all(b"complete audio file").unwrap();
        file.rewind().unwrap();
        let (sender, receiver) = oneshot::channel();
        sender.send(file).expect("completion receiver");
        receiver
    }

    #[tokio::test]
    async fn cache_events_require_successful_song_persistence() {
        // One test owns the process-wide sender. Distinct URIs isolate events
        // from the existing persistence tests, which may run concurrently.
        let song_uri =
            SpotifyUri::from_uri("spotify:track:0000000000000000000200").unwrap();
        let episode_uri =
            SpotifyUri::from_uri("spotify:episode:0000000000000000000201").unwrap();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        install_cache_event_sender(sender);
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::new(
            None::<PathBuf>,
            None::<PathBuf>,
            Some(directory.path().join("audio")),
            None,
        )
        .unwrap();
        let session = Session::new(SessionConfig::default(), Some(cache));
        let cache = session.cache().unwrap();
        let saved_id = FileId::from_raw(&[200; 20]);

        cache_completed_download(
            saved_id,
            song_uri.clone(),
            audio_cache(&session, &song_uri),
            completed_file(),
            cache_epoch(),
        )
        .await;
        assert_eq!(
            fs::read(cache.file_path(saved_id).unwrap()).unwrap(),
            b"complete audio file"
        );

        let mut cached = AudioFile::open(&session, saved_id, 1, &song_uri, cache_epoch())
            .await
            .expect("saved song opens without network");
        assert!(cached.is_cached());
        let mut bytes = Vec::new();
        cached.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"complete audio file");

        let cancelled_id = FileId::from_raw(&[201; 20]);
        let (cancelled, completion) = oneshot::channel();
        drop(cancelled);
        cache_completed_download(
            cancelled_id,
            song_uri.clone(),
            audio_cache(&session, &song_uri),
            completion,
            cache_epoch(),
        )
        .await;
        assert!(!cache.file_path(cancelled_id).unwrap().exists());

        let uncached_id = FileId::from_raw(&[202; 20]);
        cache_completed_download(
            uncached_id,
            song_uri.clone(),
            None,
            completed_file(),
            cache_epoch(),
        )
        .await;
        assert!(!cache.file_path(uncached_id).unwrap().exists());

        let episode_id = FileId::from_raw(&[203; 20]);
        assert!(audio_cache(&session, &episode_uri).is_none());
        cache_completed_download(
            episode_id,
            episode_uri.clone(),
            audio_cache(&session, &episode_uri),
            completed_file(),
            cache_epoch(),
        )
        .await;
        assert!(!cache.file_path(episode_id).unwrap().exists());

        // A directory at the destination forces a real save error on all
        // platforms, rather than relying on permissions or read-only flags.
        let failed_id = FileId::from_raw(&[204; 20]);
        fs::create_dir_all(cache.file_path(failed_id).unwrap()).unwrap();
        cache_completed_download(
            failed_id,
            song_uri.clone(),
            audio_cache(&session, &song_uri),
            completed_file(),
            cache_epoch(),
        )
        .await;
        assert!(cache.file_path(failed_id).unwrap().is_dir());

        let disabled_cache = Arc::new(
            Cache::new(None::<PathBuf>, None::<PathBuf>, None::<PathBuf>, None).unwrap(),
        );
        assert!(disabled_cache.file_path(saved_id).is_none());
        cache_completed_download(
            saved_id,
            song_uri.clone(),
            Some(disabled_cache),
            completed_file(),
            cache_epoch(),
        )
        .await;

        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            let uri = match &event {
                AudioCacheEvent::Stored { track_uri, .. } => Some(track_uri),
                AudioCacheEvent::Removed { track_uri, .. } => track_uri.as_ref(),
            };
            if uri.is_some_and(|uri| uri == &song_uri || uri == &episode_uri) {
                events.push(event);
            }
        }
        assert_eq!(events.len(), 2, "only successful save and cache hit emit");
        for (index, event) in events.iter().enumerate() {
            let AudioCacheEvent::Stored { track_uri, file_id, downloaded, .. } = event else { panic!("unexpected removal") };
            assert_eq!(track_uri, &song_uri);
            assert_eq!(file_id, &saved_id);
            assert_eq!(*downloaded, index == 0);
        }

        // The producer starts before clear, but completion reaches persistence
        // afterwards. Clearing must fence the commit, not only its UI event.
        let epoch = cache_epoch();
        let late_id = FileId::from_raw(&[205; 20]);
        let (completion, completion_receiver) = oneshot::channel();
        let late = tokio::spawn(cache_completed_download(
            late_id, song_uri.clone(), audio_cache(&session, &song_uri), completion_receiver, epoch,
        ));
        let root = directory.path().join("audio");
        fs::write(root.join("cache-version"), b"2\n").unwrap();
        let credentials = directory.path().join("credentials.json");
        fs::write(&credentials, b"outside audio cache").unwrap();
        clear_cached_audio(cache).unwrap();
        let new_epoch = cache_epoch();
        assert_ne!(new_epoch, epoch);
        assert_eq!(fs::read(root.join("cache-version")).unwrap(), b"2\n");
        assert_eq!(fs::read(&credentials).unwrap(), b"outside audio cache");
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"late complete download").unwrap();
        file.rewind().unwrap();
        completion.send(file).unwrap();
        late.await.unwrap();
        assert!(!cache.file_path(late_id).unwrap().exists());
        assert!(!cache.file_path(saved_id).unwrap().exists());
        assert!(AudioFile::open(&session, saved_id, 1, &song_uri, epoch).await.is_err());

        cache_completed_download(late_id, song_uri.clone(), audio_cache(&session, &song_uri), completed_file(), new_epoch).await;
        assert!(cache.file_path(late_id).unwrap().exists());
        remove_cached_audio(&session, &song_uri, late_id, new_epoch).unwrap();
        assert!(!cache.file_path(late_id).unwrap().exists());
        let mut removal = false;
        while let Ok(event) = receiver.try_recv() {
            if matches!(&event, AudioCacheEvent::Removed { track_uri: Some(uri), file_id, epoch }
                if *file_id == late_id && *epoch == new_epoch && uri == &song_uri)
            {
                removal = true;
            }
        }
        assert!(removal, "successful decoder rejection publishes file removal");

        // The size bound is this crate's, so every file it prunes is
        // announced, at startup and after a download alike.
        let limited_root = directory.path().join("limited-audio");
        let limited = Session::new(SessionConfig::default(), Some(
            Cache::new(None::<PathBuf>, None::<PathBuf>, Some(limited_root), None).unwrap(),
        ));
        let limited_cache = limited.cache().unwrap();
        let [first, second, third, fourth] = [210, 211, 212, 213].map(|byte| FileId::from_raw(&[byte; 20]));
        let exists = |file_id: FileId| limited_cache.file_path(file_id).unwrap().exists();
        let drain_removals = |receiver: &mut mpsc::UnboundedReceiver<AudioCacheEvent>| {
            let mut removed = Vec::new();
            while let Ok(event) = receiver.try_recv() {
                if let AudioCacheEvent::Removed { track_uri: None, file_id, .. } = event { removed.push(file_id); }
            }
            removed
        };
        for file_id in [first, second] {
            limited_cache.save_file(file_id, &mut std::io::Cursor::new([1u8; 24])).unwrap();
        }
        // A lowered bound prunes at startup: one of the two must go.
        let remaining = install_audio_cache(limited_cache, Some(40));
        assert_eq!(remaining.len(), 1);
        let pruned = drain_removals(&mut receiver);
        assert_eq!(pruned.len(), 1, "the startup prune is announced");
        assert!([first, second].contains(&pruned[0]));
        let kept = if pruned[0] == first { second } else { first };
        assert_eq!(remaining, HashSet::from([kept]));
        assert!(!exists(pruned[0]) && exists(kept));
        // 24 + 19 bytes: within 48 once the bound is raised.
        install_audio_cache(limited_cache, Some(48));
        cache_completed_download(third, song_uri.clone(), audio_cache(&limited, &song_uri), completed_file(), cache_epoch()).await;
        assert!(exists(kept) && exists(third));
        assert!(drain_removals(&mut receiver).is_empty(), "nothing is pruned within the bound");
        // Playing the older file makes the download the least recently used.
        let third_key = cache_root(limited_cache).unwrap().join("keys").join(third.to_base16().unwrap());
        fs::create_dir_all(third_key.parent().unwrap()).unwrap();
        fs::write(&third_key, [9u8; 16]).unwrap();
        assert!(third_key.exists());
        assert!(AudioFile::open(&limited, kept, 1, &song_uri, cache_epoch()).await.unwrap().is_cached());
        cache_completed_download(fourth, song_uri.clone(), audio_cache(&limited, &song_uri), completed_file(), cache_epoch()).await;
        assert_eq!(drain_removals(&mut receiver), vec![third], "exactly the least recently used file is pruned and named");
        assert!(exists(kept) && exists(fourth) && !exists(third));
        assert!(!third_key.exists(), "pruning an audio file removes its matching audio/keys/<file_id> file");
        // A clear and a decoder removal leave no phantom size behind.
        clear_cached_audio(limited_cache).unwrap();
        for file_id in [first, second] {
            cache_completed_download(file_id, song_uri.clone(), audio_cache(&limited, &song_uri), completed_file(), cache_epoch()).await;
        }
        remove_cached_audio(&limited, &song_uri, first, cache_epoch()).unwrap();
        cache_completed_download(third, song_uri.clone(), audio_cache(&limited, &song_uri), completed_file(), cache_epoch()).await;
        assert!(exists(second) && exists(third));
        assert!(drain_removals(&mut receiver).is_empty(), "removed files no longer count against the bound");

        // Staged files inside the audio cache dir commit via atomic rename even
        // while a streaming reader handle is still open, and stale staging files
        // are swept on startup.
        let staging_dir = cache_root(limited_cache).unwrap().join(STAGING_DIR);
        fs::create_dir_all(&staging_dir).unwrap();
        let stale = staging_dir.join("stale-temp");
        fs::write(&stale, b"stale").unwrap();
        let _ = install_audio_cache(limited_cache, Some(48));
        assert!(!stale.exists(), "startup sweeps stale staging files");
        let staged_id = FileId::from_raw(&[214; 20]);
        let mut staged = NamedTempFile::new_in(&staging_dir).unwrap();
        staged.write_all(b"zero-copy staged payload").unwrap();
        staged.rewind().unwrap();
        let mut reader = staged.reopen().unwrap();
        commit_staged_file(limited_cache, staged_id, staged).unwrap();
        assert_eq!(fs::read(limited_cache.file_path(staged_id).unwrap()).unwrap(), b"zero-copy staged payload");
        let mut read_back = Vec::new();
        reader.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, b"zero-copy staged payload");
    }
}
