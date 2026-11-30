use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use librespot_audio::{AudioDecrypt, AudioFile, KeySource, StreamLoaderController};
use librespot_core::{FileId, Session, SpotifyId, SpotifyUri, cache::Cache};
use librespot_metadata::audio::{AudioFileFormat, AudioFiles, AudioItem};
use spotifine_common::atomic::replace_file_atomically;
use spotifine_common::protocol::TrackWaveform;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer, Signal};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::sync::{Semaphore, mpsc};

const SAMPLE_RATE: u64 = 44_100;
const CHANNELS: usize = 2;
pub const INTERVAL_MS: u16 = 1;
const SPOTIFY_OGG_HEADER_END: u64 = 0xa7;
const WAVEFORM_CACHE_VERSION: u16 = 2;
const WAVEFORM_HEADER_LEN: usize = 28;
const MAX_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Audio format preference order, aligned with playback's `Bitrate::Bitrate320`
/// selection so uncached waveform extraction downloads and caches the exact
/// file playback will use instead of polluting the persistent audio cache with
/// a throwaway 96 kbps copy and triggering false `Downloaded` badges.
const SUPPORTED_FORMATS: &[(AudioFileFormat, usize)] = &[
    (AudioFileFormat::OGG_VORBIS_320, 40 * 1_024),
    (AudioFileFormat::OGG_VORBIS_160, 20 * 1_024),
    (AudioFileFormat::OGG_VORBIS_96, 12 * 1_024),
    (AudioFileFormat::MP3_320, 40 * 1_024),
    (AudioFileFormat::MP3_256, 32 * 1_024),
    (AudioFileFormat::MP3_160, 20 * 1_024),
    (AudioFileFormat::MP3_96, 12 * 1_024),
];

#[derive(Debug)]
pub struct WorkerOutcome {
    track_id: String,
    generation: u64,
    result: Result<TrackWaveform, String>,
}

struct Job {
    generation: u64,
    cancellation: Arc<AtomicBool>,
    request_ids: Vec<String>,
}

#[derive(Default)]
struct JobBook {
    next_generation: u64,
    jobs: HashMap<String, Job>,
}

impl JobBook {
    fn join_or_insert(
        &mut self,
        track_id: &str,
        request_id: String,
    ) -> Option<(u64, Arc<AtomicBool>)> {
        if let Some(job) = self.jobs.get_mut(track_id) {
            job.request_ids.push(request_id);
            return None;
        }
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        let cancellation = Arc::new(AtomicBool::new(false));
        self.jobs.insert(
            track_id.to_owned(),
            Job {
                generation,
                cancellation: cancellation.clone(),
                request_ids: vec![request_id],
            },
        );
        Some((generation, cancellation))
    }

    fn finish(&mut self, track_id: &str, generation: u64) -> Vec<String> {
        if self.jobs.get(track_id).map(|job| job.generation) != Some(generation) {
            return Vec::new();
        }
        self.jobs
            .remove(track_id)
            .map_or_else(Vec::new, |job| job.request_ids)
    }

    fn cancel(&mut self, track_id: &str) -> Vec<String> {
        let Some(job) = self.jobs.remove(track_id) else {
            return Vec::new();
        };
        job.cancellation.store(true, Ordering::Release);
        job.request_ids
    }

    fn cancel_all(&mut self) -> Vec<String> {
        let mut requests = Vec::new();
        for (_, job) in self.jobs.drain() {
            job.cancellation.store(true, Ordering::Release);
            requests.extend(job.request_ids);
        }
        requests
    }
}

/// What the artifact a response was built from looked like.
///
/// A cached response carries the payload a `.wfm` file held, which is only an
/// answer while that file is still the file it was read from: an artifact
/// rewritten or corrupted after the entry was built would otherwise be served
/// from memory with its size check, its checksum and its bin walk all skipped.
/// Size and mtime are enough to notice a replacement, and cost one
/// `metadata()` call where finding out by re-reading costs ~840 KB.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ArtifactIdentity {
    len: u64,
    modified: Option<SystemTime>,
}

impl ArtifactIdentity {
    fn of(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }

    /// `false` for a file that changed, and for one that is gone: only the
    /// artifact this identity was taken from can vouch for the payload.
    fn matches(&self, path: &Path) -> bool {
        Self::of(path).is_some_and(|current| current == *self)
    }
}

/// Metadata for a verified `.wfm` artifact kept in memory so warm lookups send
/// only the ~110-byte file key over IPC instead of megabytes of base64 JSON.
#[derive(Clone)]
struct CachedWaveform {
    duration_ms: u32,
    interval_ms: u16,
    bin_count: u32,
    file_id: Arc<str>,
}

impl CachedWaveform {
    fn to_track_waveform(&self, track_id: String) -> TrackWaveform {
        TrackWaveform {
            track_id,
            duration_ms: self.duration_ms,
            interval_ms: self.interval_ms,
            bin_count: self.bin_count,
            peaks_base64: String::new(),
            file_id: Some(self.file_id.to_string()),
        }
    }
}

/// A finished response and the artifact it was read from.
struct CachedResponse {
    identity: ArtifactIdentity,
    waveform: CachedWaveform,
}

/// Finished responses for the audio files most recently asked for.
///
/// A warm request re-read the whole artifact off disk, checksummed it,
/// validated every bin, and base64-encoded ~840 KB — 7-9 ms for a
/// three-and-a-half-minute track, and the encode copies the payload again on
/// top of the read. None of that depends on *which* track id asked: the key is
/// the audio file and its duration, so an entry here is the answer to the
/// artifact's own content, and the disk artifact stays the source of truth —
/// every entry records the identity of the file it was read from and a hit
/// that no longer matches it is a miss, so a replaced artifact is decoded
/// again instead of answered from here. An eviction or a restart behaves
/// exactly as today — one cold read later — and the artifact is still what a
/// decode is validated against and written to.
#[derive(Default)]
struct ResponseCache {
    /// Insertion order, oldest first. A hit deliberately does not re-insert:
    /// the answer did not change, and refreshing the order would only churn
    /// which entries survive.
    order: VecDeque<(FileId, u32)>,
    responses: HashMap<(FileId, u32), CachedResponse>,
}

/// Small on purpose. This makes revisiting a handful of tracks cheap — the
/// waveform panel, a queue stepped back and forth — rather than mirroring the
/// disk cache, which is bounded separately and has a much larger budget.
const RESPONSE_CACHE_CAPACITY: usize = 8;

impl ResponseCache {
    fn get(&self, file_id: FileId, duration_ms: u32) -> Option<&CachedResponse> {
        self.responses.get(&(file_id, duration_ms))
    }

    fn insert(
        &mut self,
        file_id: FileId,
        duration_ms: u32,
        identity: ArtifactIdentity,
        waveform: CachedWaveform,
    ) {
        let key = (file_id, duration_ms);
        if self
            .responses
            .insert(key, CachedResponse { identity, waveform })
            .is_none()
        {
            self.order.push_back(key);
        }
        if self.order.len() > RESPONSE_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.responses.remove(&oldest);
            }
        }
    }
}

/// Extracts the cached entry without holding the mutex across filesystem I/O
/// or cloning the base64 payload.
fn lookup_cached_entry(
    responses: &Mutex<ResponseCache>,
    file_id: FileId,
    duration_ms: u32,
) -> Option<(ArtifactIdentity, CachedWaveform)> {
    let cache = responses.lock().ok()?;
    let entry = cache.get(file_id, duration_ms)?;
    Some((entry.identity, entry.waveform.clone()))
}

fn store_cached_entry(
    responses: &Mutex<ResponseCache>,
    file_id: FileId,
    duration_ms: u32,
    identity: ArtifactIdentity,
    waveform: CachedWaveform,
) {
    if let Ok(mut cache) = responses.lock() {
        cache.insert(file_id, duration_ms, identity, waveform);
    }
}

/// In-memory index of `.wfm` files in the waveform cache directory so cold
/// writes update and prune the cache in O(1) without rescanning the directory.
#[derive(Default)]
struct DiskCacheIndex {
    total_bytes: u64,
    entries: HashMap<PathBuf, (SystemTime, u64)>,
}

