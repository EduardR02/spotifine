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
use crate::atomic::replace_file_atomically;
use crate::types::TrackWaveform;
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

/// Size and mtime snapshot of a `.wfm` artifact used to detect on-disk changes.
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

    fn matches(&self, path: &Path) -> bool {
        Self::of(path).is_some_and(|current| current == *self)
    }
}

/// Bounded in-memory index of recently verified `.wfm` artifact identities so
/// warm lookups avoid re-reading and re-validating ~840 KB off disk.
#[derive(Default)]
struct ResponseCache(VecDeque<((FileId, u32), ArtifactIdentity)>);

const RESPONSE_CACHE_CAPACITY: usize = 8;

impl ResponseCache {
    fn get(&self, file_id: FileId, duration_ms: u32) -> Option<ArtifactIdentity> {
        self.0
            .iter()
            .find(|(key, _)| *key == (file_id, duration_ms))
            .map(|(_, identity)| *identity)
    }

    fn insert(&mut self, file_id: FileId, duration_ms: u32, identity: ArtifactIdentity) {
        let key = (file_id, duration_ms);
        if let Some((_, existing)) = self.0.iter_mut().find(|(k, _)| *k == key) {
            *existing = identity;
            return;
        }
        if self.0.len() >= RESPONSE_CACHE_CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back((key, identity));
    }
}