impl DiskCacheIndex {
    fn scan_and_prune(directory: &Path, limit: u64) -> Result<Self, String> {
        let mut index = Self::default();
        for entry in fs::read_dir(directory)
            .map_err(|error| format!("could not read waveform cache: {error}"))?
        {
            let entry =
                entry.map_err(|error| format!("could not read waveform cache entry: {error}"))?;
            let metadata = entry
                .metadata()
                .map_err(|error| format!("could not inspect waveform cache entry: {error}"))?;
            if !metadata.is_file() {
                continue;
            }
            let size = metadata.len();
            let accessed = metadata
                .accessed()
                .or_else(|_| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            index.total_bytes = index.total_bytes.saturating_add(size);
            index.entries.insert(entry.path(), (accessed, size));
        }
        let evicted = index.evict_over_limit(limit, None);
        remove_evicted_files(&evicted)?;
        Ok(index)
    }

    fn evict_over_limit(&mut self, limit: u64, preserve: Option<&Path>) -> Vec<PathBuf> {
        if self.total_bytes <= limit {
            return Vec::new();
        }
        let mut candidates: Vec<(SystemTime, PathBuf, u64)> = self
            .entries
            .iter()
            .filter(|(path, _)| preserve != Some(path.as_path()))
            .map(|(path, &(accessed, size))| (accessed, path.clone(), size))
            .collect();
        candidates
            .sort_unstable_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        let mut evicted = Vec::new();
        for (_, path, size) in candidates {
            if self.total_bytes <= limit {
                break;
            }
            if self.entries.remove(&path).is_some() {
                self.total_bytes = self.total_bytes.saturating_sub(size);
                evicted.push(path);
            }
        }
        evicted
    }

    fn record_write(
        index: &Mutex<Self>,
        path: PathBuf,
        size: u64,
        limit: u64,
    ) -> Result<(), String> {
        let evicted = {
            let mut guard = index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((_, previous_size)) = guard.entries.remove(&path) {
                guard.total_bytes = guard.total_bytes.saturating_sub(previous_size);
            }
            guard.total_bytes = guard.total_bytes.saturating_add(size);
            let preserve = path.clone();
            guard.entries.insert(path, (SystemTime::now(), size));
            guard.evict_over_limit(limit, Some(&preserve))
        };
        remove_evicted_files(&evicted)
    }

    fn touch(index: &Mutex<Self>, path: &Path) {
        let mut guard = index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((accessed, _)) = guard.entries.get_mut(path) {
            *accessed = SystemTime::now();
        }
    }

    fn remove(index: &Mutex<Self>, path: &Path) {
        let mut guard = index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, size)) = guard.entries.remove(path) {
            guard.total_bytes = guard.total_bytes.saturating_sub(size);
        }
    }
}

fn remove_evicted_files(paths: &[PathBuf]) -> Result<(), String> {
    for path in paths {
        if let Err(error) = fs::remove_file(path) {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(format!(
                    "could not prune waveform cache {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Owns all waveform jobs for the engine process. Unique tracks share one
/// process-wide permit; requests for the same track share one generation and
/// fan its eventual result out to every waiter.
pub struct WaveformService {
    cache: Cache,
    cache_directory: PathBuf,
    worker: Arc<Semaphore>,
    outcomes: mpsc::UnboundedSender<WorkerOutcome>,
    responses: Arc<Mutex<ResponseCache>>,
    disk_cache: Arc<Mutex<DiskCacheIndex>>,
    jobs: JobBook,
}

impl WaveformService {
    pub fn new(
        cache: Cache,
        state_directory: &Path,
    ) -> Result<(Self, mpsc::UnboundedReceiver<WorkerOutcome>), String> {
        let cache_directory = state_directory.join("waveforms").join("v1");
        fs::create_dir_all(&cache_directory)
            .map_err(|error| format!("could not create waveform cache: {error}"))?;
        remove_temporary_files(&cache_directory);
        let disk_cache = DiskCacheIndex::scan_and_prune(&cache_directory, MAX_CACHE_BYTES)?;
        let (outcomes, receiver) = mpsc::unbounded_channel();
        Ok((
            Self {
                cache,
                cache_directory,
                worker: Arc::new(Semaphore::new(1)),
                outcomes,
                responses: Arc::new(Mutex::new(ResponseCache::default())),
                disk_cache: Arc::new(Mutex::new(disk_cache)),
                jobs: JobBook::default(),
            },
            receiver,
        ))
    }

    pub fn request(&mut self, request_id: String, track_id: String, session: Session) {
        let Some((generation, cancellation)) = self.jobs.join_or_insert(&track_id, request_id)
        else {
            return;
        };
        let cache = self.cache.clone();
        let cache_directory = self.cache_directory.clone();
        let worker = self.worker.clone();
        let outcomes = self.outcomes.clone();
        let responses = self.responses.clone();
        let disk_cache = self.disk_cache.clone();
        tokio::spawn(drive_job(
            outcomes,
            track_id.clone(),
            generation,
            run_job(
                session,
                cache,
                cache_directory,
                track_id,
                cancellation,
                worker,
                responses,
                disk_cache,
                librespot_audio::cache_epoch(),
            ),
        ));
    }

    /// Returns get-request ids that should immediately receive cancellation.
    pub fn cancel(&mut self, track_id: &str) -> Vec<String> {
        self.jobs.cancel(track_id)
    }

    /// Ignores stale outcomes from an earlier, cancelled generation.
    pub fn complete(
        &mut self,
        outcome: WorkerOutcome,
    ) -> Option<(Vec<String>, Result<TrackWaveform, String>)> {
        let request_ids = self.jobs.finish(&outcome.track_id, outcome.generation);
        (!request_ids.is_empty()).then_some((request_ids, outcome.result))
    }

    pub fn shutdown(&mut self) -> Vec<String> {
        self.worker.close();
        self.jobs.cancel_all()
    }
}

/// Runs one decode job on a task of its own so a panic inside it becomes an
/// observable [`WorkerOutcome`] failure instead of silently dropping the only
/// sender and stranding the job book entry — and every queued request id
/// waiting on it — forever.
async fn drive_job(
    outcomes: mpsc::UnboundedSender<WorkerOutcome>,
    track_id: String,
    generation: u64,
    job: impl Future<Output = Result<TrackWaveform, String>> + Send + 'static,
) {
    let result = match tokio::spawn(job).await {
        Ok(result) => result,
        Err(error) => Err(format!("waveform worker panicked: {error}")),
    };
    let _ = outcomes.send(WorkerOutcome {
        track_id,
        generation,
        result,
    });
}

enum CacheLookup {
    MemoryHit(CachedWaveform),
    DiskHit {
        identity: Option<ArtifactIdentity>,
        waveform: CachedWaveform,
    },
    Miss,
}

async fn run_job(
    session: Session,
    cache: Cache,
    cache_directory: PathBuf,
    requested_track_id: String,
    cancellation: Arc<AtomicBool>,
    worker: Arc<Semaphore>,
    responses: Arc<Mutex<ResponseCache>>,
    disk_cache: Arc<Mutex<DiskCacheIndex>>,
    cache_epoch: u64,
) -> Result<TrackWaveform, String> {
    check_cancelled(&cancellation)?;
    let _permit = worker
        .acquire_owned()
        .await
        .map_err(|_| "waveform service is shutting down".to_owned())?;
    check_cancelled(&cancellation)?;

    let uri = SpotifyUri::from_uri(&format!("spotify:track:{requested_track_id}"))
        .map_err(|error| format!("invalid Spotify track id: {error}"))?;
    let item = resolve_audio_item(&session, uri, &cancellation).await?;
    check_cancelled(&cancellation)?;
    let resolved_spotify_id: SpotifyId = (&item.track_id)
        .try_into()
        .map_err(|error| format!("invalid resolved Spotify track id: {error}"))?;
    let (format, file_id, bytes_per_second) = select_file(&item.files, &cache)?;
    let duration_ms = item.duration_ms;

    // Extract any cached response under the mutex without FS I/O, then validate
    // its artifact identity and (on miss) read/validate from disk on a blocking
    // thread so async workers never block on `metadata()` or file I/O.
    let file_key = file_id
        .to_base16()
        .map_err(|error| format!("could not encode waveform cache key: {error}"))?;
    let path = cache_directory.join(format!("{file_key}.wfm"));
    let cached_entry = lookup_cached_entry(&responses, file_id, duration_ms);
    let cached_path = path.clone();
    let lookup_file_key = file_key.clone();
    let lookup_disk_cache = disk_cache.clone();
    let lookup = tokio::task::spawn_blocking(move || -> Result<CacheLookup, String> {
        if let Some((identity, waveform)) = cached_entry {
            if identity.matches(&cached_path) {
                DiskCacheIndex::touch(&lookup_disk_cache, &cached_path);
                return Ok(CacheLookup::MemoryHit(waveform));
            }
        }
        let Some(payload) =
            read_or_invalidate_artifact(&cached_path, duration_ms, Some(&lookup_disk_cache))?
        else {
            return Ok(CacheLookup::Miss);
        };
        let identity = ArtifactIdentity::of(&cached_path);
        DiskCacheIndex::touch(&lookup_disk_cache, &cached_path);
        let waveform = cached_waveform(duration_ms, &payload, &lookup_file_key)?;
        Ok(CacheLookup::DiskHit { identity, waveform })
    })
    .await
    .map_err(|error| format!("waveform cache reader failed: {error}"))??;
    check_cancelled(&cancellation)?;
    match lookup {
        CacheLookup::MemoryHit(waveform) => {
            return Ok(waveform.to_track_waveform(requested_track_id));
        }
        CacheLookup::DiskHit { identity, waveform } => {
            if let Some(identity) = identity {
                store_cached_entry(&responses, file_id, duration_ms, identity, waveform.clone());
            }
            return Ok(waveform.to_track_waveform(requested_track_id));
        }
        CacheLookup::Miss => {}
    }

    // As in playback, a kept key the file will not decode with gets one
    // chance to be replaced by Spotify's before the file is blamed.
    let mut kept_key_rejected = false;
    let decoded = loop {
        check_cancelled(&cancellation)?;
        let encrypted = AudioFile::open(&session, file_id, bytes_per_second, &item.track_id, cache_epoch)
            .await
            .map_err(|error| format!("could not open track audio: {error}"))?;
        check_cancelled(&cancellation)?;
        let controller = encrypted
            .get_stream_loader_controller()
            .map_err(|error| format!("could not control track audio stream: {error}"))?;
        check_cancelled(&cancellation)?;
        let (key, source) = librespot_audio::audio_key(
            &session, &item.track_id, resolved_spotify_id, file_id, cache_epoch,
        )
        .await
        .map_err(|failure| format!("could not decrypt track audio: the audio key was {failure}"))?;
        check_cancelled(&cancellation)?;

        let decoded_cancel = cancellation.clone();
        let decoded = tokio::task::spawn_blocking(move || {
            decode_audio(
                AudioDecrypt::new(Some(key), encrypted),
                controller,
                format,
                duration_ms,
                &decoded_cancel,
            )
        })
        .await
        .map_err(|error| format!("waveform decoder worker failed: {error}"))?;
        check_cancelled(&cancellation)?;
        match decoded {
            Err(_) if source == KeySource::Kept && !kept_key_rejected => {
                librespot_audio::forget_audio_key(&session, &item.track_id, file_id);
                kept_key_rejected = true;
            }
            decoded => break decoded?,
        }
    };

    let write_path = path.clone();
    let write_file_key = file_key;
    let (identity, waveform) = tokio::task::spawn_blocking(move || {
        write_artifact_atomic(&write_path, duration_ms, &decoded)?;
        let identity = ArtifactIdentity::of(&write_path);
        let written_size = identity
            .map(|id| id.len)
            .unwrap_or((WAVEFORM_HEADER_LEN + decoded.len()) as u64);
        DiskCacheIndex::record_write(&disk_cache, write_path, written_size, MAX_CACHE_BYTES)?;
        let waveform = cached_waveform(duration_ms, &decoded, &write_file_key)?;
        Ok::<_, String>((identity, waveform))
    })
    .await
    .map_err(|error| format!("waveform cache writer failed: {error}"))??;
    check_cancelled(&cancellation)?;
    if let Some(identity) = identity {
        store_cached_entry(&responses, file_id, duration_ms, identity, waveform.clone());
    }
    Ok(waveform.to_track_waveform(requested_track_id))
}

async fn resolve_audio_item(
    session: &Session,
    uri: SpotifyUri,
    cancellation: &AtomicBool,
) -> Result<AudioItem, String> {
    check_cancelled(cancellation)?;
    let mut item = AudioItem::get_file(session, uri)
        .await
        .map_err(|error| format!("could not load track audio metadata: {error}"))?;
    check_cancelled(cancellation)?;
    if let Err(error) = &item.availability {
        return Err(format!("track audio is unavailable: {error}"));
    }
    if !item.files.is_empty() {
        return Ok(item);
    }
    let alternatives = item
        .alternatives
        .take()
        .ok_or_else(|| "track has no supported audio file or alternative".to_owned())?;
    for alternative in alternatives.0 {
        check_cancelled(cancellation)?;
        let candidate = AudioItem::get_file(session, alternative).await;
        check_cancelled(cancellation)?;
        if let Ok(candidate) = candidate {
            if candidate.availability.is_ok() && !candidate.files.is_empty() {
                return Ok(candidate);
            }
        }
    }
    Err("track has no available alternative with supported audio".to_owned())
}

fn select_file(
    files: &AudioFiles,
    cache: &Cache,
) -> Result<(AudioFileFormat, FileId, usize), String> {
    let find = |cached_only: bool| {
        SUPPORTED_FORMATS.iter().find_map(|(format, rate)| {
            let file_id = files.get(format).copied()?;
            let is_cached = cache.file_path(file_id).is_some_and(|path| path.is_file());
            (!cached_only || is_cached).then_some((*format, file_id, *rate))
        })
    };
    find(true)
        .or_else(|| find(false))
        .ok_or_else(|| "track has no supported audio file for waveform extraction".to_owned())
}

fn decode_audio(
    decrypted: AudioDecrypt<AudioFile>,
    controller: StreamLoaderController,
    format: AudioFileFormat,
    duration_ms: u32,
    cancellation: &AtomicBool,
) -> Result<Vec<u8>, String> {
    check_cancelled(cancellation)?;
    let offset = if AudioFiles::is_ogg_vorbis(format) {
        SPOTIFY_OGG_HEADER_END
    } else {
        0
    };
    let source = Subfile::new(decrypted, offset, controller.len() as u64)
        .map_err(|error| format!("could not open decoded audio: {error}"))?;
    let mut hint = Hint::new();
    if let Some(mime) = AudioFiles::mime_type(format) {
        hint.mime_type(mime);
    }
    let mss = MediaSourceStream::new(
        Box::new(source),
        MediaSourceStreamOptions {
            buffer_len: librespot_audio::AudioFetchParams::get().minimum_download_size,
        },
    );
    let format_opts = FormatOptions {
        enable_gapless: true,
        ..Default::default()
    };
    let mut probe_result = symphonia::default::get_probe()
        .format(&hint, mss, &format_opts, &MetadataOptions::default())
        .map_err(|error| format!("could not decode track audio: {error}"))?;
    let track = probe_result
        .format
        .default_track()
        .ok_or_else(|| "could not decode track audio: missing default track".to_owned())?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|error| format!("could not decode track audio: {error}"))?;
    let rate = decoder
        .codec_params()
        .sample_rate
        .ok_or_else(|| "could not decode track audio: missing sample rate".to_owned())?;
    if u64::from(rate) != SAMPLE_RATE {
        return Err(format!(
            "could not decode track audio: unsupported sample rate {rate}"
        ));
    }
    let channels = decoder
        .codec_params()
        .channels
        .ok_or_else(|| "could not decode track audio: missing channel configuration".to_owned())?;
    if channels.count() != CHANNELS {
        return Err(format!(
            "could not decode track audio: unsupported channel count {}",
            channels.count()
        ));
    }
    probe_result
        .format
        .seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Duration::ZERO.into(),
                track_id: None,
            },
        )
        .map_err(|error| format!("could not seek decoded audio: {error}"))?;
    decoder.reset();
    controller.set_stream_mode();

    let mut envelope = Envelope::new(duration_ms)?;
    let mut sample_buffer: Option<SampleBuffer<f32>> = None;
    loop {
        check_cancelled(cancellation)?;
        let packet = match probe_result.format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(error) => {
                return Err(format!("could not decode track waveform: {error}"));
            }
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(AudioBufferRef::F32(audio_buf))
                if audio_buf.spec().channels.count() == CHANNELS =>
            {
                if audio_buf.frames() == 0 {
                    continue;
                }
                envelope.push_planar_stereo_f32(audio_buf.chan(0), audio_buf.chan(1))?;
            }
            Ok(other) => {
                let needed = other.frames() * other.spec().channels.count();
                let buf = match sample_buffer.as_mut() {
                    Some(buf) if buf.capacity() >= needed => buf,
                    _ => {
                        let spec = *other.spec();
                        let duration = other.capacity().max(other.frames()) as u64;
                        sample_buffer.insert(SampleBuffer::new(duration, spec))
                    }
                };
                buf.copy_interleaved_ref(other);
                let samples = buf.samples();
                if samples.is_empty() {
                    continue;
                }
                envelope.push_interleaved_stereo_f32(samples)?;
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(error) => {
                return Err(format!("could not decode track waveform: {error}"));
            }
        }
        if envelope.is_full() {
            break;
        }
    }
    check_cancelled(cancellation)?;
    Ok(envelope.finish())
}

struct Envelope {
    payload: Vec<u8>,
    payload_len: usize,
    remaining_frames: u64,
    bin_phase: u64,
    partial: Option<(i16, i16)>,
}

impl Envelope {
    fn new(duration_ms: u32) -> Result<Self, String> {
        let bin_count = bin_count(duration_ms);
        let payload_len = bin_count
            .checked_mul(4)
            .ok_or_else(|| "waveform is too large".to_owned())?;
        let artifact_len = WAVEFORM_HEADER_LEN
            .checked_add(payload_len)
            .ok_or_else(|| "waveform artifact length overflowed".to_owned())?;
        if u64::try_from(artifact_len).map_or(true, |length| length > MAX_ARTIFACT_BYTES) {
            return Err("waveform exceeds the 16 MiB artifact limit".to_owned());
        }
        Ok(Self {
            payload: Vec::with_capacity(payload_len),
            payload_len,
            remaining_frames: u64::from(duration_ms) * SAMPLE_RATE / 1_000,
            bin_phase: 0,
            partial: None,
        })
    }

    fn push_planar_stereo_f32(&mut self, left: &[f32], right: &[f32]) -> Result<(), String> {
        if left.len() != right.len() {
            return Err("decoded planar stereo packet had mismatched channel lengths".to_owned());
        }
        let frames = self.remaining_frames.min(left.len() as u64) as usize;
        self.remaining_frames -= frames as u64;
        let left = &left[..frames];
        let right = &right[..frames];
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: the AVX2 packet loop is guarded once per decoder packet.
            unsafe { self.push_planar_bins_avx2(left, right) };
            return Ok(());
        }
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: NEON is always available on aarch64.
            unsafe { self.push_planar_bins_neon(left, right) };
            return Ok(());
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            self.push_planar_bins(left, right, scalar_planar_extrema_f32);
            Ok(())
        }
    }

    fn push_interleaved_stereo_f32(&mut self, samples: &[f32]) -> Result<(), String> {
        if samples.len() % CHANNELS != 0 {
            return Err("decoded stereo packet ended with a partial frame".to_owned());
        }
        let frames = self.remaining_frames.min((samples.len() / CHANNELS) as u64);
        self.remaining_frames -= frames;
        let samples = &samples[..frames as usize * CHANNELS];
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: the AVX2 packet loop is guarded once per decoder packet.
            unsafe { self.push_interleaved_bins_avx2(samples) };
            return Ok(());
        }
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: NEON is always available on aarch64.
            unsafe { self.push_interleaved_bins_neon(samples) };
            return Ok(());
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            self.push_interleaved_bins(samples, scalar_interleaved_extrema_f32);
            Ok(())
        }
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[target_feature(enable = "avx2")]
    unsafe fn push_planar_bins_avx2(&mut self, left: &[f32], right: &[f32]) {
        self.push_planar_bins(left, right, |l, r| {
            // SAFETY: this whole loop runs with AVX2 enabled.
            unsafe { avx2_planar_extrema_f32(l, r) }
        });
    }

    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "neon")]
    unsafe fn push_planar_bins_neon(&mut self, left: &[f32], right: &[f32]) {
        self.push_planar_bins(left, right, |l, r| {
            // SAFETY: this whole loop runs with NEON enabled.
            unsafe { neon_planar_extrema_f32(l, r) }
        });
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[target_feature(enable = "avx2")]
    unsafe fn push_interleaved_bins_avx2(&mut self, samples: &[f32]) {
        self.push_interleaved_bins(samples, |span| {
            // SAFETY: this whole loop runs with AVX2 enabled.
            unsafe { avx2_interleaved_extrema_f32(span) }
        });
    }

    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "neon")]
    unsafe fn push_interleaved_bins_neon(&mut self, samples: &[f32]) {
        self.push_interleaved_bins(samples, |span| {
            // SAFETY: this whole loop runs with NEON enabled.
            unsafe { neon_interleaved_extrema_f32(span) }
        });
    }

    #[inline(always)]
    fn push_planar_bins(
        &mut self,
        mut left: &[f32],
        mut right: &[f32],
        extrema: impl Fn(&[f32], &[f32]) -> (i16, i16),
    ) {
        const BIN_PHASE: u64 = SAMPLE_RATE * INTERVAL_MS as u64;
        while !left.is_empty() {
            // Starting at phase zero, the first bin holds 45 frames; the
            // residual 900 then makes the next bin hold 44, not another 45.
            let until_boundary = (BIN_PHASE - self.bin_phase).div_ceil(1_000) as usize;
            let frames = until_boundary.min(left.len());
            let (l_span, l_rest) = left.split_at(frames);
            let (r_span, r_rest) = right.split_at(frames);
            let (mut low, mut high) = extrema(l_span, r_span);
            if let Some((previous_low, previous_high)) = self.partial.take() {
                low = low.min(previous_low);
                high = high.max(previous_high);
            }
            self.bin_phase += frames as u64 * 1_000;
            if self.bin_phase >= BIN_PHASE {
                self.bin_phase -= BIN_PHASE;
                self.append_peak(low, high);
            } else {
                self.partial = Some((low, high));
            }
            left = l_rest;
            right = r_rest;
        }
    }

    #[inline(always)]
    fn push_interleaved_bins(
        &mut self,
        mut samples: &[f32],
        extrema: impl Fn(&[f32]) -> (i16, i16),
    ) {
        const BIN_PHASE: u64 = SAMPLE_RATE * INTERVAL_MS as u64;
        while !samples.is_empty() {
            let until_boundary = (BIN_PHASE - self.bin_phase).div_ceil(1_000) as usize;
            let frames = until_boundary.min(samples.len() / CHANNELS);
            let (span, rest) = samples.split_at(frames * CHANNELS);
            let (mut low, mut high) = extrema(span);
            if let Some((previous_low, previous_high)) = self.partial.take() {
                low = low.min(previous_low);
                high = high.max(previous_high);
            }
            self.bin_phase += frames as u64 * 1_000;
            if self.bin_phase >= BIN_PHASE {
                self.bin_phase -= BIN_PHASE;
                self.append_peak(low, high);
            } else {
                self.partial = Some((low, high));
            }
            samples = rest;
        }
    }

    fn append_peak(&mut self, low: i16, high: i16) {
        let [l0, l1] = low.to_le_bytes();
        let [h0, h1] = high.to_le_bytes();
        self.payload.extend_from_slice(&[l0, l1, h0, h1]);
    }

    fn is_full(&self) -> bool {
        self.remaining_frames == 0
    }

    fn finish(mut self) -> Vec<u8> {
        if let Some((low, high)) = self.partial {
            self.append_peak(low, high);
        }
        self.payload.resize(self.payload_len, 0);
        self.payload
    }
}