fn track_waveform(
    track_id: String,
    duration_ms: u32,
    file_key: String,
) -> Result<TrackWaveform, String> {
    Ok(TrackWaveform {
        track_id,
        duration_ms,
        interval_ms: INTERVAL_MS,
        bin_count: u32::try_from(bin_count(duration_ms))
            .map_err(|_| "waveform contains too many bins".to_owned())?,
        file_id: Some(file_key),
    })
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

    // Extract any cached identity under the mutex without FS I/O, then verify
    // or read/validate from disk on a blocking thread.
    let file_key = file_id
        .to_base16()
        .map_err(|error| format!("could not encode waveform cache key: {error}"))?;
    let path = cache_directory.join(format!("{file_key}.wfm"));
    let cached_identity = responses.lock().ok().and_then(|c| c.get(file_id, duration_ms));
    let cached_path = path.clone();
    let lookup_disk_cache = disk_cache.clone();
    let hit = tokio::task::spawn_blocking(move || -> Result<Option<Option<ArtifactIdentity>>, String> {
        if cached_identity.is_some_and(|id| id.matches(&cached_path)) {
            DiskCacheIndex::touch(&lookup_disk_cache, &cached_path);
            return Ok(Some(None));
        }
        if read_or_invalidate_artifact(&cached_path, duration_ms, Some(&lookup_disk_cache))?.is_none() {
            return Ok(None);
        }
        let identity = ArtifactIdentity::of(&cached_path);
        DiskCacheIndex::touch(&lookup_disk_cache, &cached_path);
        Ok(Some(identity))
    })
    .await
    .map_err(|error| format!("waveform cache reader failed: {error}"))??;
    check_cancelled(&cancellation)?;
    if let Some(new_identity) = hit {
        if let Some(identity) = new_identity {
            if let Ok(mut cache) = responses.lock() {
                cache.insert(file_id, duration_ms, identity);
            }
        }
        return track_waveform(requested_track_id, duration_ms, file_key);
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
    let identity = tokio::task::spawn_blocking(move || {
        write_artifact_atomic(&write_path, duration_ms, &decoded)?;
        let identity = ArtifactIdentity::of(&write_path);
        let written_size = identity
            .map(|id| id.len)
            .unwrap_or((WAVEFORM_HEADER_LEN + decoded.len()) as u64);
        DiskCacheIndex::record_write(&disk_cache, write_path, written_size, MAX_CACHE_BYTES)?;
        Ok::<_, String>(identity)
    })
    .await
    .map_err(|error| format!("waveform cache writer failed: {error}"))??;
    check_cancelled(&cancellation)?;
    if let Some(identity) = identity {
        if let Ok(mut cache) = responses.lock() {
            cache.insert(file_id, duration_ms, identity);
        }
    }
    track_waveform(requested_track_id, duration_ms, file_key)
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
                let frames = other.frames();
                if frames == 0 {
                    continue;
                }
                if other.spec().channels.count() != CHANNELS {
                    return Err(format!(
                        "could not decode track audio: unsupported channel count {}",
                        other.spec().channels.count()
                    ));
                }
                let needed = frames * CHANNELS;
                let buf = match sample_buffer.as_mut() {
                    Some(buf) if buf.capacity() >= needed => buf,
                    _ => {
                        let spec = *other.spec();
                        let duration = other.capacity().max(frames) as u64;
                        sample_buffer.insert(SampleBuffer::new(duration, spec))
                    }
                };
                buf.copy_planar_ref(other);
                let (left, right) = buf.samples().split_at(frames);
                envelope.push_planar_stereo_f32(left, right)?;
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
        #[cfg(target_arch = "x86_64")]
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

    #[cfg(target_arch = "x86_64")]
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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_reduce_f32(
    lows: std::arch::x86_64::__m256,
    highs: std::arch::x86_64::__m256,
) -> (f32, f32) {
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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_planar_extrema_f32(left: &[f32], right: &[f32]) -> (i16, i16) {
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

pub(crate) fn read_artifact(path: &Path, expected_duration_ms: u32) -> Result<Option<Vec<u8>>, String> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not inspect waveform cache: {error}")),
    };
    if metadata.len() > MAX_ARTIFACT_BYTES || metadata.len() < WAVEFORM_HEADER_LEN as u64 {
        return Err("waveform cache artifact has an invalid size".to_owned());
    }
    let mut bytes =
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
    let payload = &bytes[WAVEFORM_HEADER_LEN..];
    if crc32(payload) != checksum {
        return Err("waveform cache checksum is invalid".to_owned());
    }
    validate_payload(duration_ms, payload)?;
    bytes.drain(..WAVEFORM_HEADER_LEN);
    Ok(Some(bytes))
}

fn write_artifact_atomic(path: &Path, duration_ms: u32, payload: &[u8]) -> Result<(), String> {
    validate_payload(duration_ms, payload)?;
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

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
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
        for span in samples.chunks(23 * CHANNELS) {
            let expected = peak(&reference_envelope(1, [span]), 0);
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
                let actual = packet_envelope(duration, packets.iter().copied());
                assert_eq!(actual, expected, "planar duration={duration}, schedule={schedule:?}");
            }
        }
    }

    #[test]
    fn envelope_rejects_mismatched_channels_even_after_filling() {
        let mut envelope = Envelope::new(1).unwrap();
        assert!(envelope.push_planar_stereo_f32(&[0.25], &[]).is_err());
        envelope.push_planar_stereo_f32(&[0.5; 44], &[0.5; 44]).unwrap();
        assert!(envelope.is_full());
        assert!(envelope.push_planar_stereo_f32(&[0.75], &[]).is_err());
        assert_eq!(peak(&envelope.finish(), 0), (16_384, 16_384));
    }

    fn peak(payload: &[u8], index: usize) -> (i16, i16) {
        let start = index * 4;
        (
            i16::from_le_bytes([payload[start], payload[start + 1]]),
            i16::from_le_bytes([payload[start + 2], payload[start + 3]]),
        )
    }

    #[test]
    fn aggregation_quantization_and_short_decode_zero_fill() {
        let mut envelope = Envelope::new(3).unwrap();
        let mut left = vec![0.0f32; 45];
        let mut right = vec![0.0f32; 45];
        left[0] = -1.0;
        right[0] = 1.0;
        left[1] = -0.5;
        right[1] = 0.25;
        envelope.push_planar_stereo_f32(&left, &right).unwrap();
        envelope.push_planar_stereo_f32(&[0.5; 44], &[0.5; 44]).unwrap();
        let payload = envelope.finish();
        assert_eq!(payload.len(), 12);
        assert_eq!(peak(&payload, 0), (i16::MIN, i16::MAX));
        assert_eq!(peak(&payload, 1), (16_384, 16_384));
        assert_eq!(peak(&payload, 2), (0, 0));
        assert_eq!(quantize_f32(f32::NAN), 0);
        assert_eq!(quantize_f32(-0.5), -16_384);

        let mut short = Envelope::new(3).unwrap();
        short.push_planar_stereo_f32(&[-0.25], &[0.25]).unwrap();
        let short_payload = short.finish();
        assert_eq!(short_payload.len(), 12);
        assert_eq!(peak(&short_payload, 0), (-8_192, 8_192));
        assert_eq!(peak(&short_payload, 1), (0, 0));
        assert_eq!(peak(&short_payload, 2), (0, 0));

        // Verify SampleBuffer::copy_planar_ref layout for non-F32 fallback path.
        use symphonia::core::audio::{AudioBuffer, Channels, SignalSpec};
        let spec = SignalSpec::new(SAMPLE_RATE as u32, Channels::FRONT_LEFT | Channels::FRONT_RIGHT);
        let mut raw = AudioBuffer::<i16>::new(16, spec);
        raw.render_reserved(Some(3));
        raw.chan_mut(0).copy_from_slice(&[i16::MIN, 0, i16::MAX]);
        raw.chan_mut(1).copy_from_slice(&[0, 16_384, -16_384]);
        let mut sb = SampleBuffer::<f32>::new(16, spec);
        sb.copy_planar_ref(AudioBufferRef::S16(std::borrow::Cow::Owned(raw)));
        let (l, r) = sb.samples().split_at(3);
        assert_eq!(l.len(), 3);
        assert_eq!(r.len(), 3);
        assert!(l[0] <= -0.99 && l[2] >= 0.99 && r[1] > 0.49 && r[2] < -0.49);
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
        let low_path = cache.file_path(low).unwrap();
        fs::create_dir_all(low_path.parent().unwrap()).unwrap();
        fs::write(&low_path, b"cached").unwrap();
        assert_eq!(select_file(&files, &cache).unwrap().1, low);
        fs::remove_file(low_path).unwrap();
        assert_eq!(select_file(&files, &cache).unwrap().1, high);
    }

    #[test]
    fn cache_round_trip_keying_and_corruption_validation() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        let scratch = ScratchDir::new();
        let file_id = FileId::from_raw(&[0xab; 20]);
        let path = scratch.0.join(format!("{}.wfm", file_id.to_base16().unwrap()));
        let mut envelope = Envelope::new(20).unwrap();
        envelope.push_planar_stereo_f32(&[-1.0], &[1.0]).unwrap();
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
        assert!(!path.exists(), "malformed artifacts are removed for regeneration");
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
        DiskCacheIndex::scan_and_prune(&scratch.0, 8).unwrap();
        assert!(!first.exists());
        assert!(second.exists());
    }

    #[test]
    fn same_track_deduplicates_and_late_cancelled_outcomes_are_generation_safe() {
        let mut jobs = JobBook::default();
        let (first_generation, first_cancel) = jobs
            .join_or_insert("track", "request-1".to_owned())
            .unwrap();
        assert!(jobs.join_or_insert("track", "request-2".to_owned()).is_none());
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

    #[test]
    fn response_cache_bounds_entries_and_invalidates_changed_artifacts() {
        let mut cache = ResponseCache::default();
        let stub = ArtifactIdentity { len: 1, modified: None };
        for index in 0..RESPONSE_CACHE_CAPACITY {
            cache.insert(FileId::from_raw(&[index as u8; 20]), 1000, stub);
        }
        assert_eq!(cache.0.len(), RESPONSE_CACHE_CAPACITY);
        assert!(cache.get(FileId::from_raw(&[0u8; 20]), 1000).is_some());

        let newcomer = FileId::from_raw(&[0xff; 20]);
        cache.insert(newcomer, 1000, stub);
        assert_eq!(cache.0.len(), RESPONSE_CACHE_CAPACITY);
        let survivors = (0..RESPONSE_CACHE_CAPACITY)
            .filter(|i| cache.get(FileId::from_raw(&[*i as u8; 20]), 1000).is_some())
            .count();
        assert_eq!(survivors, RESPONSE_CACHE_CAPACITY - 1);
        assert!(cache.get(newcomer, 1000).is_some());
        assert!(cache.get(newcomer, 1001).is_none());

        let scratch = ScratchDir::new();
        let file_id = FileId::from_raw(&[0x91; 20]);
        let path = scratch.0.join(format!("{}.wfm", file_id.to_base16().unwrap()));
        let mut envelope = Envelope::new(20).unwrap();
        envelope.push_planar_stereo_f32(&[-1.0], &[1.0]).unwrap();
        let payload = envelope.finish();
        write_artifact_atomic(&path, 20, &payload).unwrap();

        let mut cache = ResponseCache::default();
        cache.insert(file_id, 20, ArtifactIdentity::of(&path).unwrap());
        let matches_disk = |c: &ResponseCache| c.get(file_id, 20).is_some_and(|id| id.matches(&path));
        assert!(matches_disk(&cache));

        fs::write(&path, b"WFM1").unwrap();
        assert!(!matches_disk(&cache));
        assert!(read_or_invalidate_artifact(&path, 20, None).unwrap().is_none());

        write_artifact_atomic(&path, 20, &payload).unwrap();
        let identity = ArtifactIdentity::of(&path).unwrap();
        assert!(identity.matches(&path));
        if let Some(modified) = identity.modified {
            let shifted = ArtifactIdentity {
                modified: Some(modified + Duration::from_secs(60)),
                ..identity
            };
            assert!(!shifted.matches(&path));
        }

        fs::remove_file(&path).unwrap();
        assert!(!matches_disk(&cache));
    }
}