// On finite PCM the quantizer is monotone: reducing both channels before
// rounding yields the same two i16s as quantizing each frame's min and max.
fn scalar_planar_extrema_f32(left: &[f32], right: &[f32]) -> (i16, i16) {
    let mut low = f32::INFINITY;
    let mut high = f32::NEG_INFINITY;
    for (&l, &r) in left.iter().zip(right.iter()) {
        if !l.is_finite() || !r.is_finite() {
            return nonfinite_planar_extrema_f32(left, right);
        }
        low = low.min(l).min(r);
        high = high.max(l).max(r);
    }
    (quantize_f32(low), quantize_f32(high))
}

fn scalar_interleaved_extrema_f32(samples: &[f32]) -> (i16, i16) {
    let mut low = f32::INFINITY;
    let mut high = f32::NEG_INFINITY;
    for &sample in samples {
        if !sample.is_finite() {
            return nonfinite_interleaved_extrema_f32(samples);
        }
        low = low.min(sample);
        high = high.max(sample);
    }
    (quantize_f32(low), quantize_f32(high))
}

#[cfg(target_arch = "x86")]
type M256 = std::arch::x86::__m256;
#[cfg(target_arch = "x86_64")]
type M256 = std::arch::x86_64::__m256;

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_reduce_f32(lows: M256, highs: M256) -> (f32, f32) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let lo128 = _mm_min_ps(_mm256_castps256_ps128(lows), _mm256_extractf128_ps::<1>(lows));
    let lo64 = _mm_min_ps(lo128, _mm_movehl_ps(lo128, lo128));
    let lo32 = _mm_min_ss(lo64, _mm_shuffle_ps::<1>(lo64, lo64));
    let low = _mm_cvtss_f32(lo32);

    let hi128 = _mm_max_ps(_mm256_castps256_ps128(highs), _mm256_extractf128_ps::<1>(highs));
    let hi64 = _mm_max_ps(hi128, _mm_movehl_ps(hi128, hi128));
    let hi32 = _mm_max_ss(hi64, _mm_shuffle_ps::<1>(hi64, hi64));
    let high = _mm_cvtss_f32(hi32);
    (low, high)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_planar_extrema_f32(left: &[f32], right: &[f32]) -> (i16, i16) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let mut lows = _mm256_set1_ps(f32::INFINITY);
    let mut highs = _mm256_set1_ps(f32::NEG_INFINITY);
    let exponent = _mm256_set1_epi32(0x7f80_0000_u32 as i32);
    let mut nonfinite = _mm256_setzero_si256();
    let mut l_groups = left.chunks_exact(8);
    let mut r_groups = right.chunks_exact(8);
    for (l_group, r_group) in (&mut l_groups).zip(&mut r_groups) {
        // SAFETY: every chunk has eight f32s; alignment is not required.
        let l = unsafe { _mm256_loadu_ps(l_group.as_ptr()) };
        let r = unsafe { _mm256_loadu_ps(r_group.as_ptr()) };
        lows = _mm256_min_ps(lows, _mm256_min_ps(l, r));
        highs = _mm256_max_ps(highs, _mm256_max_ps(l, r));
        let l_exp = _mm256_and_si256(_mm256_castps_si256(l), exponent);
        let r_exp = _mm256_and_si256(_mm256_castps_si256(r), exponent);
        nonfinite = _mm256_or_si256(
            nonfinite,
            _mm256_or_si256(
                _mm256_cmpeq_epi32(l_exp, exponent),
                _mm256_cmpeq_epi32(r_exp, exponent),
            ),
        );
    }
    let l_tail = l_groups.remainder();
    let r_tail = r_groups.remainder();
    if _mm256_testz_si256(nonfinite, nonfinite) == 0
        || l_tail.iter().any(|x| !x.is_finite())
        || r_tail.iter().any(|x| !x.is_finite())
    {
        return nonfinite_planar_extrema_f32(left, right);
    }
    let (mut low, mut high) = unsafe { avx2_reduce_f32(lows, highs) };
    for (&l, &r) in l_tail.iter().zip(r_tail.iter()) {
        low = low.min(l).min(r);
        high = high.max(l).max(r);
    }
    (quantize_f32(low), quantize_f32(high))
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_interleaved_extrema_f32(samples: &[f32]) -> (i16, i16) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let mut lows = _mm256_set1_ps(f32::INFINITY);
    let mut highs = _mm256_set1_ps(f32::NEG_INFINITY);
    let exponent = _mm256_set1_epi32(0x7f80_0000_u32 as i32);
    let mut nonfinite = _mm256_setzero_si256();
    let mut groups = samples.chunks_exact(8);
    for group in &mut groups {
        // SAFETY: every chunk has eight f32s; alignment is not required.
        let x = unsafe { _mm256_loadu_ps(group.as_ptr()) };
        lows = _mm256_min_ps(lows, x);
        highs = _mm256_max_ps(highs, x);
        let bits = _mm256_and_si256(_mm256_castps_si256(x), exponent);
        nonfinite = _mm256_or_si256(nonfinite, _mm256_cmpeq_epi32(bits, exponent));
    }
    let tail = groups.remainder();
    if _mm256_testz_si256(nonfinite, nonfinite) == 0 || tail.iter().any(|x| !x.is_finite()) {
        return nonfinite_interleaved_extrema_f32(samples);
    }
    let (mut low, mut high) = unsafe { avx2_reduce_f32(lows, highs) };
    for &sample in tail {
        low = low.min(sample);
        high = high.max(sample);
    }
    (quantize_f32(low), quantize_f32(high))
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn neon_planar_extrema_f32(left: &[f32], right: &[f32]) -> (i16, i16) {
    use std::arch::aarch64::*;

    let mut lows = vdupq_n_f32(f32::INFINITY);
    let mut highs = vdupq_n_f32(f32::NEG_INFINITY);
    let exponent = vdupq_n_u32(0x7f80_0000);
    let mut nonfinite = vdupq_n_u32(0);
    let mut l_groups = left.chunks_exact(4);
    let mut r_groups = right.chunks_exact(4);
    for (l_group, r_group) in (&mut l_groups).zip(&mut r_groups) {
        // SAFETY: every chunk has four f32s.
        let l = unsafe { vld1q_f32(l_group.as_ptr()) };
        let r = unsafe { vld1q_f32(r_group.as_ptr()) };
        lows = vminq_f32(lows, vminq_f32(l, r));
        highs = vmaxq_f32(highs, vmaxq_f32(l, r));
        let l_exp = vandq_u32(vreinterpretq_u32_f32(l), exponent);
        let r_exp = vandq_u32(vreinterpretq_u32_f32(r), exponent);
        nonfinite = vorrq_u32(
            nonfinite,
            vorrq_u32(vceqq_u32(l_exp, exponent), vceqq_u32(r_exp, exponent)),
        );
    }
    let l_tail = l_groups.remainder();
    let r_tail = r_groups.remainder();
    if vmaxvq_u32(nonfinite) != 0
        || l_tail.iter().any(|x| !x.is_finite())
        || r_tail.iter().any(|x| !x.is_finite())
    {
        return nonfinite_planar_extrema_f32(left, right);
    }
    let mut low = vminvq_f32(lows);
    let mut high = vmaxvq_f32(highs);
    for (&l, &r) in l_tail.iter().zip(r_tail.iter()) {
        low = low.min(l).min(r);
        high = high.max(l).max(r);
    }
    (quantize_f32(low), quantize_f32(high))
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn neon_interleaved_extrema_f32(samples: &[f32]) -> (i16, i16) {
    use std::arch::aarch64::*;

    let mut lows = vdupq_n_f32(f32::INFINITY);
    let mut highs = vdupq_n_f32(f32::NEG_INFINITY);
    let exponent = vdupq_n_u32(0x7f80_0000);
    let mut nonfinite = vdupq_n_u32(0);
    let mut groups = samples.chunks_exact(4);
    for group in &mut groups {
        // SAFETY: every chunk has four f32s.
        let x = unsafe { vld1q_f32(group.as_ptr()) };
        lows = vminq_f32(lows, x);
        highs = vmaxq_f32(highs, x);
        let bits = vandq_u32(vreinterpretq_u32_f32(x), exponent);
        nonfinite = vorrq_u32(nonfinite, vceqq_u32(bits, exponent));
    }
    let tail = groups.remainder();
    if vmaxvq_u32(nonfinite) != 0 || tail.iter().any(|x| !x.is_finite()) {
        return nonfinite_interleaved_extrema_f32(samples);
    }
    let mut low = vminvq_f32(lows);
    let mut high = vmaxvq_f32(highs);
    for &sample in tail {
        low = low.min(sample);
        high = high.max(sample);
    }
    (quantize_f32(low), quantize_f32(high))
}

// Nonfinite input breaks monotonicity: stereo min/max first ignore a lone
// NaN, then the quantizer maps any remaining NaN or infinity to zero.
#[cold]
fn nonfinite_planar_extrema_f32(left: &[f32], right: &[f32]) -> (i16, i16) {
    let mut low = i16::MAX;
    let mut high = i16::MIN;
    for (&l, &r) in left.iter().zip(right.iter()) {
        low = low.min(quantize_f32(l.min(r)));
        high = high.max(quantize_f32(l.max(r)));
    }
    (low, high)
}

#[cold]
fn nonfinite_interleaved_extrema_f32(samples: &[f32]) -> (i16, i16) {
    let mut low = i16::MAX;
    let mut high = i16::MIN;
    for frame in samples.chunks_exact(CHANNELS) {
        low = low.min(quantize_f32(frame[0].min(frame[1])));
        high = high.max(quantize_f32(frame[0].max(frame[1])));
    }
    (low, high)
}

fn quantize_f32(sample: f32) -> i16 {
    let sample = if sample.is_finite() { sample } else { 0.0 };
    if sample <= -1.0 {
        i16::MIN
    } else if sample >= 1.0 {
        i16::MAX
    } else {
        (f64::from(sample) * f64::from(i16::MAX)).round() as i16
    }
}

fn bin_count(duration_ms: u32) -> usize {
    usize::try_from(u64::from(duration_ms).div_ceil(u64::from(INTERVAL_MS))).unwrap_or(usize::MAX)
}

/// The wire shape for a payload that has already been validated: every caller
/// gets its bytes from [`read_artifact`] or [`write_artifact_atomic`], which
/// reject a wrong length or an inverted peak before returning or storing them.
fn cached_waveform(
    duration_ms: u32,
    payload: &[u8],
    file_id: &str,
) -> Result<CachedWaveform, String> {
    Ok(CachedWaveform {
        duration_ms,
        interval_ms: INTERVAL_MS,
        bin_count: u32::try_from(payload.len() / 4)
            .map_err(|_| "waveform contains too many bins".to_owned())?,
        file_id: Arc::from(file_id),
    })
}

#[cfg(test)]
fn cache_path(directory: &Path, file_id: FileId) -> Result<PathBuf, String> {
    let key = file_id
        .to_base16()
        .map_err(|error| format!("could not encode waveform cache key: {error}"))?;
    Ok(directory.join(format!("{key}.wfm")))
}

fn read_or_invalidate_artifact(
    path: &Path,
    expected_duration_ms: u32,
    disk_cache: Option<&Mutex<DiskCacheIndex>>,
) -> Result<Option<Vec<u8>>, String> {
    match read_artifact(path, expected_duration_ms) {
        Ok(result) => Ok(result),
        Err(error) => {
            if let Err(remove_error) = fs::remove_file(path) {
                if remove_error.kind() != io::ErrorKind::NotFound {
                    return Err(format!(
                        "malformed waveform cache could not be removed ({error}): {remove_error}"
                    ));
                }
            }
            if let Some(index) = disk_cache {
                DiskCacheIndex::remove(index, path);
            }
            eprintln!(
                "regenerating malformed waveform cache {}: {error}",
                path.display()
            );
            Ok(None)
        }
    }
}

fn read_artifact(path: &Path, expected_duration_ms: u32) -> Result<Option<Vec<u8>>, String> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not inspect waveform cache: {error}")),
    };
    if metadata.len() > MAX_ARTIFACT_BYTES || metadata.len() < WAVEFORM_HEADER_LEN as u64 {
        return Err("waveform cache artifact has an invalid size".to_owned());
    }
    let bytes =
        fs::read(path).map_err(|error| format!("could not read waveform cache: {error}"))?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > MAX_ARTIFACT_BYTES)
        || bytes.len() < WAVEFORM_HEADER_LEN
    {
        return Err("waveform cache artifact changed size while being read".to_owned());
    }
    if &bytes[0..4] != b"WFM1" {
        return Err("waveform cache magic is invalid".to_owned());
    }
    if le_u16(&bytes[4..6]) != WAVEFORM_CACHE_VERSION
        || usize::from(le_u16(&bytes[6..8])) != WAVEFORM_HEADER_LEN
    {
        return Err("waveform cache version is unsupported".to_owned());
    }
    let duration_ms = le_u32(&bytes[8..12]);
    let interval_ms = le_u16(&bytes[12..14]);
    let reserved = le_u16(&bytes[14..16]);
    let stored_bins = usize::try_from(le_u32(&bytes[16..20]))
        .map_err(|_| "waveform cache bin count is too large".to_owned())?;
    let payload_len = usize::try_from(le_u32(&bytes[20..24]))
        .map_err(|_| "waveform cache payload length is too large".to_owned())?;
    let checksum = le_u32(&bytes[24..28]);
    if duration_ms != expected_duration_ms || interval_ms != INTERVAL_MS || reserved != 0 {
        return Err("waveform cache metadata does not match the track".to_owned());
    }
    let expected_payload_len = stored_bins
        .checked_mul(4)
        .ok_or_else(|| "waveform cache payload length overflowed".to_owned())?;
    let expected_artifact_len = WAVEFORM_HEADER_LEN
        .checked_add(payload_len)
        .ok_or_else(|| "waveform cache artifact length overflowed".to_owned())?;
    if payload_len != expected_payload_len || expected_artifact_len != bytes.len() {
        return Err("waveform cache length is invalid".to_owned());
    }
    let payload = bytes[WAVEFORM_HEADER_LEN..].to_vec();
    if crc32(&payload) != checksum {
        return Err("waveform cache checksum is invalid".to_owned());
    }
    validate_payload(duration_ms, &payload)?;
    Ok(Some(payload))
}

fn write_artifact_atomic(path: &Path, duration_ms: u32, payload: &[u8]) -> Result<(), String> {
    validate_payload(duration_ms, payload)?;
    let total_len = WAVEFORM_HEADER_LEN
        .checked_add(payload.len())
        .ok_or_else(|| "waveform artifact length overflowed".to_owned())?;
    if u64::try_from(total_len).map_or(true, |length| length > MAX_ARTIFACT_BYTES) {
        return Err("waveform exceeds the 16 MiB artifact limit".to_owned());
    }
    let stored_bins = u32::try_from(payload.len() / 4)
        .map_err(|_| "waveform contains too many bins".to_owned())?;
    let payload_len =
        u32::try_from(payload.len()).map_err(|_| "waveform payload is too large".to_owned())?;
    let parent = path
        .parent()
        .ok_or_else(|| "waveform cache path has no parent".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("could not create waveform cache: {error}"))?;
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(".wfm-{}-{sequence}.tmp", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|error| format!("could not create waveform cache artifact: {error}"))?;
        file.write_all(b"WFM1")
            .and_then(|_| file.write_all(&WAVEFORM_CACHE_VERSION.to_le_bytes()))
            .and_then(|_| file.write_all(&(WAVEFORM_HEADER_LEN as u16).to_le_bytes()))
            .and_then(|_| file.write_all(&duration_ms.to_le_bytes()))
            .and_then(|_| file.write_all(&INTERVAL_MS.to_le_bytes()))
            .and_then(|_| file.write_all(&0u16.to_le_bytes()))
            .and_then(|_| file.write_all(&stored_bins.to_le_bytes()))
            .and_then(|_| file.write_all(&payload_len.to_le_bytes()))
            .and_then(|_| file.write_all(&crc32(payload).to_le_bytes()))
            .and_then(|_| file.write_all(payload))
            .map_err(|error| format!("could not write waveform cache artifact: {error}"))?;
        drop(file);
        replace_file_atomically(&temp, path, false)
            .map_err(|error| format!("could not commit waveform cache artifact: {error}"))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_result
}

fn validate_payload(duration_ms: u32, payload: &[u8]) -> Result<(), String> {
    let expected = bin_count(duration_ms)
        .checked_mul(4)
        .ok_or_else(|| "waveform payload length overflowed".to_owned())?;
    let total_len = WAVEFORM_HEADER_LEN
        .checked_add(payload.len())
        .ok_or_else(|| "waveform artifact length overflowed".to_owned())?;
    if payload.len() != expected
        || u64::try_from(total_len).map_or(true, |length| length > MAX_ARTIFACT_BYTES)
    {
        return Err("waveform payload length does not match its duration".to_owned());
    }
    for pair in payload.chunks_exact(4) {
        if i16::from_le_bytes([pair[0], pair[1]]) > i16::from_le_bytes([pair[2], pair[3]]) {
            return Err("waveform cache contains an inverted peak".to_owned());
        }
    }
    Ok(())
}

#[cfg(test)]
fn prune_cache(directory: &Path, limit: u64) -> Result<(), String> {
    DiskCacheIndex::scan_and_prune(directory, limit).map(|_| ())
}

fn remove_temporary_files(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "tmp") {
            let _ = fs::remove_file(path);
        }
    }
}

fn check_cancelled(cancellation: &AtomicBool) -> Result<(), String> {
    if cancellation.load(Ordering::Acquire) {
        Err("waveform request was cancelled".to_owned())
    } else {
        Ok(())
    }
}

fn le_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// CRC-32 (reflected, polynomial `0xedb88320`), table-driven.
///
/// This runs over the whole payload on every artifact read and every write —
/// 840 KB for a three-and-a-half-minute track, up to 16 MiB at the artifact
/// limit — and the bit-at-a-time loop it replaces burnt a serial dependency
/// chain of eight shifts per byte. The table is that same polynomial evaluated
/// for all 256 byte values, so every payload still checksums to the same u32:
/// artifacts already on disk stay valid and a corrupted one fails exactly as
/// before.
const CRC32_TABLE: [u32; 256] = crc32_table();

const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = (value >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(value & 1));
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc ^ u32::from(*byte)) & 0xff) as usize];
    }
    !crc
}

struct Subfile<T: Read + Seek> {
    stream: T,
    offset: u64,
    length: u64,
}

impl<T: Read + Seek> Subfile<T> {
    fn new(mut stream: T, offset: u64, length: u64) -> io::Result<Self> {
        stream.seek(SeekFrom::Start(offset))?;
        Ok(Self {
            stream,
            offset,
            length: length.saturating_sub(offset),
        })
    }
}

impl<T: Read + Seek> Read for Subfile<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let position = self.stream.stream_position()?.saturating_sub(self.offset);
        let remaining = self.length.saturating_sub(position);
        let allowed = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
        self.stream.read(&mut buffer[..allowed])
    }
}

impl<T: Read + Seek> Seek for Subfile<T> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let absolute = match position {
            SeekFrom::Start(value) => self.offset.saturating_add(value),
            SeekFrom::Current(value) => self.stream.stream_position()?.saturating_add_signed(value),
            SeekFrom::End(value) => self
                .offset
                .saturating_add(self.length)
                .saturating_add_signed(value),
        };
        let clamped = absolute.clamp(self.offset, self.offset.saturating_add(self.length));
        self.stream.seek(SeekFrom::Start(clamped))?;
        Ok(clamped - self.offset)
    }
}

impl<T> MediaSource for Subfile<T>
where
    T: Read + Seek + Send + Sync,
{
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "spotify-waveform-test-{}-{}",
                std::process::id(),
                TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // The original per-frame algorithm, independent of the grouped bin walker.
    fn reference_envelope<'a>(
        duration_ms: u32,
        packets: impl IntoIterator<Item = &'a [f32]>,
    ) -> Vec<u8> {
        let mut peaks = vec![None::<(i16, i16)>; bin_count(duration_ms)];
        let mut remaining = u64::from(duration_ms) * SAMPLE_RATE / 1_000;
        let mut bin = 0;
        let mut phase = 0;
        'packets: for packet in packets {
            for frame in packet.chunks_exact(CHANNELS) {
                if remaining == 0 {
                    break 'packets;
                }
                let low = quantize_f32(frame[0].min(frame[1]));
                let high = quantize_f32(frame[0].max(frame[1]));
                peaks[bin] = Some(match peaks[bin] {
                    Some((old_low, old_high)) => (old_low.min(low), old_high.max(high)),
                    None => (low, high),
                });
                remaining -= 1;
                phase += u64::from(INTERVAL_MS) * 1_000;
                if phase >= SAMPLE_RATE {
                    phase -= SAMPLE_RATE;
                    bin += 1;
                }
            }
        }
        let mut payload = Vec::with_capacity(peaks.len() * 4);
        for peak in peaks {
            let (low, high) = peak.unwrap_or_default();
            payload.extend_from_slice(&low.to_le_bytes());
            payload.extend_from_slice(&high.to_le_bytes());
        }
        payload
    }

    fn packet_envelope<'a>(
        duration_ms: u32,
        packets: impl IntoIterator<Item = &'a [f32]>,
    ) -> Vec<u8> {
        let mut envelope = Envelope::new(duration_ms).unwrap();
        for packet in packets {
            envelope.push_interleaved_stereo_f32(packet).unwrap();
            if envelope.is_full() {
                break;
            }
        }
        envelope.finish()
    }

    fn planar_packet_envelope<'a>(
        duration_ms: u32,
        packets: impl IntoIterator<Item = &'a [f32]>,
    ) -> Vec<u8> {
        let mut envelope = Envelope::new(duration_ms).unwrap();
        let mut left = Vec::new();
        let mut right = Vec::new();
        for packet in packets {
            left.clear();
            right.clear();
            for frame in packet.chunks_exact(CHANNELS) {
                left.push(frame[0]);
                right.push(frame[1]);
            }
            envelope.push_planar_stereo_f32(&left, &right).unwrap();
            if envelope.is_full() {
                break;
            }
        }
        envelope.finish()
    }

    #[test]
    fn envelope_matches_frame_reference_across_packet_splits() {
        let half_lsb = (0.5 / f64::from(i16::MAX)) as f32;
        let pairs = [
            [f32::NAN, 0.375], [-0.375, f32::NAN], [f32::NAN, f32::NAN],
            [0.75, f32::INFINITY], [f32::NEG_INFINITY, -0.75],
            [f32::INFINITY, f32::INFINITY], [f32::NEG_INFINITY, f32::INFINITY],
            [-0.0, 0.0], [-half_lsb, half_lsb], [-0.5, 0.5],
            [-1.0, -1.0], [-1.25, 1.25], [1.0, 1.0],
        ];
        let mut samples = Vec::new();
        for bin in 0..3 * pairs.len() {
            let end = ((bin + 1) * SAMPLE_RATE as usize).div_ceil(1_000);
            let frames = end - samples.len() / CHANNELS;
            for frame in 0..frames {
                // Uniform pathological bins expose even inverted quantized
                // peaks. Also isolate bad values in the SIMD body and tail.
                let use_edge = match bin / pairs.len() {
                    0 => true,
                    1 => frame == bin % frames,
                    _ => frame + 1 == frames,
                };
                let pair = if use_edge {
                    pairs[bin % pairs.len()]
                } else {
                    let x = (bin * 50 + frame) as f32 / 2_000.0;
                    [x, x * 0.7]
                };
                samples.extend_from_slice(&pair);
            }
        }
        samples.truncate(samples.len() - 13 * CHANNELS);
        // Exercise the portable reducers even when packet dispatch selects SIMD.
        for span in samples.chunks(23 * CHANNELS) {
            let expected = peak(&reference_envelope(1, [span]), 0);
            assert_eq!(scalar_interleaved_extrema_f32(span), expected);
            let left: Vec<f32> = span.chunks_exact(2).map(|f| f[0]).collect();
            let right: Vec<f32> = span.chunks_exact(2).map(|f| f[1]).collect();
            assert_eq!(scalar_planar_extrema_f32(&left, &right), expected);
        }
        for schedule in [&[1][..], &[1, 43, 7, 45, 2, 127, 11], &[1_024]] {
            let mut packets = vec![&samples[..0]];
            let mut rest = samples.as_slice();
            for &frames in schedule.iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let (packet, tail) = rest.split_at(rest.len().min(frames * CHANNELS));
                packets.push(packet);
                rest = tail;
            }
            for duration in [0, 1, 10, 37, 43] {
                let expected = reference_envelope(duration, packets.iter().copied());
                let actual_interleaved = packet_envelope(duration, packets.iter().copied());
                let actual_planar = planar_packet_envelope(duration, packets.iter().copied());
                assert_eq!(actual_interleaved, expected, "interleaved duration={duration}, schedule={schedule:?}");
                assert_eq!(actual_planar, expected, "planar duration={duration}, schedule={schedule:?}");
            }
        }
    }

    #[test]
    fn envelope_rejects_partial_frames_even_after_filling() {
        let mut envelope = Envelope::new(1).unwrap();
        assert!(envelope.push_interleaved_stereo_f32(&[0.25]).is_err());
        envelope.push_interleaved_stereo_f32(&[0.5; 88]).unwrap();
        assert!(envelope.is_full());
        assert!(envelope.push_interleaved_stereo_f32(&[0.75]).is_err());
        assert_eq!(peak(&envelope.finish(), 0), (16_384, 16_384));
    }

    #[test]
    #[ignore = "release-mode cold waveform envelope benchmark"]
    fn benchmark_waveform_envelope() {
        use std::{hint::black_box, time::Instant};

        const MS: u32 = 210_000;
        const PACKET_FRAMES: usize = 1_024;
        let frames = (u64::from(MS) * SAMPLE_RATE / 1_000) as usize;
        let packet_count = frames.div_ceil(PACKET_FRAMES);
        // Decoder output is consumed packet-by-packet while hot. Cycle a small
        // PCM working set rather than timing reads of a track-sized cold array.
        let mut seed = 527_946_763_u32;
        let pcm: Vec<f32> = (0..16 * PACKET_FRAMES * CHANNELS)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (0.975 * f64::from(seed as i32) / f64::from(i32::MAX)) as f32
            })
            .collect();
        let run = |optimized| {
            let packets = black_box(pcm.as_slice())
                .chunks_exact(PACKET_FRAMES * CHANNELS)
                .cycle()
                .take(packet_count);
            if optimized {
                packet_envelope(MS, packets)
            } else {
                reference_envelope(MS, packets)
            }
        };
        assert!(run(true) == run(false), "benchmark output differs");
        let mut times = [[Duration::ZERO; 9]; 2];
        for trial in 0..times[0].len() {
            for k in 0..2 {
                let path = (k + trial) % 2;
                let start = Instant::now();
                let payload = black_box(run(path != 0));
                times[path][trial] = start.elapsed();
                drop(payload);
            }
        }
        for series in &mut times {
            series.sort_unstable();
        }
        eprintln!(
            "210 s stereo PCM, envelope only: per-frame {:?}, grouped {:?} (medians)",
            times[0][4], times[1][4]
        );
    }

    fn peak(payload: &[u8], index: usize) -> (i16, i16) {
        let start = index * 4;
        (
            i16::from_le_bytes([payload[start], payload[start + 1]]),
            i16::from_le_bytes([payload[start + 2], payload[start + 3]]),
        )
    }

    #[test]
    fn aggregation_quantization_and_one_millisecond_bins_are_exact() {
        let mut envelope = Envelope::new(3).unwrap();
        let mut first = vec![0.0f32; 45 * 2];
        first[0] = -1.0;
        first[1] = 1.0;
        first[2] = -0.5;
        first[3] = 0.25;
        envelope.push_interleaved_stereo_f32(&first).unwrap();
        envelope
            .push_interleaved_stereo_f32(&vec![0.5; 44 * 2])
            .unwrap();
        let payload = envelope.finish();
        assert_eq!(payload.len(), 12);
        assert_eq!(peak(&payload, 0), (i16::MIN, i16::MAX));
        assert_eq!(peak(&payload, 1), (16_384, 16_384));
        assert_eq!(peak(&payload, 2), (0, 0));
        assert_eq!(quantize_f32(f32::NAN), 0);
        assert_eq!(quantize_f32(-0.5), -16_384);
    }

    #[test]
    fn short_decode_is_zero_filled_without_stretching() {
        let mut envelope = Envelope::new(3).unwrap();
        envelope.push_interleaved_stereo_f32(&[-0.25, 0.25]).unwrap();
        let payload = envelope.finish();
        assert_eq!(payload.len(), 12);
        assert_eq!(peak(&payload, 0), (-8_192, 8_192));
        assert_eq!(peak(&payload, 1), (0, 0));
        assert_eq!(peak(&payload, 2), (0, 0));
    }

    #[test]
    fn selector_prefers_any_cached_supported_file_then_playback_format() {
        let scratch = ScratchDir::new();
        let cache = Cache::new(
            None::<&Path>,
            None::<&Path>,
            Some(scratch.0.as_path()),
            None,
        )
        .unwrap();
        let low = FileId::from_raw(&[1; 20]);
        let high = FileId::from_raw(&[2; 20]);
        let mut files = AudioFiles::default();
        files.insert(AudioFileFormat::OGG_VORBIS_96, low);
        files.insert(AudioFileFormat::OGG_VORBIS_320, high);
        // Any already-cached file is reused without downloading another copy.
        let low_path = cache.file_path(low).unwrap();
        fs::create_dir_all(low_path.parent().unwrap()).unwrap();
        fs::write(&low_path, b"cached").unwrap();
        assert_eq!(select_file(&files, &cache).unwrap().1, low);
        // When nothing is cached, select the playback format (OGG_VORBIS_320)
        // so the cached file matches what playback will open.
        fs::remove_file(low_path).unwrap();
        assert_eq!(select_file(&files, &cache).unwrap().1, high);
    }

    #[test]
    fn cache_round_trip_keying_and_corruption_validation() {
        let scratch = ScratchDir::new();
        let file_id = FileId::from_raw(&[0xab; 20]);
        let path = cache_path(&scratch.0, file_id).unwrap();
        let mut envelope = Envelope::new(20).unwrap();
        envelope.push_interleaved_stereo_f32(&[-1.0, 1.0]).unwrap();
        let payload = envelope.finish();
        write_artifact_atomic(&path, 20, &payload).unwrap();
        assert_eq!(read_artifact(&path, 20).unwrap().unwrap(), payload);
        write_artifact_atomic(&path, 20, &payload)
            .expect("atomic cache writes replace an existing artifact");
        let mut coarse = fs::read(&path).unwrap();
        coarse[4..6].copy_from_slice(&1u16.to_le_bytes());
        coarse[12..14].copy_from_slice(&10u16.to_le_bytes());
        fs::write(&path, coarse).unwrap();
        assert!(read_artifact(&path, 20).is_err());
        assert!(read_or_invalidate_artifact(&path, 20, None).unwrap().is_none());
        assert!(!path.exists(), "coarse cache artifacts are invalidated");
        write_artifact_atomic(&path, 20, &payload).unwrap();
        let mut corrupt = fs::read(&path).unwrap();
        *corrupt.last_mut().unwrap() ^= 1;
        fs::write(&path, corrupt).unwrap();
        assert!(read_artifact(&path, 20).is_err());
        assert!(read_or_invalidate_artifact(&path, 20, None).unwrap().is_none());
        assert!(
            !path.exists(),
            "malformed artifacts are removed for regeneration"
        );
        write_artifact_atomic(&path, 20, &payload).unwrap();
        assert_eq!(read_artifact(&path, 20).unwrap().unwrap(), payload);
        assert!(read_artifact(&path, 21).is_err());
    }

    #[test]
    fn prune_removes_oldest_files_until_bounded() {
        let scratch = ScratchDir::new();
        let first = scratch.0.join("first.wfm");
        let second = scratch.0.join("second.wfm");
        fs::write(&first, vec![0u8; 8]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&second, vec![0u8; 8]).unwrap();
        prune_cache(&scratch.0, 8).unwrap();
        assert!(!first.exists());
        assert!(second.exists());
    }

    #[test]
    fn same_track_deduplicates_and_late_cancelled_outcomes_are_generation_safe() {
        let mut jobs = JobBook::default();
        let (first_generation, first_cancel) = jobs
            .join_or_insert("track", "request-1".to_owned())
            .unwrap();
        assert!(
            jobs.join_or_insert("track", "request-2".to_owned())
                .is_none()
        );
        assert_eq!(jobs.cancel("track"), ["request-1", "request-2"]);
        assert!(first_cancel.load(Ordering::Acquire));
        let (second_generation, _) = jobs
            .join_or_insert("track", "request-3".to_owned())
            .unwrap();
        assert_ne!(first_generation, second_generation);
        assert!(jobs.finish("track", first_generation).is_empty());
        assert_eq!(jobs.finish("track", second_generation), ["request-3"]);
    }


    #[tokio::test]
    async fn a_panicked_worker_still_answers_every_queued_request() {
        // The regression: a worker panic used to drop the only outcome sender,
        // so the job book entry leaked and every queued request id hung
        // forever. drive_job must turn the JoinError into a failed outcome.
        // The deliberate panic below unwinds through the process-global
        // std::panic hook, which tests elsewhere in this binary install and
        // restore around their own windows; take the shared crate test lock so
        // this report never fires while another hook is half-installed.
        let _guard = crate::tests::TEST_PANIC_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (outcomes, mut receiver) = mpsc::unbounded_channel();
        drive_job(outcomes, "panicking-track".to_owned(), 3, async {
            panic!("the decoder task exploded");
        })
        .await;
        let outcome = receiver
            .recv()
            .await
            .expect("a panic must still produce an outcome");
        assert_eq!(outcome.track_id, "panicking-track");
        assert_eq!(outcome.generation, 3);
        let error = outcome
            .result
            .expect_err("a panic must surface as a failed waveform response");
        assert!(error.contains("panicked"), "unexpected error: {error}");
    }

    #[test]
    fn subfile_reads_and_seeks_only_inside_its_window() {
        let cursor = std::io::Cursor::new((0u8..100).collect::<Vec<_>>());
        let mut subfile = Subfile::new(cursor, 10, 90).unwrap();
        let mut contents = Vec::new();
        subfile.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, (10u8..90).collect::<Vec<_>>());
        assert_eq!(subfile.seek(SeekFrom::End(50)).unwrap(), 80);
        assert_eq!(subfile.seek(SeekFrom::Current(-200)).unwrap(), 0);
    }

    /// The table must answer exactly what the bit-at-a-time loop answered:
    /// every artifact already on disk carries a checksum it computed, so a
    /// difference here would both invalidate the whole cache and let a
    /// corrupted payload pass.
    #[test]
    fn the_checksum_agrees_with_the_bit_at_a_time_reference() {
        let reference = |bytes: &[u8]| -> u32 {
            let mut crc = !0u32;
            for byte in bytes {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
                }
            }
            !crc
        };
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926, "the standard check value");
        for length in [0usize, 1, 27, 28, 255, 256, 4096, 840 * 1024] {
            let bytes: Vec<u8> = (0..length).map(|index| (index % 251) as u8).collect();
            assert_eq!(crc32(&bytes), reference(&bytes), "at length {length}");
        }
    }

    /// The finished-response cache remains bounded without losing a newly
    /// completed response. File and duration both participate in its identity.
    #[test]
    fn finished_responses_are_bounded_without_losing_the_new_response() {
        let mut cache = ResponseCache::default();
        let waveform = || CachedWaveform {
            duration_ms: 1000,
            interval_ms: INTERVAL_MS,
            bin_count: 1,
            file_id: Arc::from("0000000000000000000000000000000000000000"),
        };
        // Nothing here is looked up against a file, so this is the shape of an
        // identity rather than one taken from an artifact.
        let identity = ArtifactIdentity {
            len: 1,
            modified: None,
        };
        for index in 0..RESPONSE_CACHE_CAPACITY {
            let file_id = FileId::from_raw(&[index as u8; 20]);
            cache.insert(file_id, 1000, identity, waveform());
        }
        let oldest = FileId::from_raw(&[0u8; 20]);
        assert_eq!(cache.responses.len(), RESPONSE_CACHE_CAPACITY);
        assert!(cache.get(oldest, 1000).is_some());

        let newcomer = FileId::from_raw(&[0xff; 20]);
        cache.insert(newcomer, 1000, identity, waveform());
        assert_eq!(cache.responses.len(), RESPONSE_CACHE_CAPACITY);
        let survivors = (0..RESPONSE_CACHE_CAPACITY)
            .filter(|index| cache.get(FileId::from_raw(&[*index as u8; 20]), 1000).is_some())
            .count();
        assert_eq!(survivors, RESPONSE_CACHE_CAPACITY - 1,
            "one old response makes room without discarding the rest");
        assert!(cache.get(newcomer, 1000).is_some());
        assert!(
            cache.get(newcomer, 1001).is_none(),
            "the duration is part of the identity"
        );
    }

    /// A hit skips the artifact read, the checksum, the bin walk and the
    /// encode, so it may only answer for the artifact it was built from: a
    /// `.wfm` replaced or corrupted after the entry was filed has to be a miss,
    /// or the panel renders a file that is no longer on disk until the entry
    /// happens to be evicted.
    #[test]
    fn a_response_is_not_served_once_its_artifact_changes_on_disk() {
        let scratch = ScratchDir::new();
        let file_id = FileId::from_raw(&[0x91; 20]);
        let path = cache_path(&scratch.0, file_id).unwrap();
        let mut envelope = Envelope::new(20).unwrap();
        envelope.push_interleaved_stereo_f32(&[-1.0, 1.0]).unwrap();
        let payload = envelope.finish();
        write_artifact_atomic(&path, 20, &payload).unwrap();

        let responses = Mutex::new(ResponseCache::default());
        let identity = ArtifactIdentity::of(&path).unwrap();
        store_cached_entry(
            &responses,
            file_id,
            20,
            identity,
            cached_waveform(20, &payload, &file_id.to_base16().unwrap()).unwrap(),
        );
        let check_cached = || {
            lookup_cached_entry(&responses, file_id, 20)
                .and_then(|(id, wf)| id.matches(&path).then(|| wf.to_track_waveform("track-a".to_owned())))
        };
        assert!(
            check_cached().is_some(),
            "a warm entry answers while its artifact is untouched"
        );

        // Replaced by something of another size. The read path would reject
        // this too; the point is that the cache never gets to answer before it.
        fs::write(&path, b"WFM1").unwrap();
        assert!(
            check_cached().is_none(),
            "a replaced artifact is not the artifact the response was read from"
        );
        assert!(read_or_invalidate_artifact(&path, 20, None).unwrap().is_none());

        // The timestamp half of the identity on its own, asserted against a
        // synthetic stamp so this does not rest on filesystem resolution.
        write_artifact_atomic(&path, 20, &payload).unwrap();
        let identity = ArtifactIdentity::of(&path).unwrap();
        assert!(identity.matches(&path), "the artifact as it stands matches");
        if let Some(modified) = identity.modified {
            let shifted = ArtifactIdentity {
                modified: Some(modified + Duration::from_secs(60)),
                ..identity
            };
            assert!(
                !shifted.matches(&path),
                "the artifact's timestamp is part of its identity"
            );
        }

        // And an artifact that is gone: the entry outlives the file only if
        // nothing looks.
        fs::remove_file(&path).unwrap();
        assert!(check_cached().is_none());
    }
}
