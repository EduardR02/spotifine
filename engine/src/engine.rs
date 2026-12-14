use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use librespot_audio::AudioKeyFailure;
use librespot_core::SpotifyUri;
use librespot_core::cache::Cache;
use librespot_metadata::Metadata;
use librespot_playback::mixer::{Mixer, softmixer::SoftMixer};
use librespot_playback::player::{Player, PlayerEvent};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::time::Instant as TokioInstant;

use crate::audio::{self, AudioSignal};
use crate::auth::{
    AUDIO_START_TIMEOUT, AuthFailure, ConnectedSession, OauthListener, PREMIUM_REQUIRED_MESSAGE,
    PendingAuth, PlaybackError, PlaybackHandles, bind_oauth_listener, complete_oauth,
    connect_cached, create_playback, percent_to_volume, prepare_oauth, session_is_premium,
    stored_volume_percent,
};
use crate::browse::FILE_IDS_CAPACITY;
use crate::customization::{EditTimeline, TrackEditStore, validate_definition};
use crate::history::{ExternalHistoryEvent, ListeningHistory};
use crate::playlist_queue::{PlaylistCheckpoints, PlaylistOrigins, PlaylistRun, ResolvedRun};
use crate::spotify_listening::LoadId;
use crate::types::{
    AuthState, LoopRange, PlaybackState as PublishedPlaybackState, PositionHeartbeat,
    QueueMetadata, RepeatMode, TimeRange, Track as TrackRef, TrackEdit, TrackEditDefinition,
    TrackEditStatus,
};

/// Events pushed by the in-process engine to the shell host.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    State {
        state: PublishedPlaybackState,
        cached_ids: Vec<String>,
        uncached_ids: Vec<String>,
    },
    Position(PositionHeartbeat),
    Volume(u8),
    /// Emitted when an OS audio output change resolves to a new active local endpoint.
    AudioOutputChanged(Option<String>),
}

/// Typed playback/session commands handled directly by [`Engine`].
#[derive(Debug, Clone)]
pub enum EngineCommand {
    Status,
    Login,
    Logout,
    SetNormalisation { enabled: bool },
    SetSpotifyListeningEnabled { enabled: bool },
    SetFreshnessShuffle { enabled: bool },
    SetOutputDevice { device: Option<String> },
    ClearAudioCache,
    PlayQueue {
        queue: Vec<TrackRef>,
        index: usize,
        position_ms: u32,
        context: String,
        automatic_start: bool,
        start_paused: bool,
    },
    PlayPlaylistQueue {
        queue: Vec<TrackRef>,
        index: usize,
        context: String,
        automatic_start: bool,
        force_shuffle: bool,
        occurrences: Option<Vec<usize>>,
        start_playing: bool,
    },
    /// `occurrence` is the zero-based rank of this (URI, added-at) pair.
    JumpPlaylistRow { context: String, track: TrackRef, occurrence: usize, start_playing: bool },
    PlayOnlyTrack { track: TrackRef, context: String, start_playing: bool },
    /// Membership is supplied only when the caller has the complete playlist.
    ResumePlaylistQueue { playlist_id: String, members: Option<Vec<(String, Option<i64>)>>, start_playing: bool },
    PlayExistingQueueRow {
        expected_revision: u64,
        index: usize,
        local: bool,
        start_playing: bool,
        automatic_start: bool,
    },
    RestoreQueue {
        queue: Vec<TrackRef>,
        index: usize,
        position_ms: u32,
        context: String,
        preview_lease_id: u64,
        only_if_preview: bool,
        resume_playing: bool,
        automatic_start: bool,
    },
    RestorePlayback {
        queue: Vec<TrackRef>,
        index: usize,
        position_ms: u32,
        navigation: Option<Arc<QueueNavigation>>,
    },
    SelectPausedQueueRow { index: usize },
    PreviewTrackEdit {
        track: TrackRef,
        cuts: Vec<TimeRange>,
        loop_range: Option<LoopRange>,
        position_ms: u32,
        preview_lease_id: u64,
    },
    PlayQueueIndex { index: usize },
    SetQueueCursor { index: usize, position_ms: u32, preserve_playlist: bool },
    Play,
    Pause,
    Next,
    Previous,
    Seek { position_ms: u32 },
    SetVolume { percent: u8 },
    SetShuffle { enabled: bool },
    SetRepeat { mode: RepeatMode },
    SetPlaybackSpeed { speed: f32 },
    SetPlaybackSpeeds { track_speed: f32, episode_speed: f32 },
    AddQueue { track: TrackRef, context: String },
    AddQueueBatch { tracks: Vec<TrackRef>, context: String, background: bool },
    PlayNext { track: TrackRef, context: String },
    PlayNextBatch { tracks: Vec<TrackRef>, context: String },
    RemoveQueue { index: usize },
    RemoveQueueBatch { indices: Vec<usize> },
    MoveQueue { from: usize, to: usize },
    MoveUpcoming { from: usize, to: usize, target_priority: Option<bool> },
    ClearUpcoming { priority_only: bool },
}

pub struct CacheSignal {
    id: String,
    generation: u64,
    lease: Arc<Mutex<bool>>,
}

fn remove_leased_cache_files(cache: &Cache, files: &[librespot_core::FileId], lease: &Mutex<bool>) {
    let active = lease.lock();
    if !*active { return; }
    for file_id in files {
        // Go through librespot-audio so the cache size bound stays accurate.
        if let Err(error) = librespot_audio::remove_audio_file(cache, *file_id) {
            if cache.file_path(*file_id).is_some_and(|path| std::fs::exists(path).unwrap_or(false)) {
                eprintln!("could not evict cached audio file {file_id}: {error}");
            }
        }
    }
}

/// Restart threshold for Previous; mirrors the UI's optimistic restart window.
const PREVIOUS_RESTART_THRESHOLD_MS: u32 = 3_000;
/// Minimum spacing between command-driven decoder loads so rapid clicks don't burst audio-key requests.
const TRACK_CHANGE_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// Burst window for recent load starts; clustered failures preserve cached audio files.
const TRACK_CHANGE_BURST_WINDOW: Duration = Duration::from_secs(2);
const TRACK_CHANGE_BURST_MINIMUM: usize = 2;
/// Window for consecutive current-track load failures (must outlast CDN/decoder failure timeouts).
const UNAVAILABLE_BURST_WINDOW: Duration = Duration::from_secs(30);
/// Consecutive failures within [`UNAVAILABLE_BURST_WINDOW`] before stopping instead of skipping.
const UNAVAILABLE_STOP_LIMIT: usize = 3;
/// Single retry delay for a non-key load failure to distinguish transient hiccups from dead rows.
const LOAD_RETRY_BACKOFF: Duration = Duration::from_secs(3);
/// Backoff ladder for audio-key refusals/timeouts; retries the held row without skipping the queue.
const KEY_RETRY_LADDER: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(30),
];
/// Maximum audio-key retries (~4 min total) before holding the row paused.
const KEY_RETRY_LIMIT: usize = 10;
/// Maximum Previous-navigation entries retained per queue.
const MAX_NAV_HISTORY: usize = 1_000;
/// Account-level message when Spotify refuses legacy audio keys before the session ever decodes audio.
const LEGACY_AUDIO_KEY_REFUSED_MESSAGE: &str = "Spotify isn't issuing legacy playback keys to this account. Spotify restricts these keys for accounts that haven't played on a legacy Connect/librespot device in the last year. Switch Playback engine to Spotify Soloist in Settings to play with Spotify's official engine.";

/// Cached per-queue automatic-playback eligibility for `upcoming_indices()`.
struct EligibilityCache {
    rows_revision: u64,
    preview_mode: bool,
    queue_len: usize,
    eligible: Vec<bool>,
}

fn drop_n(mut count: usize) -> impl FnMut() -> bool {
    move || {
        if count > 0 {
            count -= 1;
            false
        } else {
            true
        }
    }
}

fn bound_cache_set(set: &mut HashSet<String>, incoming: &str) {
    if set.len() >= FILE_IDS_CAPACITY && !set.contains(incoming) {
        let mut keep = drop_n(FILE_IDS_CAPACITY / 8);
        set.retain(|_| keep());
    }
}

fn trim_cache_set(set: &mut HashSet<String>) {
    if set.len() > FILE_IDS_CAPACITY {
        let mut keep = drop_n(set.len() - FILE_IDS_CAPACITY + FILE_IDS_CAPACITY / 8);
        set.retain(|_| keep());
    }
}

fn bound_cache_map<V>(map: &mut HashMap<String, V>, incoming: &str) {
    if map.len() >= FILE_IDS_CAPACITY && !map.contains_key(incoming) {
        let mut keep = drop_n(FILE_IDS_CAPACITY / 8);
        map.retain(|_, _| keep());
    }
}

/// Last audio-key failure held across retries until this row produces audio or is replaced.
#[derive(Clone, Copy)]
struct KeyHold {
    failure: AudioKeyFailure,
    exhausted: bool,
}

impl KeyHold {
    fn message(self, playing: bool) -> &'static str {
        use AudioKeyFailure::{Refused, Unanswered};
        match (self.failure, self.exhausted, playing) {
            (Refused, true, _) => "Spotify refused this track's audio key. Retries stopped. Try this track in the Spotify app.",
            (Unanswered, true, _) => "No reply to the audio key request. Retries stopped. Check your connection.",
            (Refused, false, true) => "Spotify refused this track's audio key. Retrying.",
            (Unanswered, false, true) => "No reply to the audio key request. Retrying.",
            (Refused, false, false) => "Spotify refused this track's audio key. Press Play to retry.",
            (Unanswered, false, false) => "No reply to the audio key request. Press Play to retry.",
        }
    }
}

/// Max unplayed remainder for `EndOfTrack` to count as genuine (separates real EOF from mid-stream decoder collapse).
const ABNORMAL_END_REMAINDER_MS: u32 = 5_000;
/// Remaining compiled track time before arming gapless preload (avoids wasting key requests during skipping).
const PRELOAD_WATERMARK_MS: u32 = 30_000;
/// Reconnect backoff bounds after silent session invalidation.
const RECONNECT_BACKOFF_MIN: Duration = Duration::from_secs(2);
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Device probe backoff bounds after a failed output open (no device waits on OS notifications instead).
const AUDIO_PROBE_BACKOFF_MIN: Duration = Duration::from_secs(2);
const AUDIO_PROBE_BACKOFF_MAX: Duration = Duration::from_secs(10);
/// Longest probe backoff after a hung driver open ([`PlayerFailure::Blocked`]).
const AUDIO_BLOCKED_PROBE_BACKOFF_MAX: Duration = Duration::from_secs(300);
/// Extra slack after reported output tail before stopping the player at natural queue EOF.
const OUTPUT_DRAIN_MARGIN: Duration = Duration::from_millis(500);
/// Quiet period after volume changes before persisting to the librespot cache.
const VOLUME_PERSIST_QUIET: Duration = Duration::from_secs(1);

const FRESHNESS_CANDIDATES: usize = 24;
const FRESHNESS_PREFIX_MAX: usize = 48;
const FRESHNESS_HALF_LIFE_HOURS: f64 = 36.0;
const FRESHNESS_POS_DECAY: f64 = 0.90;
const FRESHNESS_ARTIST_CLUMP_PENALTY: f64 = 0.12;
const FRESHNESS_TIE_EPS: f64 = 1e-12;

/// Tracks which local playback backend owns the active play in [`ListeningHistory`]
/// so paused engine cursor syncs from Soloist never clobber Soloist's own play,
/// and late Built-in stop signals never clobber an active Soloist play.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryOwner {
    None,
    Builtin,
    External,
}

fn primary_artist(track: &TrackRef) -> Option<&str> {
    if !track.artist_id.is_empty() {
        return Some(track.artist_id.as_str());
    }
    if let Some(id) = track.artist_ids.first().filter(|id| !id.is_empty()) {
        return Some(id.as_str());
    }
    track
        .artist_names
        .first()
        .filter(|name| !name.is_empty())
        .map(String::as_str)
}

pub struct Engine {
    events: mpsc::UnboundedSender<EngineEvent>,
    cache: Cache,
    temporary_directory: std::path::PathBuf,
    /// App-owned `credentials.json` removed by `logout` (librespot's `Cache` has no removal API).
    credentials_file: std::path::PathBuf,
    track_edits: TrackEditStore,
    state: PlaybackState,
    queue_kind: QueueKind,
    preview_queue: Option<PreviewQueue>,
    playlist_checkpoints: PlaylistCheckpoints,
    /// Monotonic generation of queue rows; bumped on install, append, remove, move.
    rows_revision: u64,
    /// Shared queue slice reused across unchanged emissions for O(1) handoff.
    cached_queue_arc: Option<Arc<[TrackRef]>>,
    /// Monotonic generation of play order derived from rows (cursor, shuffle, repeat).
    order_revision: u64,
    /// Shared upcoming-indices slice and priority prefix count reused across unchanged order revisions.
    cached_upcoming_arc: Option<(u64, Arc<[usize]>, usize)>,
    cached_queue_navigation: Option<Arc<QueueNavigation>>,
    /// Queue track ids newly discovered in the audio cache since the last emitted state.
    cached_marks: Vec<String>,
    uncached_marks: Vec<String>,
    invalidated_cache_ids: HashSet<String>,
    positive_cache_ids: HashSet<String>,
    selected_cache_files: HashMap<String, librespot_core::FileId>,
    cache_evictions: HashMap<String, Arc<Mutex<bool>>>,
    cache_sender: Option<mpsc::UnboundedSender<CacheSignal>>,
    loaded_track_id: Option<String>,
    /// Deadline to stop the player after natural queue EOF finishes draining.
    drain_stop_at: Option<Instant>,
    player: Option<Arc<Player>>,
    mixer: Option<Arc<SoftMixer>>,
    session: Option<librespot_core::Session>,
    /// Generation with a device probe in flight so deadlines never spawn overlapping probes.
    audio_probe_generation: Option<u64>,
    play_request_id: Option<u64>,
    /// Current load failed; next Play/Seek must issue a fresh load rather than resuming a dead loader.
    loading_failed: bool,
    /// Queue/playhead is installed without a live librespot load; consumed by the next Play.
    current_needs_load: bool,
    /// Draft editor preview: never writes listening history or applies playlist exclusions.
    preview_mode: bool,
    /// Presentation run: disables history/edit/volume persistence and Spotify listening reports.
    presentation: bool,
    preview_lease_id: u64,
    position_anchor: Option<(u32, Instant)>,
    audible_speed: Option<f32>,
    audio_start_position_ms: u32,
    last_track_change: Option<TokioInstant>,
    /// Only decoder dispatch waits. The current row, playhead and play intent are already authoritative.
    pending_load_at: Option<TokioInstant>,
    recent_track_changes: VecDeque<Instant>,
    recent_unavailable: VecDeque<Instant>,
    /// Set on the first decoded audio packet ([`AudioSignal::Output`]); separates real playback from silent loads.
    current_load_produced_audio: bool,
    retry_current_at: Option<Instant>,
    failure_retried: bool,
    key_retries: usize,
    key_hold: Option<KeyHold>,
    /// True once this session decodes audio; before that, key refusals across 2+ tracks fast-stop.
    session_decoded_audio: bool,
    session_refused_key_tracks: HashSet<SpotifyUri>,
    preload_armed: bool,
    next_reconnect: Option<Instant>,
    reconnect_backoff: Duration,
    /// True when cached auth failed on transport and shut down its session, leaving only `next_reconnect`.
    awaiting_transport_retry: bool,
    shuffle_pool: Vec<usize>,
    /// Explicitly queued tracks that play ahead of the background context (front plays next).
    priority_queue: VecDeque<usize>,
    /// Rows in `state.queue` that belong to the ephemeral priority tier rather than background context.
    priority_rows: HashSet<usize>,
    /// Resume split point (`0..=queue.len()`) in the background sequential queue while playing priority tracks.
    context_anchor: Option<usize>,
    freshness_shuffle: bool,
    eligibility_cache: Mutex<Option<EligibilityCache>>,
    /// Queue navigation history for Previous (capped at `MAX_NAV_HISTORY`).
    history: VecDeque<usize>,
    listening_history: ListeningHistory,
    history_owner: HistoryOwner,
    spotify_listening: crate::spotify_listening::SpotifyListening,
    random_state: u64,
    generation: u64,
    /// Generation the installed player's events carry (preserved across live-playback reconnects).
    player_generation: Option<u64>,
    /// Forwarder tasks awaited on shutdown so in-flight `SelectedAudio` events are not lost.
    player_event_tasks: VecDeque<tokio::task::JoinHandle<()>>,
    /// Audio customization revision expected by audio/loop signals.
    audio_revision: u64,
    /// Decoder hit EOF while a loop marker was still draining; marker must reload instead of seeking.
    loop_decoder_eof: bool,
    /// Loop jump requested but not yet confirmed; EOF racing ahead must reload instead of waiting.
    loop_jump_pending: bool,
    /// One-based pass through the active finite loop.
    loop_pass: u32,
    auth_running: bool,
    /// Generation captured when the current auth attempt started (for stale-completion cleanup).
    auth_generation: u64,
    normalisation: Arc<AtomicBool>,
    pending_auth: Option<PendingAuth>,
    oauth_cancel: Option<Arc<AtomicBool>>,
    account_premium: bool,
    audio_device: audio::SinkOpener,
    audio_device_present: audio::DevicePresence,
    audio_unavailable: Option<AudioUnavailable>,
    audio_probe_backoff: Duration,
    device_notifications: bool,
    pending_volume: Option<PendingVolume>,
    next_active_tick: Option<Instant>,
}

struct PendingVolume {
    volume: u16,
    changed_at: Instant,
}

/// Recoverable no-player state while the session remains live and the device probe recovers output.
struct AudioUnavailable {
    message: String,
    /// Next probe deadline (`None` when no device is present and OS notifications will wake us).
    retry_at: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlayerFailure {
    /// Missing/refused device or rebuild error; retries on [`AUDIO_PROBE_BACKOFF_MAX`].
    Ordinary,
    /// Hung driver open past [`AUDIO_START_TIMEOUT`]; retries on [`AUDIO_BLOCKED_PROBE_BACKOFF_MAX`] to bound leaked threads.
    Blocked,
}

impl PlayerFailure {
    fn ceiling(self) -> Duration {
        match self {
            Self::Ordinary => AUDIO_PROBE_BACKOFF_MAX,
            Self::Blocked => AUDIO_BLOCKED_PROBE_BACKOFF_MAX,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QueueKind {
    #[default]
    Generic,
    Playlist(Arc<PlaylistOrigins>),
    ExhaustedPlaylist,
    OnlyTrack,
}

/// Durable occurrence-level plan. The shuffle bag includes unplayed excluded
/// rows, which are deliberately not part of the public `upcoming` projection.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueNavigation {
    kind: QueueKind,
    shuffle_pool: Vec<usize>,
    history: VecDeque<usize>,
    #[serde(default)]
    priority_queue: VecDeque<usize>,
    #[serde(default)]
    priority_rows: Vec<usize>,
    #[serde(default)]
    context_anchor: Option<usize>,
}

impl QueueNavigation {
    pub fn previous_rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.history.iter().copied()
    }
}

enum PreviewQueue {
    Playlist(Arc<PlaylistRun>),
    OnlyTrack,
}

enum QueueStart {
    Generic,
    Playlist { origins: PlaylistOrigins, force_shuffle: bool },
    OnlyTrack,
    Preview(u64),
}

#[derive(Clone, Copy)]
enum QueueStartAudio {
    Play,
    LoadPaused,
    StageOnly,
}

struct PlaybackState {
    ready: bool,
    auth_state: AuthState,
    auth_url: Option<String>,
    playing: bool,
    position_ms: u32,
    duration_ms: u32,
    volume: u8,
    shuffle: bool,
    repeat: RepeatMode,
    speeds: PlaybackSpeeds,
    current_index: Option<usize>,
    queue: Vec<TrackRef>,
    error: Option<String>,
}

impl PlaybackState {
    fn current_uri(&self) -> Option<&str> {
        self.current_index
            .and_then(|index| self.queue.get(index))
            .map(|track| track.uri.as_str())
    }

    fn playback_speed(&self) -> f32 {
        self.speeds.of(self.current_uri())
    }
}

/// Independent remembered playback speeds for music tracks and podcast episodes.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PlaybackSpeeds {
    track: f32,
    episode: f32,
}

impl PlaybackSpeeds {
    const NORMAL: Self = Self { track: 1.0, episode: 1.0 };

    fn of(self, uri: Option<&str>) -> f32 {
        if uri.is_some_and(|uri| uri.starts_with("spotify:episode:")) {
            self.episode
        } else {
            self.track
        }
    }
}

struct UnavailableBurst {
    /// Clustered failures suppress cache eviction because the service, not the file, is failing.
    clustered: bool,
    consecutive: usize,
}

pub enum AuthSignal {
    Complete {
        generation: u64,
        result: Result<ConnectedSession, AuthFailure>,
    },
    PlayerRebuilt {
        generation: u64,
        normalisation: bool,
        result: Result<PlaybackHandles, PlaybackError>,
    },
}

pub enum PlayerSignal {
    Event { generation: u64, event: PlayerEvent },
    Closed { generation: u64 },
}

impl Engine {
    pub fn new(
        events: mpsc::UnboundedSender<EngineEvent>,
        cache: Cache,
        temporary_directory: std::path::PathBuf,
        credentials_file: std::path::PathBuf,
        state_directory: std::path::PathBuf,
        normalisation: bool,
        audio_device: audio::SinkOpener,
        audio_device_present: audio::DevicePresence,
        presentation: bool,
    ) -> Self {
        // An empty root is a history that loads, records and stores nothing.
        let (history_root, track_edits) = if presentation {
            (std::path::PathBuf::new(), TrackEditStore::in_memory())
        } else {
            (state_directory.clone(), TrackEditStore::load_or_empty(&state_directory))
        };
        let playlist_root = if presentation || state_directory.as_os_str().is_empty() {
            std::path::PathBuf::new()
        } else {
            state_directory.join("playlist-checkpoints")
        };
        let mut spotify_listening = crate::spotify_listening::SpotifyListening::new();
        if presentation {
            spotify_listening.set_enabled(false);
        }
        let random_state = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15)
            ^ u64::from(std::process::id());
        let volume = stored_volume_percent(&cache);
        Self {
            events,
            cache,
            temporary_directory,
            credentials_file,
            track_edits,
            state: PlaybackState {
                ready: false,
                auth_state: AuthState::Authenticating,
                auth_url: None,
                playing: false,
                position_ms: 0,
                duration_ms: 0,
                volume,
                shuffle: false,
                repeat: RepeatMode::Off,
                speeds: PlaybackSpeeds::NORMAL,
                current_index: None,
                queue: Vec::new(),
                error: None,
            },
            queue_kind: QueueKind::Generic,
            preview_queue: None,
            playlist_checkpoints: PlaylistCheckpoints::new(playlist_root),
            player: None,
            mixer: None,
            session: None,
            play_request_id: None,
            rows_revision: 1,
            cached_queue_arc: None,
            order_revision: 1,
            cached_upcoming_arc: None,
            cached_queue_navigation: None,
            cached_marks: Vec::new(),
            uncached_marks: Vec::new(),
            invalidated_cache_ids: HashSet::new(),
            positive_cache_ids: HashSet::new(),
            selected_cache_files: HashMap::new(),
            cache_evictions: HashMap::new(),
            cache_sender: None,
            loaded_track_id: None,
            drain_stop_at: None,
            audio_probe_generation: None,
            loading_failed: false,
            current_needs_load: false,
            preview_mode: false,
            presentation,
            preview_lease_id: 0,
            position_anchor: None,
            audible_speed: None,
            audio_start_position_ms: 0,
            last_track_change: None,
            pending_load_at: None,
            recent_track_changes: VecDeque::new(),
            recent_unavailable: VecDeque::new(),
            current_load_produced_audio: false,
            retry_current_at: None,
            failure_retried: false,
            key_retries: 0,
            key_hold: None,
            session_decoded_audio: false,
            session_refused_key_tracks: HashSet::new(),
            preload_armed: false,
            next_reconnect: None,
            reconnect_backoff: RECONNECT_BACKOFF_MIN,
            awaiting_transport_retry: false,
            shuffle_pool: Vec::new(),
            priority_queue: VecDeque::new(),
            priority_rows: HashSet::new(),
            context_anchor: None,
            freshness_shuffle: false,
            eligibility_cache: Mutex::new(None),
            history: VecDeque::new(),
            listening_history: ListeningHistory::new_deferred(history_root),
            history_owner: HistoryOwner::None,
            spotify_listening,
            random_state,
            generation: 0,
            player_generation: None,
            player_event_tasks: VecDeque::new(),
            // No marker produced before this engine was constructed belongs
            // to its first queue, even when the process-wide audio revision
            // was already advanced by an earlier player instance.
            audio_revision: crate::audio::customization_revision().wrapping_add(1),
            loop_decoder_eof: false,
            loop_jump_pending: false,
            loop_pass: 1,
            auth_running: false,
            auth_generation: 0,
            normalisation: Arc::new(AtomicBool::new(normalisation)),
            pending_auth: None,
            oauth_cancel: None,
            account_premium: true,
            audio_device,
            audio_device_present,
            audio_unavailable: None,
            audio_probe_backoff: AUDIO_PROBE_BACKOFF_MIN,
            device_notifications: false,
            pending_volume: None,
            next_active_tick: None,
        }
    }

    /// Privacy changes invalidate active/queued audio identities and abort any
    /// waiting/in-flight report; re-enabling starts a new segment, never backfill.
    pub fn set_spotify_listening_enabled(&mut self, enabled: bool) -> bool {
        let changed = self.spotify_listening.set_enabled(enabled && !self.presentation);
        if changed && self.pending_load_at.is_none() {
            self.bind_spotify_audio();
        }
        changed
    }

    pub fn set_freshness_shuffle(&mut self, enabled: bool) -> bool {
        if self.freshness_shuffle == enabled {
            return false;
        }
        self.freshness_shuffle = enabled;
        false
    }

    pub fn record_external_history(&mut self, event: ExternalHistoryEvent) {
        if self.presentation || self.preview_mode {
            return;
        }
        match event {
            ExternalHistoryEvent::StartOrResume(track) => {
                if self.history_owner == HistoryOwner::Builtin {
                    let _ = self.listening_history.finalize(false);
                }
                self.history_owner = HistoryOwner::External;
                self.listening_history.start_or_resume(&track);
            }
            ExternalHistoryEvent::Pause => {
                if self.history_owner == HistoryOwner::External {
                    self.listening_history.pause();
                }
            }
            ExternalHistoryEvent::Finalize { completed } => {
                if self.history_owner == HistoryOwner::External {
                    let _ = self.listening_history.finalize(completed);
                    self.history_owner = HistoryOwner::None;
                }
            }
        }
    }

    fn bind_spotify_audio(&mut self) {
        if !self.preview_mode {
            if let Some(track) = self.state.current_index.and_then(|index| self.state.queue.get(index)) {
                self.spotify_listening.begin(&track.uri, &track.context, self.state.shuffle,
                    self.state.repeat == RepeatMode::Track, self.state.repeat == RepeatMode::Context);
            }
        }
        audio::set_listening_counter(self.audio_revision,
            if self.preview_mode { None } else { self.spotify_listening.counter() });
    }

    pub async fn drain_spotify_listening(&mut self, events: &mut mpsc::UnboundedReceiver<PlayerSignal>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        // Stop native consumption first, without invalidating the authenticated
        // session that the bounded delivery drain still needs.
        self.save_playlist_checkpoint(false);
        self.commit_preview_playlist();
        audio::pause_output();
        self.detach_player();
        while let Some(mut task) = self.player_event_tasks.pop_front() {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
            }
        }
        // Only exact-owned SelectedAudio events survive detach's generation
        // gate. Transport events must not start another load during shutdown.
        while tokio::time::Instant::now() < deadline {
            let Ok(event) = events.try_recv() else { break; };
            self.on_player_signal(event);
        }
        self.spotify_listening.drain(deadline).await;
    }
    /// Records that the OS will report default-output changes, so a machine
    /// with no output device is not asked again on a clock.
    pub fn set_device_notifications(&mut self, available: bool) {
        self.device_notifications = available;
    }

    /// A handle that pages the listening archive off the command loop.
    pub fn history_reader(&self) -> crate::history::HistoryReader {
        self.listening_history.reader()
    }

    pub fn clear_history(&mut self) -> Result<bool, String> {
        self.listening_history.clear()?;
        self.history_owner = HistoryOwner::None;
        Ok(true)
    }
    pub fn rows_revision(&self) -> u64 {
        self.rows_revision
    }

    pub fn auth_generation(&self) -> u64 {
        self.auth_generation
    }

    pub fn track_edit_status(&self, track_id: &str, playlist_id: Option<&str>) -> TrackEditStatus {
        self.track_edits.status(track_id, playlist_id)
    }

    pub fn save_track_edit(
        &mut self,
        track_id: String,
        duration_ms: u32,
        cuts: Vec<TimeRange>,
        loop_range: Option<LoopRange>,
    ) -> Result<TrackEditDefinition, String> {
        self.invalidate_eligibility_cache();
        self.track_edits
            .save_definition(track_id, duration_ms, cuts, loop_range)
    }

    pub fn delete_track_edit(&mut self, track_id: &str) -> Result<(), String> {
        self.invalidate_eligibility_cache();
        self.track_edits.delete_definition(track_id)
    }

    pub fn set_playlist_track_edit_enabled(
        &mut self,
        playlist_id: &str,
        track_id: &str,
        enabled: bool,
    ) -> Result<(), String> {
        self.invalidate_eligibility_cache();
        self.track_edits.set_enabled(playlist_id, track_id, enabled)
    }
    pub fn playlist_excluded_track_ids(&self, playlist_id: &str) -> Result<Vec<String>, String> {
        self.track_edits.list_excluded_track_ids(playlist_id)
    }

    pub fn queue_metadata(&self, context: Option<&str>) -> Result<QueueMetadata, String> {
        let context = context.unwrap_or_else(|| self.current_context());
        let excluded_track_ids = match context.strip_prefix("playlist:") {
            Some(id) => self.playlist_excluded_track_ids(id)?,
            None => Vec::new(),
        };
        let (upcoming, priority_count) = self.upcoming_indices_with_priority();
        let repeat_current_on_eof = upcoming.is_empty()
            && self.shuffled_context_repeat_current().is_some_and(|current| {
                !(0..self.state.queue.len())
                    .any(|index| index != current && !self.priority_rows.contains(&index) && self.automatic_track_eligible(index))
            });
        Ok(QueueMetadata {
            excluded_track_ids,
            upcoming,
            priority_count,
            repeat_current_on_eof,
        })
    }

    pub fn playlist_queue_status(&self, playlist_id: &str) -> &'static str {
        if self.is_active_playlist(playlist_id) {
            "active"
        } else if self.playlist_checkpoints.contains(playlist_id)
            || self.preview_playlist().is_some_and(|run| run.origins.id == playlist_id)
        {
            "saved"
        } else if matches!(self.queue_kind, QueueKind::OnlyTrack)
            && automatic_playlist_id(self.current_context()) == Some(playlist_id)
        {
            "detour"
        } else {
            "none"
        }
    }

    fn is_active_playlist(&self, playlist_id: &str) -> bool {
        matches!(&self.queue_kind, QueueKind::Playlist(origins) if origins.id == playlist_id)
    }

    pub async fn load_playlist_checkpoints(&mut self) {
        self.playlist_checkpoints.load().await;
    }

    pub async fn flush_playlist_checkpoints(&mut self) -> Result<(), String> {
        self.playlist_checkpoints.flush().await
    }

    pub async fn checkpoint_playlist_queue(&mut self) -> Result<(), String> {
        self.save_playlist_checkpoint(true);
        if let Some(run) = self.preview_playlist().cloned() {
            self.playlist_checkpoints.put(run);
        }
        self.flush_playlist_checkpoints().await
    }

    fn current_context(&self) -> &str {
        self.state.current_index.and_then(|index| self.state.queue.get(index))
            .map_or("", |track| track.context.as_str())
    }

    pub fn set_playlist_track_excluded(
        &mut self,
        playlist_id: &str,
        track_id: &str,
        excluded: bool,
    ) -> Result<(), String> {
        self.track_edits
            .set_excluded(playlist_id, track_id, excluded)?;
        self.invalidate_eligibility_cache();
        // Exclusion changes never stop or reload the current track. They do
        // change every future choice, including a pending shuffle/preload
        // decision, so fix up those cheap plans immediately.
        if matches!(self.queue_kind, QueueKind::Playlist(_)) {
            // Eligibility is evaluated when this plan is read or consumed. Keep
            // the bag itself so a re-enabled unplayed row keeps its place.
            self.order_changed();
        } else {
            self.repair_shuffle_pool_for_eligibility();
        }
        self.preload_next();
        Ok(())
    }

    fn invalidate_eligibility_cache(&self) {
        *self.eligibility_cache.lock() = None;
    }

    fn push_history(&mut self, index: usize) {
        if self.history.len() >= MAX_NAV_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(index);
    }

    /// Marks the queue rows as moved: an install, an append, a removal or a
    /// move. The play order indexes the rows, so it moves with them.
    fn rows_changed(&mut self) {
        self.rows_revision = self.rows_revision.wrapping_add(1);
        self.cached_queue_arc = None;
        self.invalidate_eligibility_cache();
        self.order_changed();
    }

    /// Marks the play order as moved without touching the rows: the current
    /// row, the shuffle bag, the shuffle/repeat modes, or an exclusion that
    /// automatic playback respects.
    fn order_changed(&mut self) {
        self.order_revision = self.order_revision.wrapping_add(1);
        self.cached_upcoming_arc = None;
        self.cached_queue_navigation = None;
    }

    fn shared_queue_rows(&mut self) -> Arc<[TrackRef]> {
        let rows = &self.state.queue;
        Arc::clone(self.cached_queue_arc.get_or_insert_with(|| Arc::from(rows.as_slice())))
    }

    fn shared_upcoming_indices(&mut self) -> (Arc<[usize]>, usize) {
        if let Some((revision, upcoming, priority_count)) = &self.cached_upcoming_arc {
            if *revision == self.order_revision {
                return (Arc::clone(upcoming), *priority_count);
            }
        }
        let (upcoming_vec, priority_count) = self.upcoming_indices_with_priority();
        let upcoming: Arc<[usize]> = upcoming_vec.into();
        self.cached_upcoming_arc = Some((self.order_revision, Arc::clone(&upcoming), priority_count));
        (upcoming, priority_count)
    }

    fn sorted_priority_rows(&self) -> Vec<usize> {
        let mut rows: Vec<usize> = self.priority_rows.iter().copied().collect();
        rows.sort_unstable();
        rows
    }

    fn shared_queue_navigation(&mut self) -> Option<Arc<QueueNavigation>> {
        self.state.current_index?;
        if !self.state.shuffle
            && self.history.is_empty()
            && self.priority_queue.is_empty()
            && self.priority_rows.is_empty()
            && self.context_anchor.is_none()
            && matches!(self.queue_kind, QueueKind::Generic)
        {
            return None;
        }
        let priority_rows = self.sorted_priority_rows();
        Some(Arc::clone(self.cached_queue_navigation.get_or_insert_with(|| Arc::new(QueueNavigation {
            kind: self.queue_kind.clone(),
            shuffle_pool: self.shuffle_pool.clone(),
            history: self.history.clone(),
            priority_queue: self.priority_queue.clone(),
            priority_rows,
            context_anchor: self.context_anchor,
        }))))
    }

    fn playlist_snapshot(&mut self, keep_running: bool) -> Option<PlaylistRun> {
        let QueueKind::Playlist(origins) = &self.queue_kind else { return None; };
        let origins = if keep_running {
            origins.as_ref().clone()
        } else {
            let QueueKind::Playlist(origins) = std::mem::take(&mut self.queue_kind) else {
                unreachable!()
            };
            self.cached_queue_navigation = None;
            Arc::unwrap_or_clone(origins)
        };
        let current = self.state.current_index?;
        self.tick_position();
        let priority_rows = self.sorted_priority_rows();
        if !keep_running {
            self.priority_rows.clear();
        }
        Some(PlaylistRun {
            origins,
            rows: self.shared_queue_rows(),
            current,
            position_ms: self.state.position_ms,
            loop_pass: self.loop_pass,
            shuffle: self.state.shuffle,
            repeat: self.state.repeat,
            shuffle_pool: if keep_running { self.shuffle_pool.clone() } else { std::mem::take(&mut self.shuffle_pool) },
            history: if keep_running { self.history.clone() } else { std::mem::take(&mut self.history) },
            priority_queue: if keep_running { self.priority_queue.clone() } else { std::mem::take(&mut self.priority_queue) },
            priority_rows,
            context_anchor: if keep_running { self.context_anchor } else { self.context_anchor.take() },
        })
    }

    fn save_playlist_checkpoint(&mut self, keep_running: bool) {
        if let Some(run) = self.playlist_snapshot(keep_running) {
            self.playlist_checkpoints.put(Arc::new(run));
        }
    }

    fn preview_playlist(&self) -> Option<&Arc<PlaylistRun>> {
        match &self.preview_queue {
            Some(PreviewQueue::Playlist(run)) => Some(run),
            _ => None,
        }
    }

    fn commit_preview_playlist(&mut self) {
        if let Some(PreviewQueue::Playlist(run)) = self.preview_queue.take() {
            self.playlist_checkpoints.put(run);
        }
    }

    fn prepare_queue_replacement(&mut self, preview: bool) {
        if preview {
            if let Some(run) = self.playlist_snapshot(false) {
                self.preview_queue = Some(PreviewQueue::Playlist(Arc::new(run)));
            } else if matches!(self.queue_kind, QueueKind::OnlyTrack) {
                self.preview_queue = Some(PreviewQueue::OnlyTrack);
            }
        } else {
            self.save_playlist_checkpoint(false);
        }
        self.queue_kind = QueueKind::Generic;
    }

    fn finish_playlist_run(&mut self) {
        if let QueueKind::Playlist(origins) = &self.queue_kind {
            self.playlist_checkpoints.remove(&origins.id);
            self.queue_kind = QueueKind::ExhaustedPlaylist;
            self.cached_queue_navigation = None;
        }
    }

    fn seed_positive_cache_ids(&mut self, start: usize) {
        for track in &self.state.queue[start..] {
            if track.cached
                && track.uri.starts_with("spotify:track:")
                && !self.positive_cache_ids.contains(&track.id)
            {
                self.positive_cache_ids.insert(track.id.clone());
            }
        }
        trim_cache_set(&mut self.positive_cache_ids);
    }

    /// Publishes full authoritative state, reusing cached `Arc` slices when rows and order didn't change.
    pub fn emit_state(&mut self) -> Result<(), String> {
        let current_uri = self
            .state
            .current_index
            .and_then(|index| self.state.queue.get(index))
            .map(|track| track.uri.clone())
            .unwrap_or_default();
        let (position_ms, duration_ms) = self.transport_position_and_duration();
        let queue_revision = self.rows_revision;
        let order_revision = self.order_revision;
        let queue = self.shared_queue_rows();
        let (upcoming, priority_count) = self.shared_upcoming_indices();
        let queue_navigation = self.shared_queue_navigation();
        let cached_ids = std::mem::take(&mut self.cached_marks);
        let uncached_ids = std::mem::take(&mut self.uncached_marks);
        let preload_uri = self
            .preload_row()
            .map(|row| row.uri.clone())
            .unwrap_or_default();
        let state = PublishedPlaybackState {
            ready: self.state.ready,
            auth_state: self.state.auth_state.as_str().to_owned(),
            auth_url: self.state.auth_url.clone().unwrap_or_default(),
            playing: self.state.playing,
            buffering: self.state.playing
                && (self.loading_failed || !self.current_load_produced_audio),
            output_device_id: String::new(),
            output_device_name: String::new(),
            preview: self.preview_mode,
            username: self
                .session
                .as_ref()
                .map(|session| session.username())
                .unwrap_or_default(),
            position_ms,
            duration_ms,
            volume: self.state.volume,
            shuffle: self.state.shuffle,
            repeat: self.state.repeat.as_str().to_owned(),
            playback_speed: self.state.playback_speed(),
            track_speed: self.state.speeds.track,
            episode_speed: self.state.speeds.episode,
            audible_playback_speed: self.audible_speed.unwrap_or(self.state.playback_speed()),
            current_index: self.state.current_index,
            current_uri,
            context: self.current_context().to_owned(),
            queue,
            queue_revision,
            order_revision,
            upcoming,
            priority_count,
            queue_navigation,
            preload_uri,
            cached_ids: (!cached_ids.is_empty()).then(|| cached_ids.clone()),
            uncached_ids: (!uncached_ids.is_empty()).then(|| uncached_ids.clone()),
            error: self.playback_error().unwrap_or_default().to_owned(),
        };
        self.events
            .send(EngineEvent::State {
                state,
                cached_ids,
                uncached_ids,
            })
            .map_err(|_| "engine event channel closed".to_owned())
    }

    pub fn emit_position(&self) -> Result<(), String> {
        let (position_ms, duration_ms) = self.transport_position_and_duration();
        self.events
            .send(EngineEvent::Position(PositionHeartbeat {
                position_ms,
                duration_ms,
            }))
            .map_err(|_| "engine event channel closed".to_owned())
    }

    pub fn emit_volume(&self) -> Result<(), String> {
        self.events
            .send(EngineEvent::Volume(self.state.volume))
            .map_err(|_| "engine event channel closed".to_owned())
    }

    pub fn emit_audio_output_changed(&self, endpoint: Option<String>) -> Result<(), String> {
        self.events
            .send(EngineEvent::AudioOutputChanged(endpoint))
            .map_err(|_| "engine event channel closed".to_owned())
    }

    /// Persists a pending volume once it has been quiet for [`VOLUME_PERSIST_QUIET`].
    pub fn tick_volume_persist(&mut self) {
        let Some(pending) = self.pending_volume.as_ref() else {
            return;
        };
        if pending.changed_at.elapsed() >= VOLUME_PERSIST_QUIET {
            self.flush_pending_volume();
        }
    }

    fn flush_pending_volume(&mut self) {
        if let Some(pending) = self.pending_volume.take() {
            if !self.presentation {
                self.cache.save_volume(pending.volume);
            }
        }
    }

    /// Next deadline requiring work, or `None` at rest so the command loop never polls idly.
    pub fn next_work_deadline(&mut self) -> Option<Instant> {
        self.spotify_listening.collect();
        let reconnecting = self.auth_running || self.awaiting_transport_retry;
        let active = self.state.playing && self.session.is_some() && self.player.is_some()
            && self.pending_load_at.is_none()
            && (!reconnecting || self.current_load_produced_audio && !self.loading_failed);
        if active {
            self.next_active_tick.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
        } else {
            self.next_active_tick = None;
        }
        let volume = self.pending_volume.as_ref()
            .map(|pending| pending.changed_at + VOLUME_PERSIST_QUIET);
        let reconnect = (!self.auth_running).then_some(self.next_reconnect).flatten();
        let audio = self.session.as_ref().and(self.audio_unavailable.as_ref())
            .filter(|_| self.player.is_none())
            .filter(|_| self.audio_probe_generation != Some(self.generation))
            .and_then(|unavailable| unavailable.retry_at);
        let retry = self.retry_deadline();
        let preload = if active && self.current_load_produced_audio && !self.loading_failed
            && !self.preload_armed
        {
            self.tick_position();
            let (position, duration) = self.transport_position_and_duration();
            (duration > 0).then(|| {
                let remaining = duration.saturating_sub(position)
                    .saturating_sub(PRELOAD_WATERMARK_MS.min(duration / 2));
                Instant::now() + Duration::from_secs_f64(
                    f64::from(remaining) / (1_000.0 * f64::from(self.audible_speed.unwrap_or(self.state.playback_speed())))
                )
            })
        } else {
            None
        };
        let load = self.pending_load_deadline().map(TokioInstant::into_std);
        [self.next_active_tick, volume, reconnect, audio, retry, preload, self.drain_stop_at, load]
            .into_iter().flatten().min()
    }

    /// Stops the player once natural queue-EOF audio has finished draining so the sink stops firing callbacks.
    pub fn tick_output_drain(&mut self) {
        if self.drain_stop_at.is_none_or(|due| Instant::now() < due) {
            return;
        }
        self.drain_stop_at = None;
        self.spotify_listening.collect();
        if let Some(player) = &self.player {
            player.stop();
        }
        self.invalidate_audio_signals();
    }

    pub fn take_active_tick(&mut self) -> bool {
        if self.next_active_tick.is_some_and(|due| Instant::now() >= due) {
            self.next_active_tick = None;
            true
        } else {
            false
        }
    }

    /// Flushes any pending deferred volume write before cloning the cache for player construction.
    fn construction_cache(&mut self) -> Cache {
        self.flush_pending_volume();
        self.cache.clone()
    }

    fn current_timeline(&self) -> EditTimeline<'_> {
        let cuts = self
            .state
            .current_index
            .and_then(|index| self.state.queue.get(index))
            .and_then(|track| track.effective_edit.as_ref())
            .map(|edit| edit.cuts.as_slice())
            .unwrap_or_default();
        EditTimeline::new(self.state.duration_ms, cuts)
    }

    fn transport_position_and_duration(&self) -> (u32, u32) {
        let timeline = self.current_timeline();
        (
            timeline.source_to_compiled(self.state.position_ms),
            timeline.compiled_duration_ms(),
        )
    }

    fn update_transport_position(&mut self, position_ms: u32) {
        let source_position_ms = self.current_timeline().compiled_to_source(position_ms);
        self.update_position(source_position_ms);
    }

    fn update_position(&mut self, position_ms: u32) {
        self.state.position_ms = position_ms.min(self.state.duration_ms);
        self.position_anchor = Some((self.state.position_ms, Instant::now()));
    }

    fn audible_position(&self) -> Option<u32> {
        let elapsed = crate::audio::audible_elapsed_ms(self.audio_revision)?;
        Some(self.source_position_after_audio(elapsed))
    }

    fn source_position_after_audio(&self, elapsed: f64) -> u32 {
        let timeline = self.current_timeline();
        let start = timeline.source_to_compiled(self.audio_start_position_ms);
        timeline.compiled_to_source(
            start.saturating_add(elapsed.round().min(f64::from(u32::MAX)) as u32)
                .min(timeline.compiled_duration_ms()),
        )
    }

    fn update_player_position(&mut self, position_ms: u32) {
        // Prefer the consumer's audible clock over librespot's decode-ahead head.
        self.update_position(self.audible_position().unwrap_or(position_ms));
    }

    fn prepare_audio_resume(&mut self) -> Option<librespot_playback::player::DecoderTransition> {
        if !self.state.playing && self.current_load_produced_audio
            && self.audible_position().is_none() && !crate::audio::customization_pending(self.audio_revision)
        {
            // Rebuild customization only if unsolicited stop/device loss discarded the consumer clock.
            self.configure_current_audio(self.state.position_ms, Some(self.loop_pass));
            return Some(crate::audio::decoder_transition(self.audio_revision));
        }
        None
    }

    /// Projects playhead position while actively producing audio; stays frozen while paused, loading, or failed.
    pub fn tick_position(&mut self) -> bool {
        self.tick_position_at(Instant::now())
    }

    fn tick_position_at(&mut self, at: Instant) -> bool {
        if !self.state.playing || self.loading_failed || !self.current_load_produced_audio {
            return false;
        }
        if let Some(position) = self.audible_position() {
            self.state.position_ms = position;
            return true;
        }
        let Some((anchor_position_ms, anchor_time)) = self.position_anchor else {
            return false;
        };
        let elapsed_ms =
            (at.saturating_duration_since(anchor_time).as_secs_f64() * 1_000.0
                * f64::from(self.audible_speed.unwrap_or(self.state.playback_speed())))
                .round()
                .min(f64::from(u32::MAX)) as u32;
        let source_position_ms = {
            let timeline = self.current_timeline();
            let compiled_anchor_ms = timeline.source_to_compiled(anchor_position_ms);
            let compiled_position_ms = compiled_anchor_ms
                .saturating_add(elapsed_ms)
                .min(timeline.compiled_duration_ms());
            timeline.compiled_to_source(compiled_position_ms)
        };
        self.state.position_ms = source_position_ms;
        true
    }

    /// Checks only the outgoing and current track against the audio cache on track changes.
    fn mark_cached_tracks(&mut self, outgoing: Option<String>) {
        let current = self
            .state
            .current_index
            .and_then(|index| self.state.queue.get(index))
            .filter(|track| track.uri.starts_with("spotify:track:"))
            .map(|track| track.id.clone());
        let candidates: Vec<String> = outgoing
            .into_iter()
            .chain(current)
            .filter(|id| !self.cached_marks.contains(id))
            .filter(|id| !self.invalidated_cache_ids.contains(id))
            .filter(|id| !self.state.queue.iter().any(|track| track.id == *id && track.cached))
            .collect();
        if candidates.is_empty() {
            return;
        }
        for id in crate::browse::cached_track_ids(&candidates, Some(&self.cache)) {
            bound_cache_set(&mut self.positive_cache_ids, &id);
            self.positive_cache_ids.insert(id.clone());
            self.uncached_marks.retain(|held| held != &id);
            for track in &mut self.state.queue {
                if track.id == id && track.uri.starts_with("spotify:track:") {
                    if !track.cached {
                        track.cached = true;
                        self.cached_queue_arc = None;
                    }
                }
            }
            if !self.cached_marks.contains(&id) {
                self.cached_marks.push(id);
            }
        }
    }

    /// Detects an invalidated session or due transport retry and advances reconnect backoff.
    fn prepare_session_reconnect(&mut self) -> Option<bool> {
        if self.auth_running {
            return None;
        }
        let dead = self
            .session
            .as_ref()
            .is_some_and(librespot_core::Session::is_invalid);
        let retry_armed = self.awaiting_transport_retry && self.next_reconnect.is_some();
        if !dead && !retry_armed {
            self.next_reconnect = None;
            self.reconnect_backoff = RECONNECT_BACKOFF_MIN;
            return None;
        }

        let now = Instant::now();
        if let Some(due) = self.next_reconnect {
            if now < due {
                return None;
            }
            self.reconnect_backoff = (self.reconnect_backoff * 2).min(RECONNECT_BACKOFF_MAX);
        } else {
            eprintln!("Spotify session went invalid; reconnecting");
        }
        self.next_reconnect = Some(now + self.reconnect_backoff);
        Some(dead)
    }

    pub fn tick_session_health(&mut self, sender: &mpsc::UnboundedSender<AuthSignal>) -> bool {
        let Some(dead) = self.prepare_session_reconnect() else {
            return false;
        };
        let preserve = self.state.playing && self.state.current_index.is_some();
        self.start_cached_authentication(sender.clone(), preserve);
        if dead && self.auth_running {
            self.state.error = Some("the Spotify connection dropped; reconnecting".to_owned());
        }
        true
    }

    /// Cached reconnect accepts transport intent immediately while loading waits for the live session.
    fn runs_during_reconnect(&self, command: &EngineCommand) -> bool {
        (self.auth_running || self.awaiting_transport_retry)
            && matches!(command, EngineCommand::Play | EngineCommand::Pause
                | EngineCommand::PlayQueue { .. } | EngineCommand::PlayExistingQueueRow { .. }
                | EngineCommand::PlayQueueIndex { .. } | EngineCommand::RestoreQueue { .. }
                | EngineCommand::RestorePlayback { .. } | EngineCommand::SelectPausedQueueRow { .. }
                | EngineCommand::PlayPlaylistQueue { .. } | EngineCommand::JumpPlaylistRow { .. }
                | EngineCommand::PlayOnlyTrack { .. } | EngineCommand::ResumePlaylistQueue { .. }
                | EngineCommand::SetQueueCursor { .. })
    }

    /// Handles an OS default-output switch by detaching any active stream and arming an immediate probe.
    pub fn on_default_output_changed(&mut self) -> bool {
        if !self.state.ready || self.session.is_none() {
            return false;
        }
        // Skip teardown/banner churn when a paused lazy player has no open native stream.
        if self.player.is_some()
            && self.audio_unavailable.is_none()
            && !self.state.playing
            && self.drain_stop_at.is_none()
        {
            let stream_closed = match crate::audio::live_output_stream_open() {
                Some(open) => !open,
                None => self.state.current_index.is_none() || self.current_needs_load,
            };
            if stream_closed {
                return false;
            }
        }
        // Preserve backoff across OS switch notifications so bursts never wedge retries at 10s.
        let previous_backoff = self.audio_probe_backoff;
        self.enter_audio_unavailable(
            "the default audio output changed; switching playback".to_owned(),
            PlayerFailure::Ordinary,
        );
        self.audio_probe_backoff = previous_backoff;
        if let Some(unavailable) = self.audio_unavailable.as_mut() {
            unavailable.retry_at = Some(Instant::now());
        }
        true
    }

    fn spawn_player_rebuild(
        &mut self,
        session: librespot_core::Session,
        sender: &mpsc::UnboundedSender<AuthSignal>,
        fixed_normalisation: Option<bool>,
    ) {
        let generation = self.generation;
        let cache = self.construction_cache();
        let normalisation = Arc::clone(&self.normalisation);
        let audio = Arc::clone(&self.audio_device);
        let sender = sender.clone();
        tokio::spawn(async move {
            let enabled = fixed_normalisation
                .unwrap_or_else(|| normalisation.load(Ordering::Acquire));
            let result = create_playback(session, cache, enabled, audio).await;
            let _ = sender.send(AuthSignal::PlayerRebuilt {
                generation,
                normalisation: enabled,
                result,
            });
        });
    }

    /// Probes for an output device when due; skips construction when no device is present.
    pub fn tick_audio_device(&mut self, sender: &mpsc::UnboundedSender<AuthSignal>) -> bool {
        if self.audio_probe_generation == Some(self.generation) || self.player.is_some() {
            return false;
        }
        let Some(unavailable) = self.audio_unavailable.as_ref() else {
            return false;
        };
        if unavailable.retry_at.is_none_or(|due| Instant::now() < due) {
            return false;
        }
        let Some(session) = self.session.clone() else {
            return false;
        };
        if !(self.audio_device_present)() {
            let retry_at = (!self.device_notifications)
                .then(|| self.next_device_probe(PlayerFailure::Ordinary));
            if let Some(unavailable) = self.audio_unavailable.as_mut() {
                unavailable.retry_at = retry_at;
            }
            return false;
        }
        if let Some(unavailable) = self.audio_unavailable.as_mut() {
            unavailable.retry_at = Some(Instant::now() + AUDIO_START_TIMEOUT);
        }
        self.audio_probe_generation = Some(self.generation);
        self.spawn_player_rebuild(session, sender, None);
        false
    }

    /// Arms the next probe clamped to `failure`'s ceiling so ordinary failures don't inherit blocked backoff.
    fn next_device_probe(&mut self, failure: PlayerFailure) -> Instant {
        let ceiling = failure.ceiling();
        let wait = self.audio_probe_backoff.min(ceiling);
        self.audio_probe_backoff = (wait * 2).min(ceiling);
        Instant::now() + wait
    }

    /// Enters the recoverable no-player state, keeping session, queue, playhead, and `state.playing`.
    fn enter_audio_unavailable(&mut self, message: String, failure: PlayerFailure) {
        self.detach_player();
        self.generation = self.generation.wrapping_add(1);
        self.pause_listening();
        if audio_unavailable_is_news(
            self.audio_unavailable.as_ref().map(|previous| previous.message.as_str()),
            &message,
        ) {
            eprintln!("audio: {message}");
        }
        self.state.error = Some(message.clone());
        let retry_at = Some(self.next_device_probe(failure));
        self.audio_unavailable = Some(AudioUnavailable { message, retry_at });
    }

    /// Clears the outage banner on player install; backoff resets only on `OutputReady`.
    fn clear_audio_unavailable(&mut self) {
        if self.audio_unavailable.take().is_some() {
            self.state.error = None;
        }
    }

    /// Commands that mutate engine-owned state without needing an open audio device.
    fn runs_without_output_device(&self, command: &EngineCommand) -> bool {
        self.state.ready
            && self.audio_unavailable.is_some()
            && matches!(
                command,
                EngineCommand::Play
                    | EngineCommand::Pause
                    | EngineCommand::PlayExistingQueueRow { start_playing: false, .. }
                    | EngineCommand::PlayPlaylistQueue { start_playing: false, .. }
                    | EngineCommand::JumpPlaylistRow { start_playing: false, .. }
                    | EngineCommand::PlayOnlyTrack { start_playing: false, .. }
                    | EngineCommand::ResumePlaylistQueue { start_playing: false, .. }
                    | EngineCommand::SetVolume { .. }
                    | EngineCommand::SetShuffle { .. }
                    | EngineCommand::SetRepeat { .. }
                    | EngineCommand::SetPlaybackSpeed { .. }
                    | EngineCommand::SetPlaybackSpeeds { .. }
                    | EngineCommand::RestoreQueue { .. }
                    | EngineCommand::RestorePlayback { .. }
                    | EngineCommand::SelectPausedQueueRow { .. }
                    | EngineCommand::SetQueueCursor { .. }
            )
    }

    fn playback_error(&self) -> Option<&str> {
        self.state.error.as_deref()
            .or_else(|| self.key_hold.map(|hold| hold.message(self.state.playing)))
    }

    /// Clears `state.error` unless an audio-device outage is still in force.
    fn clear_error(&mut self) {
        if self.state.ready && self.audio_unavailable.is_none() {
            self.state.error = None;
        }
    }

    pub fn set_normalisation(
        &mut self,
        enabled: bool,
        sender: &mpsc::UnboundedSender<AuthSignal>,
    ) -> bool {
        if self.normalisation.swap(enabled, Ordering::AcqRel) == enabled {
            return false;
        }
        if !self.state.ready || self.player.is_none() {
            return true;
        }
        let Some(session) = self.session.clone() else {
            return true;
        };
        self.spawn_player_rebuild(session, sender, Some(enabled));
        true
    }

    /// Updates the preferred local OS audio output (`None` = System default) and
    /// hot-swaps the stream if audio is active. Never changes play/pause intent.
    pub fn set_output_device(
        &mut self,
        device: Option<String>,
        sender: &mpsc::UnboundedSender<AuthSignal>,
    ) -> bool {
        if !crate::audio::set_selected_output_device(device) {
            return false;
        }
        if !self.state.ready || self.session.is_none() {
            return false;
        }
        if let Some(unavailable) = self.audio_unavailable.as_mut() {
            self.audio_probe_backoff = AUDIO_PROBE_BACKOFF_MIN;
            unavailable.retry_at = Some(Instant::now());
            self.tick_audio_device(sender);
            return false;
        }
        if self.player.is_some() {
            // Idle lazy sink has no open stream: next play opens the new device directly.
            if !self.state.playing && self.drain_stop_at.is_none() {
                let stream_closed = match crate::audio::live_output_stream_open() {
                    Some(open) => !open,
                    None => self.state.current_index.is_none() || self.current_needs_load,
                };
                if stream_closed {
                    return false;
                }
            }
            if let Some(session) = self.session.clone() {
                self.spawn_player_rebuild(session, sender, None);
            }
        }
        false
    }

    pub fn start_authentication(&mut self, sender: mpsc::UnboundedSender<AuthSignal>) {
        self.start_cached_authentication(sender, false);
        self.listening_history.start_loading();
    }

    fn start_cached_authentication(
        &mut self,
        sender: mpsc::UnboundedSender<AuthSignal>,
        preserve_active_playback: bool,
    ) {
        if self.auth_running {
            return;
        }
        let generation = self.begin_cached_authentication(preserve_active_playback);
        if self.cache.credentials().is_none() {
            self.auth_running = false;
            self.enter_needs_login();
            return;
        }
        let cache = self.construction_cache();
        let temporary_directory = self.temporary_directory.clone();
        let normalisation = Arc::clone(&self.normalisation);
        let audio = Arc::clone(&self.audio_device);
        tokio::spawn(async move {
            let result = connect_cached(cache, temporary_directory, normalisation, audio).await;
            let _ = sender.send(AuthSignal::Complete { generation, result });
        });
    }

    fn begin_cached_authentication(&mut self, preserve_active_playback: bool) -> u64 {
        self.cancel_cache_evictions();
        if !preserve_active_playback {
            self.finalize_listening(false);
            self.stop_playback_handles();
        }
        self.auth_running = true;
        self.generation = self.generation.wrapping_add(1);
        self.auth_generation = self.generation;
        self.state.ready = false;
        self.state.auth_state = AuthState::Authenticating;
        self.state.error = None;
        self.generation
    }

    fn clear_queue_state(&mut self) {
        self.queue_kind = QueueKind::Generic;
        self.preview_queue = None;
        self.state.playing = false;
        self.state.position_ms = 0;
        self.state.duration_ms = 0;
        self.state.current_index = None;
        self.state.queue.clear();
        self.rows_changed();
        self.history.clear();
        self.shuffle_pool.clear();
        self.priority_queue.clear();
        self.priority_rows.clear();
        self.context_anchor = None;
    }

    /// Tears down playback, clears queue/session state, and prepares a fresh OAuth authorize URL.
    fn enter_needs_login(&mut self) {
        self.save_playlist_checkpoint(false);
        self.commit_preview_playlist();
        self.playlist_checkpoints.set_account(None);
        self.shutdown_playback();
        self.clear_queue_state();
        self.state.ready = false;
        self.state.auth_state = AuthState::NeedsLogin;
        self.current_needs_load = false;
        self.preview_mode = false;
        self.preview_lease_id = 0;
        self.next_reconnect = None;
        self.awaiting_transport_retry = false;
        self.audio_unavailable = None;
        self.audio_probe_backoff = AUDIO_PROBE_BACKOFF_MIN;
        self.account_premium = true;
        self.session_decoded_audio = false;
        self.session_refused_key_tracks.clear();
        self.state.error = None;
        match prepare_oauth() {
            Ok(pending) => {
                self.state.auth_url = Some(pending.auth_url.clone());
                self.pending_auth = Some(pending);
            }
            Err(error) => {
                self.state.auth_url = None;
                self.state.error = Some(error);
            }
        }
    }

    fn cancel_oauth_listener(&mut self) {
        if let Some(cancel) = self.oauth_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
    }

    fn is_premium_account(&self) -> bool {
        self.account_premium && self.session.as_ref().is_none_or(session_is_premium)
    }

    /// Starts OAuth after synchronously binding the loopback callback port so the UI can open the browser immediately.
    pub fn login(
        &mut self,
        auth_sender: &mpsc::UnboundedSender<AuthSignal>,
    ) -> Result<bool, String> {
        if self.state.auth_state == AuthState::Ready || self.auth_running {
            return Ok(true);
        }
        let (pending, listener, cancel) = self.begin_login_flow()?;
        let generation = self.generation;
        let auth_sender = auth_sender.clone();
        let cache = self.construction_cache();
        let temporary_directory = self.temporary_directory.clone();
        let normalisation = Arc::clone(&self.normalisation);
        let audio = Arc::clone(&self.audio_device);
        tokio::spawn(async move {
            let result = complete_oauth(
                cache,
                temporary_directory,
                pending,
                listener,
                cancel,
                normalisation,
                audio,
            )
            .await;
            let _ = auth_sender.send(AuthSignal::Complete {
                generation,
                result: result.map_err(AuthFailure::Rejected),
            });
        });
        Ok(true)
    }

    /// Binds the loopback port before mutating state so a bind error preserves `pending_auth` for retry.
    fn begin_login_flow(
        &mut self,
    ) -> Result<(PendingAuth, OauthListener, Arc<AtomicBool>), String> {
        let listener = bind_oauth_listener()?;
        let pending = match self.pending_auth.take() {
            Some(pending) => pending,
            None => prepare_oauth()?,
        };
        self.cancel_oauth_listener();
        let cancel = Arc::new(AtomicBool::new(false));
        self.oauth_cancel = Some(Arc::clone(&cancel));
        self.shutdown_playback();
        self.auth_running = true;
        self.generation = self.generation.wrapping_add(1);
        self.auth_generation = self.generation;
        self.state.ready = false;
        self.state.auth_state = AuthState::Authenticating;
        self.state.playing = false;
        self.state.error = None;
        self.state.auth_url = Some(pending.auth_url.clone());
        Ok((pending, listener, cancel))
    }

    pub fn logout(&mut self) -> Result<bool, String> {
        self.cancel_oauth_listener();
        self.auth_running = false;
        self.generation = self.generation.wrapping_add(1);
        crate::browse::clear_canvas_cache();
        crate::browse::clear_lyrics_cache();
        self.enter_needs_login();
        if let Err(error) = self.clear_cached_credentials() {
            eprintln!("could not clear cached Spotify credentials: {error}");
            self.state.error = Some(format!("could not clear cached credentials: {error}"));
        }
        Ok(true)
    }

    fn clear_cached_credentials(&self) -> Result<(), String> {
        let path = &self.credentials_file;
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    fn install_playback_handles(
        &mut self,
        handles: PlaybackHandles,
        generation: u64,
        resume: bool,
        apply_volume: bool,
        player_sender: mpsc::UnboundedSender<PlayerSignal>,
    ) {
        if apply_volume {
            let volume = percent_to_volume(self.state.volume);
            handles.mixer.set_volume(volume);
            crate::audio::set_sink_volume(volume);
        }
        self.player = Some(handles.player);
        self.mixer = Some(handles.mixer);
        self.clear_audio_unavailable();
        self.current_needs_load = self.state.current_index.is_some();
        self.play_request_id = None;
        if resume {
            if let Err(error) = self.request_current_load_at_loop_pass(true) {
                self.state.playing = false;
                self.state.error = Some(error);
            }
        }
        self.forward_player_events(handles.events, generation, player_sender);
    }

    pub fn on_auth_signal(
        &mut self,
        signal: AuthSignal,
        player_sender: mpsc::UnboundedSender<PlayerSignal>,
    ) -> bool {
        match signal {
            AuthSignal::Complete { generation, result } => {
                if generation != self.generation {
                    if let Ok(connected) = result {
                        connected.session.shutdown();
                        if let Ok(handles) = connected.playback {
                            retire_player_off_thread(handles.player);
                        }
                    }
                    self.abandon_cached_authentication(generation);
                    return false;
                }
                self.auth_running = false;
                self.oauth_cancel = None;
                match result {
                    Ok(connected) => {
                        let username = connected.session.username();
                        let account = (!username.is_empty()).then_some(username);
                        if self.playlist_checkpoints.account() != account.as_deref()
                            && (self.playlist_checkpoints.account().is_some()
                                || !matches!(self.queue_kind, QueueKind::Generic)
                                || self.preview_queue.is_some())
                        {
                            self.save_playlist_checkpoint(false);
                            self.leave_preview_mode();
                            self.clear_queue_state();
                        }
                        self.playlist_checkpoints.set_account(account);
                        let had_queue = self.state.current_index.is_some();
                        let restored_volume = self.state.volume;
                        let resume = had_queue && self.state.playing;
                        if !resume {
                            self.finalize_listening(false);
                        }
                        self.stop_playback_handles();
                        self.state.ready = true;
                        self.state.auth_state = AuthState::Ready;
                        self.state.auth_url = None;
                        self.pending_auth = None;
                        self.account_premium =
                            connected.is_premium && session_is_premium(&connected.session);
                        self.session_decoded_audio = false;
                        self.session_refused_key_tracks.clear();
                        self.session = Some(connected.session);
                        self.spotify_listening.set_session(self.session.as_ref().expect("installed session").clone());
                        self.next_reconnect = None;
                        self.reconnect_backoff = RECONNECT_BACKOFF_MIN;
                        self.awaiting_transport_retry = false;
                        match connected.playback {
                            Ok(handles) => {
                                self.state.volume = if had_queue {
                                    restored_volume
                                } else {
                                    handles.volume_percent
                                };
                                self.clear_audio_unavailable();
                                self.clear_error();
                                if had_queue {
                                    self.state.playing = resume;
                                }
                                self.install_playback_handles(
                                    handles,
                                    generation,
                                    resume,
                                    had_queue,
                                    player_sender,
                                );
                                if !self.account_premium && self.state.error.is_none() {
                                    self.state.error = Some(PREMIUM_REQUIRED_MESSAGE.to_owned());
                                }
                            }
                            Err(message) => {
                                self.enter_audio_unavailable(message, PlayerFailure::Ordinary);
                            }
                        }
                        true
                    }
                    Err(failure) => {
                        eprintln!("Spotify playback authentication failed: {failure}");
                        match failure {
                            AuthFailure::Rejected(message) => {
                                self.enter_needs_login();
                                self.state.error = Some(message);
                            }
                            AuthFailure::Unreachable(message) => {
                                self.state.ready = false;
                                self.state.auth_state = AuthState::Authenticating;
                                self.state.error = Some(message);
                                self.reconnect_backoff =
                                    (self.reconnect_backoff * 2).min(RECONNECT_BACKOFF_MAX);
                                self.next_reconnect = Some(Instant::now() + self.reconnect_backoff);
                                self.awaiting_transport_retry = true;
                            }
                        }
                        true
                    }
                }
            }
            AuthSignal::PlayerRebuilt {
                generation,
                normalisation,
                result,
            } => {
                if self.audio_probe_generation == Some(generation) {
                    self.audio_probe_generation = None;
                }
                if !self.player_rebuild_is_current(generation, normalisation) {
                    if let Ok(handles) = result {
                        retire_player_off_thread(handles.player);
                    }
                    return false;
                }
                let handles = match result {
                    Ok(handles) => handles,
                    Err(PlaybackError::NoOutputDevice(message)) => {
                        self.enter_audio_unavailable(message, PlayerFailure::Ordinary);
                        return true;
                    }
                    Err(PlaybackError::DeviceOpenBlocked(message)) => {
                        self.enter_audio_unavailable(message, PlayerFailure::Blocked);
                        return true;
                    }
                    Err(error) => {
                        // Detach the incumbent so a failed preference change never plays silently out of sync.
                        self.enter_audio_unavailable(
                            format!("could not rebuild the audio player: {}", error.message()),
                            PlayerFailure::Ordinary,
                        );
                        return true;
                    }
                };

                let was_playing = self.state.playing;
                self.detach_player();
                self.generation = self.generation.wrapping_add(1);
                let generation = self.generation;
                self.install_playback_handles(handles, generation, was_playing, true, player_sender);
                true
            }
        }
    }

    /// Releases `auth_running` when the active attempt's completion arrives stale, arming a retry if none is set.
    fn abandon_cached_authentication(&mut self, attempt: u64) {
        if !self.auth_running || self.auth_generation != attempt {
            return;
        }
        self.auth_running = false;
        if self.next_reconnect.is_none() {
            self.reconnect_backoff = RECONNECT_BACKOFF_MIN;
            self.next_reconnect = Some(Instant::now() + self.reconnect_backoff);
        }
    }

    fn player_rebuild_is_current(&self, generation: u64, normalisation: bool) -> bool {
        self.state.ready
            && generation == self.generation
            && self.normalisation.load(Ordering::Acquire) == normalisation
    }

    fn forward_player_events(
        &mut self,
        mut events: librespot_playback::player::PlayerEventChannel,
        generation: u64,
        player_sender: mpsc::UnboundedSender<PlayerSignal>,
    ) {
        self.player_generation = Some(generation);
        self.player_event_tasks.retain(|task| !task.is_finished());
        if self.player_event_tasks.len() == 32 {
            if let Some(task) = self.player_event_tasks.pop_front() { task.abort(); }
        }
        self.player_event_tasks.push_back(tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if player_sender
                    .send(PlayerSignal::Event { generation, event })
                    .is_err()
                {
                    return;
                }
            }
            let _ = player_sender.send(PlayerSignal::Closed { generation });
        }));
    }

    fn prune_recent_times(times: &mut VecDeque<Instant>, now: Instant, window: Duration) {
        loop {
            let expired = match times.front() {
                Some(when) => now
                    .checked_duration_since(*when)
                    .is_some_and(|elapsed| elapsed > window),
                None => false,
            };
            if !expired {
                break;
            }
            times.pop_front();
        }
    }

    fn note_track_change(&mut self, now: Instant) {
        Self::prune_recent_times(
            &mut self.recent_track_changes,
            now,
            TRACK_CHANGE_BURST_WINDOW,
        );
        self.recent_track_changes.push_back(now);
    }

    fn record_unavailable(&mut self, now: Instant) -> UnavailableBurst {
        Self::prune_recent_times(
            &mut self.recent_track_changes,
            now,
            TRACK_CHANGE_BURST_WINDOW,
        );
        Self::prune_recent_times(&mut self.recent_unavailable, now, UNAVAILABLE_BURST_WINDOW);
        let clustered = self.recent_unavailable.len() >= 1
            || self.recent_track_changes.len() >= TRACK_CHANGE_BURST_MINIMUM;
        self.recent_unavailable.push_back(now);
        UnavailableBurst {
            clustered,
            consecutive: self.recent_unavailable.len(),
        }
    }

    /// Cleared only on real decoded audio (`AudioSignal::Output`), never on `PlayerEvent::Playing`.
    fn clear_unavailable_burst(&mut self) {
        self.recent_unavailable.clear();
    }

    /// Separates real EOF from mid-stream decoder collapse using decoded-audio proof and compiled remainder.
    fn end_of_track_is_genuine(&mut self) -> bool {
        if !self.current_load_produced_audio {
            return false;
        }
        if self.current_loop().is_some() {
            return true;
        }
        self.tick_position();
        let timeline = self.current_timeline();
        let played_ms = timeline.source_to_compiled(self.state.position_ms);
        timeline.compiled_duration_ms().saturating_sub(played_ms) <= ABNORMAL_END_REMAINDER_MS
    }

    fn is_stale_preview_restore(&self, only_if_preview: bool, preview_lease_id: u64) -> bool {
        only_if_preview
            && (!self.preview_mode
                || preview_lease_id == 0
                || self.preview_lease_id != preview_lease_id)
    }

    pub async fn process_command(
        &mut self,
        command: EngineCommand,
        auth_sender: &mpsc::UnboundedSender<AuthSignal>,
    ) -> Result<bool, String> {
        if let EngineCommand::SetSpotifyListeningEnabled { enabled } = &command {
            return Ok(self.set_spotify_listening_enabled(*enabled));
        }
        if let EngineCommand::SetFreshnessShuffle { enabled } = &command {
            return Ok(self.set_freshness_shuffle(*enabled));
        }
        if matches!(&command, EngineCommand::ClearAudioCache) {
            return self.clear_audio_cache().await;
        }
        if matches!(&command, EngineCommand::Status) {
            if self.state.auth_state == AuthState::Error {
                self.start_authentication(auth_sender.clone());
            }
            return Ok(true);
        }
        if matches!(&command, EngineCommand::Login) {
            return self.login(auth_sender);
        }
        if matches!(&command, EngineCommand::Logout) {
            return self.logout();
        }
        if let EngineCommand::SetNormalisation { enabled } = command {
            return Ok(self.set_normalisation(enabled, auth_sender));
        }
        if let EngineCommand::SetOutputDevice { device } = command {
            return Ok(self.set_output_device(device, auth_sender));
        }
        if let EngineCommand::RestoreQueue {
            only_if_preview,
            preview_lease_id,
            ..
        } = &command
        {
            if self.is_stale_preview_restore(*only_if_preview, *preview_lease_id) {
                return Ok(false);
            }
        }
        if let EngineCommand::PlayExistingQueueRow { expected_revision, .. } = &command {
            if *expected_revision != self.rows_revision {
                return Ok(false);
            }
        }
        if let EngineCommand::JumpPlaylistRow { context, .. } = &command {
            if !automatic_playlist_id(context).is_some_and(|id| self.is_active_playlist(id)) {
                return Ok(false);
            }
        }
        if !self.runs_without_output_device(&command) && !self.runs_during_reconnect(&command) {
            self.ensure_ready()?;
        }
        match command {
            EngineCommand::Status
            | EngineCommand::ClearAudioCache
            | EngineCommand::Login
            | EngineCommand::Logout
            | EngineCommand::SetNormalisation { .. }
            | EngineCommand::SetOutputDevice { .. }
            | EngineCommand::SetSpotifyListeningEnabled { .. }
            | EngineCommand::SetFreshnessShuffle { .. } => unreachable!(),
            EngineCommand::PlayExistingQueueRow {
                index,
                local,
                start_playing,
                automatic_start,
                ..
            } => {
                if !local {
                    self.restore_resolved_queue(None, index, 0, false, automatic_start, false, None)
                } else {
                    match self.queue_kind {
                        QueueKind::Playlist(_) if !automatic_start => self.play_queue_index_mode(index, start_playing),
                        QueueKind::Playlist(_) | QueueKind::ExhaustedPlaylist => Ok(false),
                        _ => self.play_resolved_queue(
                            None, index, 0, automatic_start,
                            if start_playing { QueueStartAudio::Play } else { QueueStartAudio::StageOnly },
                            QueueStart::Generic,
                        ),
                    }
                }
            }
            EngineCommand::PlayQueue {
                queue,
                index,
                position_ms,
                context,
                automatic_start,
                start_paused,
            } => self.play_queue_with_automatic_start(
                queue,
                index,
                position_ms,
                context,
                automatic_start,
                !start_paused,
            ),
            EngineCommand::PlayPlaylistQueue {
                queue,
                index,
                context,
                automatic_start,
                force_shuffle,
                occurrences,
                start_playing,
            } => self.play_playlist_queue(
                queue, index, context, automatic_start, force_shuffle, occurrences, start_playing,
            ),
            EngineCommand::JumpPlaylistRow { context, track, occurrence, start_playing } =>
                self.jump_playlist_row(&context, track, occurrence, start_playing),
            EngineCommand::PlayOnlyTrack { track, context, start_playing } =>
                self.play_only_track_mode(track, &context, start_playing),
            EngineCommand::ResumePlaylistQueue { playlist_id, members, start_playing } =>
                self.resume_playlist_queue_mode(&playlist_id, members.as_deref(), start_playing).await,
            EngineCommand::RestoreQueue {
                queue,
                index,
                position_ms,
                context,
                preview_lease_id,
                only_if_preview,
                resume_playing,
                automatic_start,
            } => self.restore_queue(
                queue,
                index,
                position_ms,
                context,
                preview_lease_id,
                only_if_preview,
                resume_playing,
                automatic_start,
            ),
            EngineCommand::RestorePlayback { mut queue, index, position_ms, navigation } => {
                self.resolve_queue_edits(&mut queue);
                self.restore_resolved_queue(Some(queue), index, position_ms, false, false, false, navigation)
            }
            EngineCommand::SelectPausedQueueRow { index } => {
                if self.state.playing {
                    return Err("queue selection requires paused local playback".into());
                }
                self.play_queue_index_mode(index, false)
            }
            EngineCommand::PreviewTrackEdit {
                track,
                cuts,
                loop_range,
                position_ms,
                preview_lease_id,
            } => self.preview_track_edit(track, cuts, loop_range, position_ms, preview_lease_id),
            EngineCommand::PlayQueueIndex { index } => self.play_queue_index(index),
            EngineCommand::SetQueueCursor { index, position_ms, preserve_playlist } => {
                self.set_queue_cursor_mode(index, position_ms, preserve_playlist)
            }
            EngineCommand::Play => self.play(),
            EngineCommand::Pause => self.pause(),
            EngineCommand::Next => {
                self.spotify_listening.navigation(false);
                self.advance_with_current_skip(false, false, true)
            }
            EngineCommand::Previous => {
                self.spotify_listening.navigation(true);
                self.previous()
            }
            EngineCommand::Seek { position_ms } => self.seek_transport(position_ms),
            EngineCommand::SetVolume { percent } => self.set_volume(percent),
            EngineCommand::SetShuffle { enabled } => self.set_shuffle(enabled),
            EngineCommand::SetRepeat { mode } => self.set_repeat(mode),
            EngineCommand::SetPlaybackSpeed { speed } => self.set_playback_speed(speed),
            EngineCommand::SetPlaybackSpeeds { track_speed, episode_speed } => {
                self.set_playback_speeds(PlaybackSpeeds { track: track_speed, episode: episode_speed })
            }
            EngineCommand::AddQueue { track, context } => self.add_queue_batch(vec![track], context, false),
            EngineCommand::AddQueueBatch { tracks, context, background } => {
                self.add_queue_batch(tracks, context, background)
            }
            EngineCommand::PlayNext { track, context } => self.play_next_batch(vec![track], context),
            EngineCommand::PlayNextBatch { tracks, context } => self.play_next_batch(tracks, context),
            EngineCommand::RemoveQueue { index } => self.remove_queue(index),
            EngineCommand::RemoveQueueBatch { indices } => self.remove_queue_batch(indices),
            EngineCommand::MoveQueue { from, to } => self.move_queue(from, to),
            EngineCommand::MoveUpcoming { from, to, target_priority } => {
                self.move_upcoming(from, to, target_priority)
            }
            EngineCommand::ClearUpcoming { priority_only } => self.clear_upcoming(priority_only),
        }
    }

    fn auth_unavailable_message(&self, ready_fallback: &str) -> String {
        match self.state.auth_state {
            AuthState::Authenticating => "Spotify authentication is still in progress".to_owned(),
            AuthState::NeedsLogin => {
                "Spotify login is required; use the Log in button in Settings".to_owned()
            }
            AuthState::Error => self
                .state
                .error
                .clone()
                .unwrap_or_else(|| "Spotify authentication failed".to_owned()),
            AuthState::Ready => ready_fallback.to_owned(),
        }
    }

    fn player_unavailable_message(&self) -> String {
        self.audio_unavailable.as_ref().map_or_else(
            || "the local audio player is unavailable".to_owned(),
            |unavailable| unavailable.message.clone(),
        )
    }

    /// Owned clone of the live session for off-loop browse/edit tasks (does not require a player).
    pub fn browse_session_clone(&self) -> Result<librespot_core::Session, String> {
        self.session
            .clone()
            .ok_or_else(|| self.auth_unavailable_message("the Spotify session is unavailable"))
    }

    pub fn set_cache_sender(&mut self, sender: mpsc::UnboundedSender<CacheSignal>) {
        self.cache_sender = Some(sender);
    }

    async fn clear_audio_cache(&mut self) -> Result<bool, String> {
        librespot_audio::advance_cache_epoch();
        self.cancel_cache_evictions();
        self.finalize_listening(false);
        self.tick_position();
        crate::audio::pause_output();
        self.invalidate_audio_signals();
        self.state.playing = false;
        self.reset_load_state(self.state.current_index.is_some());
        if let Some(player) = &self.player {
            if let Err(error) = player.stop_and_wait().await {
                let error = format!("could not stop audio before clearing cache: {error}");
                self.state.error = Some(error.clone());
                self.emit_state()?;
                return Err(error);
            }
        }
        let cache = self.cache.clone();
        let cleared = tokio::task::spawn_blocking(move || librespot_audio::clear_cached_audio(&cache))
            .await.map_err(|error| format!("audio cache clear worker failed: {error}"))
            .and_then(|result| result.map_err(|error| format!("could not clear audio cache: {error}")));
        if let Err(error) = cleared {
            self.revalidate_cache_marks();
            self.state.error = Some(error.clone());
            self.emit_state()?;
            return Err(error);
        }
        self.save_playlist_checkpoint(false);
        self.leave_preview_mode();
        self.clear_queue_state();
        self.cached_marks.clear();
        self.uncached_marks.clear();
        self.positive_cache_ids.clear();
        self.selected_cache_files.clear();
        self.invalidated_cache_ids.clear();
        crate::cache_index::clear();
        crate::cache_index::save_if_dirty();
        self.loaded_track_id = None;
        self.reset_load_state(false);
        self.clear_error();
        Ok(true)
    }

    /// Publishes audio-cache badge deltas on cache commits or single-file removals without republishing queue rows.
    pub fn on_audio_cache_event(&mut self, event: librespot_audio::AudioCacheEvent) -> bool {
        let (track_uri, file_id, downloaded, epoch) = match event {
            librespot_audio::AudioCacheEvent::Stored { track_uri, file_id, downloaded, epoch } =>
                (track_uri, file_id, downloaded, epoch),
            librespot_audio::AudioCacheEvent::Removed { track_uri, file_id, epoch } => {
                if epoch != librespot_audio::cache_epoch() { return false; }
                return self.on_audio_file_removed(track_uri, file_id);
            }
        };
        if epoch != librespot_audio::cache_epoch() || !matches!(track_uri, SpotifyUri::Track { .. }) {
            return false;
        }
        let Ok(id) = track_uri.to_id() else { return false; };
        bound_cache_map(&mut self.selected_cache_files, &id);
        self.selected_cache_files.insert(id.clone(), file_id);
        crate::browse::remember_cached_file(&id, file_id);
        if self.invalidated_cache_ids.contains(&id)
            || !crate::cache_index::on_disk(&self.cache, file_id)
        {
            return false;
        }
        crate::cache_index::record(&id, file_id);
        bound_cache_set(&mut self.positive_cache_ids, &id);
        let already_positive = !self.positive_cache_ids.insert(id.clone());
        let held_mark = self.cached_marks.contains(&id);
        let mut known = held_mark || already_positive;
        let mut changed = downloaded;
        for track in &mut self.state.queue {
            if track.id == id && track.uri.starts_with("spotify:track:") {
                known |= track.cached;
                if !track.cached {
                    changed = true;
                    track.cached = true;
                    self.cached_queue_arc = None;
                }
            }
        }
        self.uncached_marks.retain(|held| {
            if held == &id {
                changed = true;
                false
            } else {
                true
            }
        });
        if known && !changed {
            return false;
        }
        if !held_mark {
            self.cached_marks.push(id);
        }
        true
    }

    /// Re-checks on disk only the positive tracks whose known files include the removed `file_id`.
    fn on_audio_file_removed(&mut self, track_uri: Option<SpotifyUri>, file_id: librespot_core::FileId) -> bool {
        crate::cache_index::forget_file(file_id);
        if let Some(id) = track_uri.filter(|uri| matches!(uri, SpotifyUri::Track { .. }))
            .and_then(|uri| uri.to_id().ok())
        {
            crate::browse::remember_cached_file(&id, file_id);
        }
        let mut owners = {
            let queue = self.state.queue.iter()
                .filter(|track| track.cached && track.uri.starts_with("spotify:track:"))
                .map(|track| &track.id);
            crate::browse::ids_holding_file(
                self.positive_cache_ids.iter().chain(&self.cached_marks).chain(queue), file_id,
            )
        };
        owners.extend(self.selected_cache_files.iter()
            .filter(|(id, held)| **held == file_id && self.holds_cache_mark(id))
            .map(|(id, _)| id.clone()));
        owners.sort_unstable();
        owners.dedup();
        let missing = crate::browse::missing_cached_track_ids(&owners, &self.cache);
        for id in &missing {
            self.remove_cache_mark(id);
        }
        !missing.is_empty()
    }

    fn holds_cache_mark(&self, id: &str) -> bool {
        self.positive_cache_ids.contains(id)
            || self.cached_marks.iter().any(|held| held == id)
            || self.state.queue.iter().any(|track| track.id == id && track.cached)
    }

    fn revalidate_cache_marks(&mut self) -> bool {
        for id in &self.cached_marks {
            if !self.positive_cache_ids.contains(id) {
                self.positive_cache_ids.insert(id.clone());
            }
        }
        for track in &self.state.queue {
            if track.cached
                && track.uri.starts_with("spotify:track:")
                && !self.positive_cache_ids.contains(&track.id)
            {
                self.positive_cache_ids.insert(track.id.clone());
            }
        }
        trim_cache_set(&mut self.positive_cache_ids);
        let ids: Vec<String> = self.positive_cache_ids.iter().cloned().collect();
        let missing = crate::browse::missing_cached_track_ids(&ids, &self.cache);
        for id in &missing {
            self.remove_cache_mark(id);
        }
        !missing.is_empty()
    }

    fn invalidate_cache_mark(&mut self, id: &str) {
        bound_cache_set(&mut self.invalidated_cache_ids, id);
        self.invalidated_cache_ids.insert(id.to_owned());
        self.remove_cache_mark(id);
    }

    fn remove_cache_mark(&mut self, id: &str) {
        self.positive_cache_ids.remove(id);
        self.cached_marks.retain(|held| held != id);
        for track in &mut self.state.queue {
            if track.id == id && track.cached {
                track.cached = false;
                self.cached_queue_arc = None;
            }
        }
        if !self.uncached_marks.iter().any(|held| held == id) {
            self.uncached_marks.push(id.to_owned());
        }
    }

    /// Cancels an in-flight cache eviction lease before a new load writes the same track.
    fn prepare_cache_reload(&self, uri: &SpotifyUri) {
        if let Ok(id) = uri.to_id() {
            if let Some(lease) = self.cache_evictions.get(&id) {
                *lease.lock() = false;
            }
        }
    }

    fn cancel_cache_evictions(&mut self) {
        for (_, lease) in self.cache_evictions.drain() { *lease.lock() = false; }
    }

    pub fn on_cache_signal(&mut self, signal: CacheSignal) -> bool {
        let matching = self.cache_evictions.get(&signal.id)
            .is_some_and(|lease| Arc::ptr_eq(lease, &signal.lease));
        if !matching { return false; }
        self.cache_evictions.remove(&signal.id);
        if signal.generation != self.generation || !*signal.lease.lock() { return false; }
        self.invalidate_cache_mark(&signal.id);
        self.revalidate_cache_marks();
        true
    }

    fn cache_eviction_files(&self, id: &str) -> Vec<librespot_core::FileId> {
        let mut files = crate::browse::cached_file_ids(id);
        if let Some(file_id) = self.selected_cache_files.get(id) {
            if !files.contains(file_id) { files.push(*file_id); }
        }
        files
    }

    fn evict_track_audio_cache(&mut self, track_uri: SpotifyUri) {
        if !matches!(track_uri, SpotifyUri::Track { .. }) { return; }
        let Ok(id) = track_uri.to_id() else { return; };
        self.invalidate_cache_mark(&id);
        let (Some(session), Some(sender)) = (self.session.clone(), self.cache_sender.clone()) else { return; };
        let Some(cache) = session.cache().cloned() else { return; };
        let lease = Arc::new(Mutex::new(true));
        if let Some(previous) = self.cache_evictions.insert(id.clone(), Arc::clone(&lease)) {
            *previous.lock() = false;
        }
        let generation = self.generation;
        let mut files = self.cache_eviction_files(&id);
        tokio::spawn(async move {
            if let Ok(track) = librespot_metadata::Track::get(&session, &track_uri).await {
                for file_id in track.files.values() {
                    if !files.contains(file_id) { files.push(*file_id); }
                }
            }
            if !session.is_invalid() {
                remove_leased_cache_files(&cache, &files, &lease);
            }
            let _ = sender.send(CacheSignal { id, generation, lease });
        });
    }

    pub fn on_player_signal(&mut self, signal: PlayerSignal) -> bool {
        match signal {
            PlayerSignal::Event {
                generation,
                event: PlayerEvent::SelectedAudio { play_request_id, track_id, resolved_track_id, file_id, format },
            } => {
                // Accepted across generations because retired loads can still own heard PCM.
                if let Ok(requested) = track_id.to_uri() {
                    self.spotify_listening.selected(LoadId { generation, request: play_request_id },
                        &requested, resolved_track_id, file_id, format);
                }
                false
            }
            PlayerSignal::Event { generation, event } if self.player_generation == Some(generation) => {
                self.on_player_event(event)
            }
            PlayerSignal::Closed { generation } if self.player_generation == Some(generation) => {
                if self.state.ready {
                    self.finalize_listening(false);
                    audio::set_listening_counter(self.audio_revision, None);
                    self.state.playing = false;
                    if self
                        .session
                        .as_ref()
                        .is_some_and(|session| !session.is_invalid())
                    {
                        self.enter_audio_unavailable(
                            "Playback stopped unexpectedly; restarting audio player.".to_owned(),
                            PlayerFailure::Ordinary,
                        );
                    } else {
                        self.stop_playback_handles();
                        self.generation = self.generation.wrapping_add(1);
                        self.state.ready = false;
                        self.state.auth_state = AuthState::Authenticating;
                        self.state.error = Some(
                            "Playback stopped unexpectedly; reconnecting to Spotify.".to_owned(),
                        );
                        self.awaiting_transport_retry = true;
                        self.reconnect_backoff = RECONNECT_BACKOFF_MIN;
                        self.next_reconnect = Some(Instant::now() + self.reconnect_backoff);
                    }
                    true
                } else {
                    false
                }
            }
            PlayerSignal::Event { .. } | PlayerSignal::Closed { .. } => false,
        }
    }

    pub fn on_audio_signal(&mut self, signal: AudioSignal) -> bool {
        if self.pending_load_at.is_some() {
            return false; // No audio signal can belong to a decoder we haven't dispatched yet.
        }
        match signal {
            AudioSignal::OutputReady { revision } => {
                if revision == self.audio_revision && self.player.is_some() {
                    self.audio_probe_backoff = AUDIO_PROBE_BACKOFF_MIN;
                }
                false
            }
            AudioSignal::OutputFailed { revision, blocked } => {
                if revision != self.audio_revision || self.player.is_none() {
                    return false;
                }
                self.enter_audio_unavailable(audio_stalled_message(),
                    if blocked { PlayerFailure::Blocked } else { PlayerFailure::Ordinary });
                true
            }
            AudioSignal::SpeedBoundary { speed, revision, at } => {
                if revision != self.audio_revision {
                    return false;
                }
                if let Some(position) = self.audible_position() {
                    self.update_position(position);
                } else {
                    self.tick_position_at(at);
                    self.position_anchor = Some((self.state.position_ms, at));
                }
                let reported = self.audible_speed.unwrap_or(self.state.playback_speed());
                self.audible_speed = Some(speed);
                reported != speed
            }
            AudioSignal::Output { revision } => {
                if revision != self.audio_revision || self.current_load_produced_audio {
                    return false;
                }
                self.current_load_produced_audio = true;
                self.session_decoded_audio = true;
                self.session_refused_key_tracks.clear();
                if let Some(hold) = self.key_hold.take() {
                    let track = self.state.current_uri().unwrap_or("<no current row>");
                    eprintln!(
                        "transport: audio key track={track} reason={} retry={}/{} outcome=recovered (decoded audio)",
                        hold.failure, self.key_retries, KEY_RETRY_LIMIT,
                    );
                }
                if let Some(id) = self.loaded_track_id.clone() {
                    if self.invalidated_cache_ids.remove(&id) {
                        for track in &mut self.state.queue {
                            if track.id == id && track.cached {
                                track.cached = false;
                                self.cached_queue_arc = None;
                            }
                        }
                    }
                    self.mark_cached_tracks(None);
                }
                self.update_position(self.state.position_ms);
                true
            }
            // Deliberately not gated on `playing`: the boundary must jump to re-arm the pipeline.
            AudioSignal::LoopBoundary {
                position_ms,
                revision,
            } => {
                if revision != self.audio_revision {
                    return false;
                }
                let Some(loop_range) = self.current_loop() else {
                    return false;
                };
                if loop_range.start_ms != position_ms || self.loop_pass >= loop_range.play_count {
                    return false;
                }
                self.loop_pass += 1;
                self.loop_jump_pending = true;
                let result = if self.loop_decoder_eof {
                    let start_playing = self.state.playing;
                    self.update_position(position_ms);
                    self.load_current_at_loop_pass(start_playing)
                } else {
                    self.seek_source_at_loop_pass(position_ms).map(|_| ())
                };
                if let Err(error) = result {
                    self.state.playing = false;
                    self.state.error = Some(error);
                }
                true
            }
            AudioSignal::OutputStalled { revision } => {
                if revision != self.audio_revision || self.player.is_none() {
                    return false;
                }
                self.enter_audio_unavailable(audio_stalled_message(), PlayerFailure::Ordinary);
                true
            }
            AudioSignal::DecodeFailed { revision } => {
                if revision != self.audio_revision {
                    return false;
                }
                let Some(track_id) = self.state.current_index
                    .and_then(|index| self.state.queue.get(index))
                    .and_then(|track| SpotifyUri::from_uri(&track.uri).ok())
                else {
                    return false;
                };
                eprintln!(
                    "transport: {track_id} produced audio the sink cannot play; treating it as a failed load"
                );
                self.fail_current_load(track_id)
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.save_playlist_checkpoint(false);
        self.commit_preview_playlist();
        self.cancel_oauth_listener();
        self.auth_running = false;
        self.generation = self.generation.wrapping_add(1);
        self.shutdown_playback();
        self.flush_pending_volume();
        crate::cache_index::save_if_dirty_sync();
        self.state.ready = false;
        self.state.playing = false;
    }

    fn resolve_queue_edits(&self, queue: &mut [TrackRef]) {
        Self::resolve_row_edits(&self.track_edits, queue);
    }

    fn resolve_row_edits(edits: &TrackEditStore, queue: &mut [TrackRef]) {
        for track in queue {
            if track.uri.starts_with("spotify:episode:") {
                track.cached = false;
            }
            track.effective_edit = Self::resolved_track_edit(edits, track);
        }
    }

    fn resolved_track_edit(edits: &TrackEditStore, track: &TrackRef) -> Option<TrackEdit> {
        track.uri.starts_with("spotify:track:")
            .then(|| edits.resolve(&track.id, track.duration_ms, &track.context))
            .flatten()
    }

    // Apply edits at a real track start, not while the incumbent's DSP still
    // uses its original timeline. Keeping rows and shuffle indices intact is
    // important for jumps and for gapless automatic advance.
    fn refresh_current_playlist_edit(&mut self) {
        if !matches!(self.queue_kind, QueueKind::Playlist(_)) { return; }
        let Some(index) = self.state.current_index else { return; };
        let row = &mut self.state.queue[index];
        let edit = Self::resolved_track_edit(&self.track_edits, row);
        if edit != row.effective_edit {
            row.effective_edit = edit;
            self.rows_changed();
        }
    }

    /// Derived live from `track_edits` so exclusion toggles take effect immediately (bypassed in preview).
    fn automatic_track_eligible(&self, index: usize) -> bool {
        self.state.queue.get(index).is_some_and(|track| {
            if self.preview_mode {
                !track.unavailable
            } else {
                automatic_track_eligible(&self.track_edits, track)
            }
        })
    }

    fn configure_current_audio(&mut self, position_ms: u32, loop_pass: Option<u32>) {
        self.audio_start_position_ms = position_ms;
        self.audible_speed = None;
        let edit = self
            .state
            .current_index
            .and_then(|index| self.state.queue.get(index))
            .and_then(|track| track.effective_edit.clone());
        let speed = self.state.playback_speed();
        self.audio_revision = match loop_pass {
            Some(pass) => crate::audio::configure_customization_at_loop_pass(
                edit, speed, position_ms, pass,
            ),
            None => crate::audio::configure_customization_after_natural_boundary(
                edit, speed, position_ms,
            ),
        };
        self.bind_spotify_audio();
    }

    fn current_loop(&self) -> Option<LoopRange> {
        self.state
            .current_index
            .and_then(|index| self.state.queue.get(index))
            .and_then(|track| track.effective_edit.as_ref())
            .and_then(|edit| edit.loop_range)
    }

    fn invalidate_audio_signals(&mut self) {
        self.audio_revision = self.audio_revision.wrapping_add(1);
    }

    fn loop_pass_for_position(&self, position_ms: u32) -> u32 {
        self.current_loop()
            .filter(|loop_range| position_ms >= loop_range.end_ms)
            .map_or(1, |loop_range| loop_range.play_count.max(1))
    }

    fn reset_loop_pass_for_position(&mut self, position_ms: u32) {
        self.loop_pass = self.loop_pass_for_position(position_ms);
    }

    /// Preserves an active loop pass across speed rebuilds while clamping positions at/past loop end.
    fn preserve_loop_pass_for_position(&mut self, position_ms: u32) {
        if self
            .current_loop()
            .is_some_and(|loop_range| position_ms >= loop_range.end_ms)
        {
            self.reset_loop_pass_for_position(position_ms);
        } else {
            self.loop_pass = self.loop_pass.max(1);
        }
    }

    fn ensure_ready(&self) -> Result<(), String> {
        if !self.state.ready {
            return Err(self.auth_unavailable_message("the local audio player is unavailable"));
        }
        if self.player.is_some() {
            return Ok(());
        }
        Err(self.player_unavailable_message())
    }

    fn player(&self) -> Result<&Arc<Player>, String> {
        self.player
            .as_ref()
            .ok_or_else(|| self.player_unavailable_message())
    }

    fn finalize_listening(&mut self, completed: bool) {
        self.spotify_listening.finish(completed);
        if self.preview_mode || self.history_owner != HistoryOwner::Builtin {
            return;
        }
        let _ = self.listening_history.finalize(completed);
        self.history_owner = HistoryOwner::None;
    }

    fn finalize_all_listening(&mut self, completed: bool) {
        self.spotify_listening.finish(completed);
        if self.preview_mode {
            return;
        }
        let _ = self.listening_history.finalize(completed);
        self.history_owner = HistoryOwner::None;
    }

    fn pause_listening(&mut self) {
        if !self.preview_mode && self.history_owner == HistoryOwner::Builtin {
            self.listening_history.pause();
        }
    }

    fn start_listening(&mut self, track: &TrackRef) {
        if self.preview_mode {
            return;
        }
        if self.history_owner == HistoryOwner::External {
            let _ = self.listening_history.finalize(false);
        }
        self.history_owner = HistoryOwner::Builtin;
        self.listening_history.start_or_resume(track);
    }

    fn enter_preview_mode(&mut self) {
        if !self.preview_mode {
            self.finalize_listening(false);
        }
        self.preview_mode = true;
    }

    fn leave_preview_mode(&mut self) {
        self.commit_preview_playlist();
        self.preview_mode = false;
        self.preview_lease_id = 0;
        self.finalize_listening(false);
    }

    fn apply_preview_mode(&mut self, lease: Option<u64>) {
        if let Some(lease) = lease {
            self.preview_lease_id = lease;
            self.enter_preview_mode();
        } else {
            self.leave_preview_mode();
        }
    }

    fn validate_queue(queue: &[TrackRef], index: usize) -> Result<(), String> {
        if queue.is_empty() {
            return (index == 0)
                .then_some(())
                .ok_or_else(|| "index must be zero for an empty queue".to_owned());
        }
        if index >= queue.len() {
            return Err(format!("queue index {index} is out of range"));
        }
        for track in queue {
            let uri = parse_track_uri(track)?;
            if let Some(edit) = &track.effective_edit {
                if !matches!(uri, SpotifyUri::Track { .. }) {
                    return Err("podcast episodes cannot have song edits".to_owned());
                }
                validate_definition(&track.id, track.duration_ms, &edit.cuts, edit.loop_range)?;
            }
        }
        Ok(())
    }

    fn install_empty_or_unavailable_queue(&mut self, queue: Option<Vec<TrackRef>>) -> Result<bool, String> {
        self.finalize_listening(false);
        crate::audio::pause_output();
        if let Some(player) = &self.player {
            player.stop();
        } else if !(self.auth_running || self.awaiting_transport_retry) {
            self.player()?;
        }
        self.invalidate_audio_signals();
        if queue.is_none() { self.order_changed(); }
        self.install_rows(queue);
        self.state.current_index = None;
        self.state.position_ms = 0;
        self.state.duration_ms = 0;
        self.state.playing = false;
        self.history.clear();
        self.shuffle_pool.clear();
        self.priority_queue.clear();
        self.priority_rows.clear();
        self.context_anchor = None;
        self.reset_load_state(false);
        self.clear_error();
        self.loop_pass = 1;
        self.recent_track_changes.clear();
        self.recent_unavailable.clear();
        Ok(true)
    }

    #[cfg(test)]
    fn play_queue(
        &mut self,
        queue: Vec<TrackRef>,
        index: usize,
        position_ms: u32,
        context: String,
    ) -> Result<bool, String> {
        self.play_queue_with_automatic_start(queue, index, position_ms, context, false, true)
    }

    fn play_queue_with_automatic_start(
        &mut self,
        mut queue: Vec<TrackRef>,
        index: usize,
        position_ms: u32,
        context: String,
        automatic_start: bool,
        start_playing: bool,
    ) -> Result<bool, String> {
        fill_queue_context(&mut queue, &context);
        self.resolve_queue_edits(&mut queue);
        self.play_resolved_queue(
            Some(queue),
            index,
            position_ms,
            automatic_start,
            if start_playing { QueueStartAudio::Play } else { QueueStartAudio::LoadPaused },
            QueueStart::Generic,
        )
    }

    fn play_playlist_queue(
        &mut self,
        mut queue: Vec<TrackRef>,
        index: usize,
        context: String,
        automatic_start: bool,
        force_shuffle: bool,
        occurrences: Option<Vec<usize>>,
        start_playing: bool,
    ) -> Result<bool, String> {
        let context = context.trim();
        let id = automatic_playlist_id(context).ok_or("expected a playlist queue context")?;
        if !self.presentation && self.playlist_checkpoints.account().is_none() {
            return Err("a playlist run requires an authenticated Spotify account".to_owned());
        }
        fill_queue_context(&mut queue, context);
        self.resolve_queue_edits(&mut queue);
        let origins = PlaylistOrigins::new(id.to_owned(), context, &queue, occurrences.as_deref())?;
        self.play_resolved_queue(
            Some(queue), index, 0, automatic_start || force_shuffle,
            if start_playing { QueueStartAudio::Play } else { QueueStartAudio::StageOnly },
            QueueStart::Playlist { origins, force_shuffle },
        )
    }

    fn jump_playlist_row(
        &mut self,
        context: &str,
        track: TrackRef,
        occurrence: usize,
        start_playing: bool,
    ) -> Result<bool, String> {
        let QueueKind::Playlist(origins) = &self.queue_kind else { return Ok(false); };
        if automatic_playlist_id(context) != Some(origins.id.as_str()) {
            return Ok(false);
        }
        match origins.find(&self.state.queue, &track, occurrence) {
            Some(index) => self.play_queue_index_mode(index, start_playing),
            None => self.play_only_track_mode(track, context, start_playing),
        }
    }

    #[cfg(test)]
    fn play_only_track(&mut self, track: TrackRef, context: &str) -> Result<bool, String> {
        self.play_only_track_mode(track, context, true)
    }

    fn play_only_track_mode(&mut self, mut track: TrackRef, context: &str, start_playing: bool) -> Result<bool, String> {
        playable_track_uri(&track)?;
        if !context.trim().is_empty() {
            track.context = context.trim().to_owned();
        }
        let mut rows = vec![track];
        self.resolve_queue_edits(&mut rows);
        self.play_resolved_queue(
            Some(rows), 0, 0, false,
            if start_playing { QueueStartAudio::Play } else { QueueStartAudio::StageOnly },
            QueueStart::OnlyTrack,
        )
    }

    #[cfg(test)]
    async fn resume_playlist_queue(
        &mut self,
        playlist_id: &str,
        members: Option<&[(String, Option<i64>)]>,
    ) -> Result<bool, String> {
        self.resume_playlist_queue_mode(playlist_id, members, true).await
    }

    async fn resume_playlist_queue_mode(
        &mut self,
        playlist_id: &str,
        members: Option<&[(String, Option<i64>)]>,
        start_playing: bool,
    ) -> Result<bool, String> {
        if self.is_active_playlist(playlist_id) {
            return Ok(false);
        }
        let preview = self.preview_playlist().filter(|run| run.origins.id == playlist_id).cloned();
        let saved = match preview.as_ref() {
            Some(run) => Arc::clone(run),
            None => match self.playlist_checkpoints.load_entry(playlist_id).await {
                Some(run) => run,
                None => return Ok(false),
            },
        };
        let edits = &self.track_edits;
        let playable = |row: &TrackRef| automatic_track_eligible(edits, row);
        let run = saved.resolve(members, false, |rows| {
            for row in rows.iter_mut() { row.cached = false; }
            Self::resolve_row_edits(edits, rows);
        }, playable, &mut self.random_state);
        if preview.is_some() {
            self.preview_queue = None;
        }
        let Some(run) = run else {
            self.playlist_checkpoints.remove(playlist_id);
            return Ok(false);
        };
        playable_track_uri(&run.rows[run.current])?;
        self.install_playlist_continuation(run, start_playing)
    }

    fn install_playlist_continuation(&mut self, run: ResolvedRun, start_playing: bool) -> Result<bool, String> {
        self.prepare_queue_replacement(false);
        self.leave_preview_mode();
        self.install_rows(Some(run.rows));
        self.queue_kind = QueueKind::Playlist(Arc::new(run.origins));
        self.state.shuffle = run.shuffle;
        self.state.repeat = run.repeat;
        self.state.current_index = Some(run.current);
        self.state.duration_ms = self.state.queue[run.current].duration_ms;
        self.update_position(run.position_ms);
        self.loop_pass = run.loop_pass;
        self.shuffle_pool = run.shuffle_pool;
        self.history = run.history;
        self.priority_queue = run.priority_queue;
        self.priority_rows = run.priority_rows.into_iter().collect();
        self.context_anchor = run.context_anchor;
        self.clear_error();
        if start_playing {
            self.request_current_load_at_loop_pass(true)?;
        } else {
            if let Some(player) = &self.player {
                player.stop();
            }
            self.invalidate_audio_signals();
            self.reset_load_state(true);
            self.state.playing = false;
        }
        Ok(true)
    }

    fn preview_track_edit(
        &mut self,
        track: TrackRef,
        cuts: Vec<TimeRange>,
        loop_range: Option<LoopRange>,
        position_ms: u32,
        preview_lease_id: u64,
    ) -> Result<bool, String> {
        if preview_lease_id == 0 {
            return Err("preview lease ID must be nonzero".to_owned());
        }
        // Transfer preview lease before draft validation so a rejected replacement keeps the new owner.
        if self.preview_mode {
            self.preview_lease_id = preview_lease_id;
        }
        let track = with_preview_edit(track, cuts, loop_range)?;
        self.play_resolved_queue(
            Some(vec![track]),
            0,
            position_ms,
            false,
            QueueStartAudio::Play,
            QueueStart::Preview(preview_lease_id),
        )
    }

    fn install_rows(&mut self, queue: Option<Vec<TrackRef>>) {
        if let Some(rows) = queue {
            self.state.queue = rows;
            self.seed_positive_cache_ids(0);
            self.rows_changed();
        }
    }

    fn install_queue_start(
        &mut self,
        queue: Option<Vec<TrackRef>>,
        current: Option<usize>,
        automatic_start: bool,
    ) -> Option<usize> {
        self.install_rows(queue);
        self.priority_queue.clear();
        self.priority_rows.clear();
        self.context_anchor = None;
        let draw_first = automatic_start && self.state.shuffle;
        self.state.current_index = if draw_first { None } else { current };
        self.rebuild_shuffle_pool();
        if draw_first {
            self.state.current_index = self.draw_shuffle_index();
        }
        self.state.current_index
    }

    /// Installs queue rows whose `effective_edit` values are already final (preview bypasses persisted store).
    fn play_resolved_queue(
        &mut self,
        queue: Option<Vec<TrackRef>>,
        index: usize,
        position_ms: u32,
        automatic_start: bool,
        audio: QueueStartAudio,
        start: QueueStart,
    ) -> Result<bool, String> {
        let lease = match &start {
            QueueStart::Preview(lease) => Some(*lease),
            _ => None,
        };
        let rows = self.checked_rows(&queue, index)?;
        let candidate = if automatic_start {
            first_automatic_wrapping(rows, index, &self.track_edits)
        } else {
            first_available_from(rows, index)
        };
        let Some(playable_index) = candidate else {
            if matches!(start, QueueStart::Playlist { .. } | QueueStart::OnlyTrack) {
                return Err("no eligible tracks remain for playback".to_owned());
            }
            if (lease.is_some() || self.preview_mode) && !(self.auth_running || self.awaiting_transport_retry) {
                self.player()?;
            }
            self.prepare_queue_replacement(lease.is_some());
            self.apply_preview_mode(lease);
            let result = self.install_empty_or_unavailable_queue(queue);
            if automatic_start && result.is_ok() {
                self.state.error =
                    Some("no eligible tracks remain for automatic playback".to_owned());
            }
            return result;
        };
        self.prepare_queue_replacement(lease.is_some());
        if matches!(&start, QueueStart::Playlist { force_shuffle: true, .. }) {
            self.state.shuffle = true;
        }
        self.apply_preview_mode(lease);

        self.queue_kind = match start {
            QueueStart::Playlist { origins, .. } => QueueKind::Playlist(Arc::new(origins)),
            QueueStart::OnlyTrack => QueueKind::OnlyTrack,
            QueueStart::Generic | QueueStart::Preview(_) => QueueKind::Generic,
        };
        let playable_index = self
            .install_queue_start(queue, Some(playable_index), automatic_start)
            .expect("validated queue has an eligible starting row");
        self.state.duration_ms = self.state.queue[playable_index].duration_ms;
        let position_ms = if playable_index == index { position_ms } else { 0 };
        if lease.is_some() {
            self.update_position(position_ms);
        } else {
            self.update_transport_position(position_ms);
        }
        self.clear_error();
        self.history.clear();
        match audio {
            QueueStartAudio::Play => self.request_current_load(true)?,
            QueueStartAudio::LoadPaused => self.request_current_load(false)?,
            QueueStartAudio::StageOnly => {
                self.finalize_listening(false);
                if let Some(player) = &self.player {
                    player.stop();
                }
                self.invalidate_audio_signals();
                self.reset_load_state(true);
                self.state.playing = false;
            }
        }
        if let QueueKind::Playlist(origins) = &self.queue_kind {
            self.playlist_checkpoints.remove(&origins.id);
        }
        Ok(true)
    }

    fn checked_rows<'a>(&'a self, rows: &'a Option<Vec<TrackRef>>, index: usize) -> Result<&'a [TrackRef], String> {
        if let Some(rows) = rows {
            Self::validate_queue(rows, index)?;
            Ok(rows)
        } else if index < self.state.queue.len() {
            Ok(&self.state.queue)
        } else {
            Err(format!("queue index {index} is out of range"))
        }
    }

    /// Installs a validated queue and frozen playhead without touching the audio loader.
    fn restore_queue(
        &mut self,
        mut queue: Vec<TrackRef>,
        index: usize,
        position_ms: u32,
        context: String,
        preview_lease_id: u64,
        only_if_preview: bool,
        resume_playing: bool,
        automatic_start: bool,
    ) -> Result<bool, String> {
        if self.is_stale_preview_restore(only_if_preview, preview_lease_id) {
            return Ok(false);
        }
        if let Some(saved) = self.preview_playlist().filter(|_| only_if_preview).cloned() {
            let run = saved.resolve(None, true, |rows| {
                for row in rows.iter_mut() { row.cached = false; }
                Self::resolve_row_edits(&self.track_edits, rows);
            }, |_| true, &mut self.random_state)
                .expect("an exact preview restore always retains its cursor");
            self.preview_queue = None;
            return self.install_playlist_continuation(run, resume_playing);
        }
        let only_track = only_if_preview && matches!(self.preview_queue, Some(PreviewQueue::OnlyTrack));
        fill_queue_context(&mut queue, &context);
        self.resolve_queue_edits(&mut queue);
        self.restore_resolved_queue(Some(queue), index, position_ms, resume_playing, automatic_start, only_track, None)
    }

    fn restore_resolved_queue(
        &mut self,
        queue: Option<Vec<TrackRef>>,
        index: usize,
        position_ms: u32,
        resume_playing: bool,
        automatic_start: bool,
        only_track: bool,
        navigation: Option<Arc<QueueNavigation>>,
    ) -> Result<bool, String> {
        let rows = self.checked_rows(&queue, index)?;
        let playable_index = if automatic_start {
            first_automatic_wrapping(rows, index, &self.track_edits)
        } else {
            first_available_wrapping(rows, index)
        };

        self.prepare_queue_replacement(false);
        self.leave_preview_mode();
        if let Some(player) = &self.player {
            player.stop();
        }
        self.invalidate_audio_signals();
        self.history.clear();
        let playable_index = if let Some(plan) = navigation {
            self.install_rows(queue);
            self.state.current_index = playable_index;
            self.queue_kind = match &plan.kind {
                QueueKind::Playlist(origins) if origins.ranks.len() != self.state.queue.len() => QueueKind::Generic,
                kind => kind.clone(),
            };
            self.priority_queue.clear();
            self.priority_rows.clear();
            self.context_anchor = None;
            let len = self.state.queue.len();
            for &row in &plan.priority_rows {
                if row < len {
                    self.priority_rows.insert(row);
                }
            }
            for &row in &plan.priority_queue {
                if row < len
                    && Some(row) != playable_index
                    && !self.state.queue[row].unavailable
                    && !self.priority_queue.contains(&row)
                {
                    self.priority_queue.push_back(row);
                    self.priority_rows.insert(row);
                }
            }
            self.context_anchor = plan.context_anchor.map(|anchor| anchor.min(len));
            self.shuffle_pool.clear();
            if self.state.shuffle {
                self.shuffle_pool.extend(plan.shuffle_pool.iter().copied().filter(|&row| {
                    Some(row) != playable_index
                        && row < len
                        && !self.state.queue[row].unavailable
                        && !self.priority_rows.contains(&row)
                }));
            }
            self.history.extend(plan.history.iter().copied().filter(|&row| row < len));
            self.order_changed();
            playable_index
        } else {
            self.install_queue_start(queue, playable_index, automatic_start)
        };
        self.state.duration_ms = playable_index
            .map(|current| self.state.queue[current].duration_ms)
            .unwrap_or(0);
        self.update_transport_position(if playable_index == Some(index) { position_ms } else { 0 });
        self.state.playing = false;
        self.reset_load_state(playable_index.is_some());
        self.clear_error();
        self.reset_loop_pass_for_position(self.state.position_ms);
        self.recent_track_changes.clear();
        self.recent_unavailable.clear();
        if only_track && playable_index.is_some() {
            self.queue_kind = QueueKind::OnlyTrack;
        }

        if resume_playing {
            if let Err(error) = self.play() {
                self.preview_mode = false;
                self.preview_lease_id = 0;
                self.state.playing = false;
                self.state.error = Some(error);
            }
        }
        Ok(true)
    }

    fn play_queue_index(&mut self, index: usize) -> Result<bool, String> {
        self.play_queue_index_mode(index, true)
    }

    fn play_queue_index_mode(&mut self, index: usize, start_playing: bool) -> Result<bool, String> {
        let (duration_ms, unavailable_reason) = {
            let track = self
                .state
                .queue
                .get(index)
                .ok_or_else(|| format!("queue index {index} is out of range"))?;
            (
                track.duration_ms,
                track.unavailable.then(|| {
                    track
                        .unavailable_reason
                        .clone()
                        .unwrap_or_else(|| "this track is permanently unavailable".to_owned())
                }),
            )
        };
        if let Some(reason) = unavailable_reason {
            return Err(reason);
        }
        self.leave_preview_mode();
        let departed = self.state.current_index;
        if let Some(current) = departed {
            if current != index {
                self.push_history(current);
            }
        }
        let target_is_priority = self.priority_rows.contains(&index);
        if target_is_priority {
            if self.context_anchor.is_none() {
                if let Some(current) = departed.filter(|c| !self.priority_rows.contains(c)) {
                    self.context_anchor = Some(current + 1);
                }
            }
            self.priority_queue.retain(|&row| row != index);
        } else {
            self.context_anchor = None;
        }
        self.state.current_index = Some(index);
        self.refresh_current_playlist_edit();
        self.order_changed();
        self.state.duration_ms = duration_ms;
        self.update_transport_position(0);
        self.clear_error();
        self.repair_shuffle_pool(Some);
        if start_playing {
            self.request_current_load(true)?;
        } else {
            self.finalize_listening(false);
            if let Some(player) = &self.player {
                player.stop();
            }
            self.invalidate_audio_signals();
            self.reset_load_state(true);
            self.state.playing = false;
        }
        Ok(true)
    }

    fn return_to_shuffle_pool(&mut self, departed: usize, target: usize) {
        if !self.state.shuffle {
            return;
        }
        self.shuffle_pool.retain(|candidate| *candidate != target);
        if departed != target
            && !self.priority_rows.contains(&departed)
            && self.shuffle_pool_eligible(departed)
            && !self.shuffle_pool.contains(&departed)
        {
            self.shuffle_pool.push(departed);
        }
    }

    fn return_departed_on_previous(&mut self, departed: usize, target: usize) {
        self.priority_queue.retain(|&row| row != target);
        if departed != target && self.priority_rows.contains(&departed) {
            if self.automatic_track_eligible(departed) && !self.priority_queue.contains(&departed) {
                self.priority_queue.push_front(departed);
            }
            self.shuffle_pool.retain(|candidate| *candidate != target);
        } else {
            self.return_to_shuffle_pool(departed, target);
        }
        if !self.priority_rows.contains(&target) {
            self.context_anchor = None;
        } else if departed != target && !self.priority_rows.contains(&departed) {
            self.context_anchor = Some(departed);
        }
    }

    fn next_priority_offset(&self) -> Option<usize> {
        self.priority_queue
            .iter()
            .position(|&index| self.automatic_track_eligible(index))
    }

    fn consume_next_cursor_row(&mut self, current: usize, target: usize) -> bool {
        if matches!(self.queue_kind, QueueKind::OnlyTrack) && self.priority_queue.is_empty() {
            return false;
        }
        if let Some(pos) = self.next_priority_offset() {
            if self.priority_queue[pos] != target {
                return false;
            }
            self.priority_queue.drain(..=pos);
            if self.context_anchor.is_none() && !self.priority_rows.contains(&current) {
                self.context_anchor = Some(current + 1);
            }
            self.push_history(current);
            self.state.current_index = Some(target);
            return true;
        }
        if self.state.shuffle {
            let Some(offset) = self.next_shuffle_offset() else { return false; };
            if self.shuffle_pool[offset] != target {
                return false;
            }
            // Only shift excluded rows after this draw; keep their relative order.
            self.shuffle_pool.remove(offset);
            self.context_anchor = None;
        } else if self.preview_mode || self.next_sequential_index(current) != Some(target) {
            // Ordered preview's projection and draws differ on exclusions.
            // Leave those cursor updates on the canonical fallback.
            return false;
        } else {
            self.context_anchor = None;
        }
        self.push_history(current);
        self.state.current_index = Some(target);
        true
    }

    #[cfg(test)]
    fn set_queue_cursor(&mut self, index: usize, position_ms: u32) -> Result<bool, String> {
        self.set_queue_cursor_mode(index, position_ms, false)
    }

    fn set_queue_cursor_mode(
        &mut self,
        index: usize,
        position_ms: u32,
        preserve_playlist: bool,
    ) -> Result<bool, String> {
        let track = self.state.queue.get(index)
            .ok_or_else(|| format!("queue index {index} is out of range"))?;
        playable_track_uri(track)?;
        let duration_ms = track.duration_ms;
        if self.state.playing {
            return Err("remote queue cursor requires paused local playback".to_owned());
        }
        if !preserve_playlist {
            if matches!(self.queue_kind, QueueKind::Playlist(_)) {
                // Connect can keep navigating this queue, but its cursor is not a
                // local bookmark. Preserve the plan that Connect is about to use.
                self.save_playlist_checkpoint(true);
            }
            self.queue_kind = QueueKind::Generic;
            self.cached_queue_navigation = None;
        }
        let current = self.state.current_index;
        let moved = current != Some(index);
        if moved && !current.is_some_and(|current| self.consume_next_cursor_row(current, index)) {
            let (upcoming, priority_count) = if current.is_some() {
                self.upcoming_indices_with_priority()
            } else {
                (Vec::new(), 0)
            };
            if let Some(offset) = upcoming.iter().position(|candidate| *candidate == index) {
                if self.state.shuffle {
                    let pq_consumed = (offset + 1).min(priority_count);
                    if pq_consumed > 0 {
                        if self.context_anchor.is_none() {
                            if let Some(cur) = current.filter(|c| !self.priority_rows.contains(c)) {
                                self.context_anchor = Some(cur + 1);
                            }
                        }
                        let last_pq = upcoming[pq_consumed - 1];
                        while let Some(front) = self.priority_queue.pop_front() {
                            if front == last_pq {
                                break;
                            }
                        }
                    }
                    if offset >= priority_count {
                        self.context_anchor = None;
                        // The background upcoming slice is the bag's eligible draw order.
                        // Compact once instead of repeatedly shifting skipped rows.
                        let mut consumed = upcoming[priority_count..=offset].iter().rev().peekable();
                        self.shuffle_pool.retain(|pooled| {
                            if consumed.peek().copied() == Some(pooled) {
                                consumed.next();
                                false
                            } else {
                                true
                            }
                        });
                    }
                    for previous in current.into_iter().chain(upcoming[..offset].iter().copied()) {
                        self.push_history(previous);
                    }
                    self.state.current_index = Some(index);
                } else {
                    for _ in 0..=offset {
                        if let Some(previous) = self.state.current_index {
                            self.push_history(previous);
                        }
                        let next = self.take_next_index_with_skip(false, true)
                            .ok_or_else(|| "canonical queue plan was exhausted".to_owned())?;
                        self.state.current_index = Some(next);
                    }
                }
            } else if let Some(offset) = self.history.iter().rposition(|candidate| *candidate == index) {
                while self.history.len() > offset {
                    let previous = self.history.pop_back().expect("history offset exists");
                    if let Some(departed) = self.state.current_index {
                        self.return_departed_on_previous(departed, previous);
                    } else {
                        self.priority_queue.retain(|&row| row != previous);
                        self.shuffle_pool.retain(|candidate| *candidate != previous);
                    }
                    self.state.current_index = Some(previous);
                }
            } else {
                if let Some(previous) = current {
                    self.push_history(previous);
                }
                if self.priority_rows.contains(&index) {
                    if self.context_anchor.is_none() {
                        if let Some(cur) = current.filter(|c| !self.priority_rows.contains(c)) {
                            self.context_anchor = Some(cur + 1);
                        }
                    }
                    self.priority_queue.retain(|&row| row != index);
                } else {
                    self.context_anchor = None;
                }
                self.state.current_index = Some(index);
                self.repair_shuffle_pool(Some);
            }
        }
        let refill = self.state.shuffle
            && self.state.repeat == RepeatMode::Context
            && self.next_shuffle_offset().is_none();
        if refill {
            self.rebuild_shuffle_pool();
        }
        if moved || refill {
            self.order_changed();
        }
        self.finalize_listening(false);
        if let Some(player) = &self.player {
            player.stop();
        }
        self.invalidate_audio_signals();
        self.reset_load_state(true);
        self.state.duration_ms = duration_ms;
        self.update_transport_position(position_ms);
        self.reset_loop_pass_for_position(self.state.position_ms);
        Ok(true)
    }

    fn play(&mut self) -> Result<bool, String> {
        if self.state.current_index.is_none() {
            let mut promoted = None;
            while let Some(next) = self.priority_queue.pop_front() {
                if self.automatic_track_eligible(next) {
                    promoted = Some(next);
                    break;
                }
            }
            let promoted = promoted.or_else(|| {
                (0..self.state.queue.len()).find(|&index| {
                    !self.priority_rows.contains(&index) && self.automatic_track_eligible(index)
                })
            });
            let Some(index) = promoted else {
                return Err("the queue has no current track".to_owned());
            };
            self.state.current_index = Some(index);
            self.state.duration_ms = self.state.queue[index].duration_ms;
            self.refresh_current_playlist_edit();
            self.update_transport_position(0);
            self.current_needs_load = true;
            self.repair_shuffle_pool(Some);
            self.order_changed();
        }
        if self.player.is_none() && (self.audio_unavailable.is_some()
            || self.auth_running || self.awaiting_transport_retry)
        {
            self.state.playing = true;
            self.current_needs_load = true;
            eprintln!(
                "transport: play at {} ms with no player yet; it starts when one exists",
                self.state.position_ms,
            );
            return Ok(true);
        }
        let was_playing = self.state.playing;
        let at_track_end =
            self.state.duration_ms > 0 && self.state.position_ms >= self.state.duration_ms;
        let reload = self.loop_decoder_eof
            || self.current_needs_load
            || self.loading_failed
            || at_track_end;
        if reload {
            if at_track_end || !(self.loading_failed || self.current_needs_load) {
                self.update_transport_position(0);
                self.request_current_load(true)?;
            } else {
                self.request_current_load_at_loop_pass(true)?;
            }
        } else {
            let player = Arc::clone(self.player()?);
            let transition = self.prepare_audio_resume();
            player.play(transition);
        }
        self.state.playing = true;
        self.update_position(self.state.position_ms);
        self.clear_error();
        eprintln!(
            "transport: play at {} ms (engine was {}); librespot told to {}",
            self.state.position_ms,
            if was_playing { "playing" } else { "paused" },
            if reload { "load" } else { "resume" },
        );
        Ok(true)
    }

    fn pause(&mut self) -> Result<bool, String> {
        if self.state.current_index.is_none() {
            return Err("the queue has no current track".to_owned());
        }
        if self.player.is_none() && (self.audio_unavailable.is_some()
            || self.auth_running || self.awaiting_transport_retry)
        {
            let was_playing = self.state.playing;
            self.state.playing = false;
            self.pause_listening();
            self.update_position(self.state.position_ms);
            eprintln!(
                "transport: pause at {} ms with no player (engine was {})",
                self.state.position_ms,
                if was_playing { "playing" } else { "paused" },
            );
            return Ok(true);
        }
        if self.pending_load_at.is_some() {
            // The incumbent is already paused. The pending dispatch reads this latest intent.
            self.state.playing = false;
            self.clear_error();
            return Ok(true);
        }
        let was_playing = self.state.playing;
        // Always forward pause to librespot before clearing `state.playing` so pending loads also stop.
        let player = Arc::clone(self.player()?);
        crate::audio::pause_output();
        self.tick_position();
        if crate::audio::output_is_ready(self.audio_revision) {
            self.on_audio_signal(AudioSignal::OutputReady { revision: self.audio_revision });
        }
        player.pause();
        self.state.playing = false;
        self.update_position(self.state.position_ms);
        self.pause_listening();
        self.clear_error();
        eprintln!(
            "transport: pause at {} ms (engine was {})",
            self.state.position_ms,
            if was_playing { "playing" } else { "paused" },
        );
        Ok(true)
    }

    fn seek_transport(&mut self, position_ms: u32) -> Result<bool, String> {
        let source_position_ms = self.current_timeline().compiled_to_source(position_ms);
        self.seek_source(source_position_ms)
    }

    fn seek_source(&mut self, position_ms: u32) -> Result<bool, String> {
        let position = position_ms.min(self.state.duration_ms);
        self.reset_loop_pass_for_position(position);
        self.loop_jump_pending = false;
        self.seek_source_at_loop_pass(position)
    }

    fn seek_source_at_loop_pass(&mut self, position_ms: u32) -> Result<bool, String> {
        if self.state.current_index.is_none() {
            return Err("the queue has no current track".to_owned());
        }
        let position = position_ms.min(self.state.duration_ms);
        if self.pending_load_at.is_some() {
            self.update_position(position);
            self.clear_error();
            return Ok(true);
        }
        if self.loop_decoder_eof || self.loading_failed {
            let start_playing = self.state.playing;
            self.update_position(position);
            self.request_current_load_at_loop_pass(start_playing)?;
            self.clear_error();
            return Ok(true);
        }
        self.configure_current_audio(position, Some(self.loop_pass));
        if self.current_needs_load {
            self.update_position(position);
            self.clear_error();
            return Ok(true);
        }
        let was_playing = self.state.playing;
        self.player()?.seek(position, was_playing, true,
            crate::audio::decoder_transition(self.audio_revision));
        self.update_position(position);
        self.clear_error();
        Ok(true)
    }

    fn previous(&mut self) -> Result<bool, String> {
        let current = self
            .state
            .current_index
            .ok_or_else(|| "the queue has no current track".to_owned())?;
        if let Some(index) = self.previous_index() {
            self.leave_preview_mode();
            self.return_departed_on_previous(current, index);
            self.state.current_index = Some(index);
            self.order_changed();
            self.refresh_current_playlist_edit();
            self.state.duration_ms = self.state.queue[index].duration_ms;
            self.update_transport_position(0);
            self.clear_error();
            self.request_current_load(true)?;
            Ok(true)
        } else {
            self.spotify_listening.finish(false);
            self.seek_transport(0)
        }
    }

    fn previous_index(&mut self) -> Option<usize> {
        if self
            .current_timeline()
            .source_to_compiled(self.state.position_ms)
            > PREVIOUS_RESTART_THRESHOLD_MS
        {
            return None;
        }
        while let Some(index) = self.history.pop_back() {
            self.cached_queue_navigation = None;
            if self.automatic_track_eligible(index) {
                return Some(index);
            }
        }
        let current = self.state.current_index?;
        if !self.state.shuffle {
            let start = self
                .context_anchor
                .map(|anchor| anchor.min(self.state.queue.len()))
                .unwrap_or(current);
            return (0..start)
                .rev()
                .find(|index| !self.priority_rows.contains(index) && self.automatic_track_eligible(*index));
        }
        None
    }

    #[cfg(test)]
    fn advance(&mut self, at_end: bool) -> Result<bool, String> {
        self.advance_with_current_skip(at_end, false, false)
    }

    /// `resume` starts a paused queue on explicit Next; natural EOF and failure skips preserve `state.playing`.
    fn advance_with_current_skip(
        &mut self,
        at_end: bool,
        skip_current_for_repeat: bool,
        resume: bool,
    ) -> Result<bool, String> {
        self.order_changed();
        if at_end {
            if let Err(error) = crate::audio::finish_natural_boundary() {
                self.enter_audio_unavailable(error, PlayerFailure::Ordinary);
                return Ok(true);
            }
            self.last_track_change = Some(TokioInstant::now());
        }
        let current = self
            .state
            .current_index
            .ok_or_else(|| "the queue has no current track".to_owned())?;
        let next = self.take_next_index_with_skip(at_end, skip_current_for_repeat);
        if self.preview_mode && next.is_some_and(|index| index != current) {
            self.leave_preview_mode();
        }
        self.finalize_listening(at_end);
        match next {
            Some(index) => {
                if index != current {
                    self.push_history(current);
                }
                self.state.current_index = Some(index);
                self.refresh_current_playlist_edit();
                self.state.duration_ms = self.state.queue[index].duration_ms;
                self.update_transport_position(0);
                self.clear_error();
                let start_playing = resume || self.state.playing;
                if at_end {
                    self.loop_pass = 1;
                    self.load_current_with_boundary(start_playing, true)?;
                } else if resume {
                    self.request_current_load(start_playing)?;
                } else {
                    self.load_current(start_playing)?;
                }
            }
            None => {
                self.spotify_listening.queue_ended();
                // At natural EOF wait for the output tail to drain before stopping the sink.
                if at_end {
                    match audio::finish_output_tail() {
                        Ok(()) => {
                            let tail = audio::output_tail_remaining().unwrap_or_default();
                            self.drain_stop_at = Some(Instant::now() + tail + OUTPUT_DRAIN_MARGIN);
                        }
                        Err(error) => self.enter_audio_unavailable(error, PlayerFailure::Ordinary),
                    }
                    self.current_needs_load = true;
                } else {
                    self.player()?.stop();
                    self.invalidate_audio_signals();
                    self.reset_load_state(true);
                }
                self.finish_playlist_run();
                self.state.playing = false;
                self.update_position(self.state.duration_ms);
                let finished = self.loaded_track_id.take();
                self.mark_cached_tracks(finished);
                eprintln!("transport: no eligible track follows queue index {current}; stopping");
            }
        }
        Ok(true)
    }

    fn set_playback_speed(&mut self, speed: f32) -> Result<bool, String> {
        let mut speeds = self.state.speeds;
        if self.state.current_uri().is_some_and(|uri| uri.starts_with("spotify:episode:")) {
            speeds.episode = speed;
        } else {
            speeds.track = speed;
        }
        self.set_playback_speeds(speeds)
    }

    fn set_playback_speeds(&mut self, speeds: PlaybackSpeeds) -> Result<bool, String> {
        if [speeds.track, speeds.episode]
            .iter()
            .any(|speed| !speed.is_finite() || !(0.5..=4.0).contains(speed))
        {
            return Err("playback speed must be between 0.5 and 4.0".to_owned());
        }
        if self.state.speeds == speeds {
            return Ok(false);
        }
        let speed = speeds.of(self.state.current_uri());
        if speed == self.state.playback_speed() {
            self.state.speeds = speeds;
            return Ok(true);
        }
        self.tick_position();
        self.position_anchor = Some((self.state.position_ms, Instant::now()));
        if let Some(speed) = crate::audio::audible_speed(self.audio_revision) {
            self.audible_speed = Some(speed);
        } else if self.state.playing && self.current_load_produced_audio {
            self.audible_speed = Some(self.audible_speed.unwrap_or(self.state.playback_speed()));
        } else {
            self.audible_speed = None;
        }
        self.state.speeds = speeds;
        if self.current_needs_load || self.state.current_index.is_none() {
            let position = self.state.position_ms;
            self.preserve_loop_pass_for_position(position);
            if self.pending_load_at.is_none() {
                self.configure_current_audio(position, Some(self.loop_pass));
            }
        } else {
            crate::audio::set_customization_speed(speed);
        }
        Ok(true)
    }

    fn set_volume(&mut self, percent: u8) -> Result<bool, String> {
        if percent > 100 {
            return Err("volume percent must be between 0 and 100".to_owned());
        }
        if self.state.volume == percent {
            return Ok(false);
        }
        let volume = percent_to_volume(percent);
        if let Some(mixer) = &self.mixer {
            mixer.set_volume(volume);
        }
        self.pending_volume = Some(PendingVolume {
            volume,
            changed_at: Instant::now(),
        });
        crate::audio::set_sink_volume(volume);
        self.state.volume = percent;
        self.clear_error();
        self.emit_volume()?;
        Ok(false)
    }

    fn set_shuffle(&mut self, enabled: bool) -> Result<bool, String> {
        if self.state.shuffle == enabled {
            return Ok(false);
        }
        self.state.shuffle = enabled;
        self.order_changed();
        self.history.clear();
        self.rebuild_shuffle_pool();
        self.preload_next();
        Ok(true)
    }

    fn set_repeat(&mut self, mode: RepeatMode) -> Result<bool, String> {
        if self.state.repeat == mode {
            return Ok(false);
        }
        self.state.repeat = mode;
        if self.state.shuffle && mode == RepeatMode::Context
            && self.state.current_index.is_some()
            && !self.shuffle_pool.iter().any(|&index| self.automatic_track_eligible(index))
        {
            self.rebuild_shuffle_pool();
        } else {
            self.order_changed();
        }
        self.preload_next();
        Ok(true)
    }

    #[cfg(test)]
    fn add_queue(&mut self, track: TrackRef, context: String) -> Result<bool, String> {
        self.add_queue_batch(vec![track], context, false)
    }

    #[cfg(test)]
    fn play_next(&mut self, track: TrackRef, context: String) -> Result<bool, String> {
        self.play_next_batch(vec![track], context)
    }

    fn append_validated_tracks(
        &mut self,
        mut tracks: Vec<TrackRef>,
        context: String,
    ) -> Result<Option<usize>, String> {
        fill_queue_context(&mut tracks, &context);
        self.resolve_queue_edits(&mut tracks);
        for track in &tracks {
            parse_track_uri(track)?;
        }
        if tracks.is_empty() {
            return Ok(None);
        }
        let first_new = self.state.queue.len();
        self.state.queue.extend(tracks);
        self.seed_positive_cache_ids(first_new);
        if let QueueKind::Playlist(origins) = &mut self.queue_kind {
            Arc::make_mut(origins).ranks.resize(self.state.queue.len(), None);
        } else if matches!(self.queue_kind, QueueKind::OnlyTrack) {
            self.queue_kind = QueueKind::Generic;
        }
        Ok(Some(first_new))
    }

    fn add_queue_batch(
        &mut self,
        tracks: Vec<TrackRef>,
        context: String,
        background: bool,
    ) -> Result<bool, String> {
        let Some(first_new) = self.append_validated_tracks(tracks, context)? else {
            return Ok(true);
        };
        if background {
            self.rows_changed();
            self.splice_new_rows_into_shuffle_pool(first_new);
        } else {
            for idx in first_new..self.state.queue.len() {
                self.priority_rows.insert(idx);
                self.priority_queue.push_back(idx);
            }
            if !self.state.shuffle {
                self.shuffle_pool.clear();
            }
            self.rows_changed();
        }
        self.preload_next();
        Ok(true)
    }

    fn play_next_batch(
        &mut self,
        tracks: Vec<TrackRef>,
        context: String,
    ) -> Result<bool, String> {
        let Some(first_new) = self.append_validated_tracks(tracks, context)? else {
            return Ok(true);
        };
        let end = self.state.queue.len();
        for idx in (first_new..end).rev() {
            self.priority_rows.insert(idx);
            self.priority_queue.push_front(idx);
        }
        if !self.state.shuffle {
            self.shuffle_pool.clear();
        }
        self.rows_changed();
        self.preload_next();
        Ok(true)
    }

    fn remove_queue(&mut self, index: usize) -> Result<bool, String> {
        self.remove_queue_batch(vec![index])
    }

    fn remove_queue_batch(&mut self, mut indices: Vec<usize>) -> Result<bool, String> {
        let old_len = self.state.queue.len();
        for &index in &indices {
            if index >= old_len {
                return Err(format!("queue index {index} is out of range"));
            }
        }
        indices.sort_unstable();
        indices.dedup();
        if indices.is_empty() {
            return Ok(false);
        }
        let mut removed = vec![false; old_len];
        for &index in &indices {
            removed[index] = true;
        }
        let mut prefix_removed = Vec::with_capacity(old_len + 1);
        let mut count = 0usize;
        for &is_removed in &removed {
            prefix_removed.push(count);
            if is_removed {
                count += 1;
            }
        }
        prefix_removed.push(count);
        let remap = |index: usize| -> Option<usize> {
            if index >= old_len || removed[index] {
                None
            } else {
                Some(index - prefix_removed[index])
            }
        };

        let current = self.state.current_index;
        let current_removed = current.is_some_and(|index| removed[index]);
        let was_playing = self.state.playing;
        if current_removed {
            self.leave_preview_mode();
        }

        let mut keep_idx = 0usize;
        self.state.queue.retain(|_| {
            let keep = !removed[keep_idx];
            keep_idx += 1;
            keep
        });
        if let QueueKind::Playlist(origins) = &mut self.queue_kind {
            let mut rank_idx = 0usize;
            Arc::make_mut(origins).ranks.retain(|_| {
                let keep = !removed[rank_idx];
                rank_idx += 1;
                keep
            });
        }
        self.rows_changed();

        self.history.retain_mut(|visited| {
            let Some(mapped) = remap(*visited) else { return false; };
            *visited = mapped;
            true
        });
        self.priority_queue.retain_mut(|queued| {
            let Some(mapped) = remap(*queued) else { return false; };
            *queued = mapped;
            true
        });
        let current_was_priority = current.is_some_and(|c| self.priority_rows.contains(&c));
        self.priority_rows = std::mem::take(&mut self.priority_rows)
            .into_iter()
            .filter_map(remap)
            .collect();
        self.context_anchor = self
            .context_anchor
            .map(|anchor| {
                let clamped = anchor.min(old_len);
                clamped - prefix_removed[clamped]
            });

        let mut reload = false;
        match current {
            None => {}
            Some(_) if self.state.queue.is_empty() => {
                self.player()?.stop();
                self.invalidate_audio_signals();
                self.state.current_index = None;
                self.state.duration_ms = 0;
                self.state.playing = false;
                self.context_anchor = None;
                self.priority_queue.clear();
                self.priority_rows.clear();
                self.update_position(0);
                self.reset_load_state(false);
                self.clear_error();
            }
            Some(old_current) if current_removed => {
                let mut replacement = None;
                while let Some(next) = self.priority_queue.pop_front() {
                    if self.automatic_track_eligible(next) {
                        replacement = Some(next);
                        break;
                    }
                }
                if replacement.is_some() && self.context_anchor.is_none() && !current_was_priority {
                    self.context_anchor = Some(old_current - prefix_removed[old_current]);
                }
                let replacement = replacement.or_else(|| {
                    let start = self
                        .context_anchor
                        .unwrap_or_else(|| old_current - prefix_removed[old_current])
                        .min(self.state.queue.len() - 1);
                    first_automatic_wrapping(&self.state.queue, start, &self.track_edits)
                });
                self.state.current_index = replacement;
                if let Some(rep) = replacement {
                    self.priority_queue.retain(|&row| row != rep);
                    if !self.priority_rows.contains(&rep) {
                        self.context_anchor = None;
                    }
                } else {
                    self.context_anchor = None;
                }
                self.refresh_current_playlist_edit();
                self.state.duration_ms = replacement
                    .map(|replacement| self.state.queue[replacement].duration_ms)
                    .unwrap_or(0);
                self.update_transport_position(0);
                if replacement.is_some() {
                    reload = true;
                } else {
                    self.player()?.stop();
                    self.state.playing = false;
                    self.invalidate_audio_signals();
                    self.reset_load_state(false);
                    self.clear_error();
                    self.state.error =
                        Some("no eligible tracks remain for automatic playback".to_owned());
                }
            }
            Some(old_current) => {
                self.state.current_index = remap(old_current);
            }
        }
        self.repair_shuffle_pool(remap);
        if self.state.current_index.is_none() {
            self.finish_playlist_run();
        }
        if reload {
            self.request_current_load(was_playing)?;
        } else {
            self.preload_next();
        }
        Ok(true)
    }

    fn clear_upcoming(&mut self, priority_only: bool) -> Result<bool, String> {
        if priority_only {
            let to_remove: Vec<usize> = self.priority_queue.iter().copied().collect();
            if to_remove.is_empty() {
                return Ok(false);
            }
            return self.remove_queue_batch(to_remove);
        }
        let Some(current) = self.state.current_index else {
            if self.state.queue.is_empty() {
                return Ok(false);
            }
            let all: Vec<usize> = (0..self.state.queue.len()).collect();
            return self.remove_queue_batch(all);
        };
        let mut to_remove: HashSet<usize> = self.priority_queue.iter().copied().collect();
        if self.state.shuffle {
            to_remove.extend(self.shuffle_pool.iter().copied());
        } else {
            let start = self.context_anchor.unwrap_or(current + 1).min(self.state.queue.len());
            to_remove.extend(start..self.state.queue.len());
            if self.state.repeat == RepeatMode::Context {
                to_remove.extend(0..start);
            }
        }
        to_remove.remove(&current);
        if to_remove.is_empty() {
            return Ok(false);
        }
        let changed = self.remove_queue_batch(to_remove.into_iter().collect())?;
        self.context_anchor = None;
        self.order_changed();
        Ok(changed)
    }

    fn move_queue(&mut self, from: usize, to: usize) -> Result<bool, String> {
        let length = self.state.queue.len();
        if from >= length || to >= length {
            return Err(format!("queue move {from} to {to} is out of range"));
        }
        if from == to {
            return Ok(true);
        }
        let track = self.state.queue.remove(from);
        self.state.queue.insert(to, track);
        if let QueueKind::Playlist(origins) = &mut self.queue_kind {
            let ranks = &mut Arc::make_mut(origins).ranks;
            let rank = ranks.remove(from);
            ranks.insert(to, rank);
        }
        self.rows_changed();
        if let Some(current) = self.state.current_index {
            self.state.current_index = Some(remap_current_index_after_move(current, from, to));
        }
        for visited in &mut self.history {
            *visited = remap_current_index_after_move(*visited, from, to);
        }
        for queued in &mut self.priority_queue {
            *queued = remap_current_index_after_move(*queued, from, to);
        }
        self.priority_rows = std::mem::take(&mut self.priority_rows)
            .into_iter()
            .map(|row| remap_current_index_after_move(row, from, to))
            .collect();
        if let Some(anchor) = self.context_anchor {
            self.context_anchor = Some(if from < anchor && to >= anchor {
                anchor - 1
            } else if from >= anchor && to < anchor {
                anchor + 1
            } else {
                anchor
            });
        }
        self.repair_shuffle_pool(|pooled| Some(remap_current_index_after_move(pooled, from, to)));
        self.preload_next();
        Ok(true)
    }

    fn move_upcoming(
        &mut self,
        from: usize,
        to: usize,
        target_priority: Option<bool>,
    ) -> Result<bool, String> {
        let (upcoming, p_count) = self.upcoming_indices_with_priority();
        let len = upcoming.len();
        if from >= len || to >= len {
            return Err(format!("upcoming move {from} to {to} is out of range"));
        }
        let from_in_priority = from < p_count;
        let to_in_priority = target_priority.unwrap_or(to < p_count);
        if from == to && from_in_priority == to_in_priority {
            return Ok(false);
        }
        let moved_row = upcoming[from];
        if Some(moved_row) == self.state.current_index {
            return Ok(false);
        }
        match (from_in_priority, to_in_priority) {
            (true, true) => {
                let pq_from = self
                    .priority_queue
                    .iter()
                    .position(|&row| row == moved_row)
                    .ok_or_else(|| "priority track not found".to_owned())?;
                let target_row = upcoming[to.min(p_count.saturating_sub(1))];
                let pq_to = self
                    .priority_queue
                    .iter()
                    .position(|&row| row == target_row)
                    .ok_or_else(|| "priority target not found".to_owned())?;
                let row = self.priority_queue.remove(pq_from).expect("pq_from valid");
                self.priority_queue.insert(pq_to, row);
                self.order_changed();
                self.preload_next();
                Ok(true)
            }
            (false, true) => {
                self.shuffle_pool.retain(|&row| row != moved_row);
                self.priority_rows.insert(moved_row);
                if to < p_count {
                    let target_row = upcoming[to];
                    if let Some(pq_to) = self.priority_queue.iter().position(|&row| row == target_row) {
                        self.priority_queue.insert(pq_to, moved_row);
                    } else {
                        self.priority_queue.push_back(moved_row);
                    }
                } else {
                    self.priority_queue.push_back(moved_row);
                }
                self.order_changed();
                self.preload_next();
                Ok(true)
            }
            (true, false) => {
                self.priority_queue.retain(|&row| row != moved_row);
                self.priority_rows.remove(&moved_row);
                let bg = &upcoming[p_count..];
                let bg_slot = to.saturating_sub(p_count.saturating_sub(1));
                if self.state.shuffle {
                    if bg_slot == 0 || bg.is_empty() {
                        self.shuffle_pool.push(moved_row);
                    } else if bg_slot < bg.len() {
                        let before_row = bg[bg_slot];
                        if let Some(sp) = self.shuffle_pool.iter().position(|&row| row == before_row) {
                            self.shuffle_pool.insert(sp + 1, moved_row);
                        } else {
                            self.shuffle_pool.insert(0, moved_row);
                        }
                    } else {
                        self.shuffle_pool.insert(0, moved_row);
                    }
                    self.order_changed();
                    self.preload_next();
                    Ok(true)
                } else {
                    if bg.is_empty() {
                        if self.context_anchor.is_some_and(|a| moved_row < a) {
                            self.context_anchor = Some(moved_row);
                        } else if self.context_anchor.is_none() {
                            if let Some(cur) = self.state.current_index.filter(|&c| moved_row < c) {
                                return self.move_queue(moved_row, cur);
                            }
                        }
                        self.order_changed();
                        self.preload_next();
                        return Ok(true);
                    }
                    let dest = if bg_slot < bg.len() {
                        let target_row = bg[bg_slot];
                        if moved_row < target_row { target_row - 1 } else { target_row }
                    } else {
                        let last_bg = *bg.last().expect("bg non-empty");
                        let adj = if moved_row < last_bg { last_bg - 1 } else { last_bg };
                        if Some(last_bg) == self.state.current_index { adj } else { adj + 1 }
                    };
                    if moved_row == dest {
                        if bg_slot == 0 && self.context_anchor.is_some_and(|a| dest < a) {
                            self.context_anchor = Some(dest);
                        }
                        self.order_changed();
                        self.preload_next();
                        Ok(true)
                    } else {
                        let changed = self.move_queue(moved_row, dest)?;
                        if bg_slot == 0 && self.context_anchor.is_some_and(|a| dest < a) {
                            self.context_anchor = Some(dest);
                            self.order_changed();
                            self.preload_next();
                        }
                        Ok(changed)
                    }
                }
            }
            (false, false) => {
                let target_row = upcoming[to];
                if self.state.shuffle {
                    let sp_from = self
                        .shuffle_pool
                        .iter()
                        .position(|&row| row == moved_row)
                        .ok_or_else(|| "shuffled track not found".to_owned())?;
                    let sp_to = self
                        .shuffle_pool
                        .iter()
                        .position(|&row| row == target_row)
                        .ok_or_else(|| "shuffled target not found".to_owned())?;
                    let row = self.shuffle_pool.remove(sp_from);
                    self.shuffle_pool.insert(sp_to, row);
                    self.order_changed();
                    self.preload_next();
                    Ok(true)
                } else {
                    let adj_to = if moved_row < target_row { target_row - 1 } else { target_row };
                    let dest = if from < to {
                        if Some(target_row) == self.state.current_index { adj_to } else { adj_to + 1 }
                    } else {
                        adj_to
                    };
                    if moved_row == dest {
                        if to == p_count && self.context_anchor.is_some_and(|a| dest < a) {
                            self.context_anchor = Some(dest);
                            self.order_changed();
                            self.preload_next();
                            Ok(true)
                        } else if from == p_count && from < to && self.context_anchor.is_some() {
                            if let Some(&next_anchor) = upcoming.get(p_count + 1) {
                                self.context_anchor = Some(next_anchor);
                                self.order_changed();
                                self.preload_next();
                                Ok(true)
                            } else {
                                Ok(false)
                            }
                        } else {
                            Ok(false)
                        }
                    } else {
                        let changed = self.move_queue(moved_row, dest)?;
                        if to == p_count && self.context_anchor.is_some_and(|a| dest < a) {
                            self.context_anchor = Some(dest);
                            self.order_changed();
                            self.preload_next();
                        }
                        Ok(changed)
                    }
                }
            }
        }
    }

    fn request_current_load(&mut self, start_playing: bool) -> Result<(), String> {
        self.reset_loop_pass_for_position(self.state.position_ms);
        self.request_current_load_at_loop_pass(start_playing)
    }

    fn request_current_load_at_loop_pass(&mut self, start_playing: bool) -> Result<(), String> {
        let due = self.last_track_change.map(|at| at + TRACK_CHANGE_MIN_INTERVAL)
            .filter(|&due| self.state.ready && TokioInstant::now() < due);
        let Some(due) = due else {
            return self.dispatch_command_load(start_playing);
        };

        playable_track_uri(self.current_track()?)?;
        let player = self.player()?;
        if self.pending_load_at.is_none() {
            let retired = audio::retire_decoder();
            if self.play_request_id.is_some() || self.drain_stop_at.is_some() {
                // Pause rather than stop so the next load can still reuse the decoder or preload.
                player.pause();
            }
            self.spotify_listening.prepare_load();
            self.audio_revision = retired;
            self.audible_speed = None;
        }
        self.reset_load_state(true);
        self.state.playing = start_playing;
        self.pending_load_at = Some(due);
        Ok(())
    }

    fn pending_load_deadline(&self) -> Option<TokioInstant> {
        self.pending_load_at.filter(|_| self.state.ready)
    }

    fn dispatch_command_load(&mut self, start_playing: bool) -> Result<(), String> {
        self.pending_load_at = None;
        self.load_current_at_loop_pass(start_playing)?;
        if self.play_request_id.is_some() {
            self.last_track_change = Some(TokioInstant::now());
        }
        Ok(())
    }

    fn load_current(&mut self, start_playing: bool) -> Result<(), String> {
        self.reset_loop_pass_for_position(self.state.position_ms);
        self.load_current_at_loop_pass(start_playing)
    }

    fn load_current_at_loop_pass(&mut self, start_playing: bool) -> Result<(), String> {
        self.load_current_with_boundary(start_playing, false)
    }

    fn current_track(&self) -> Result<&TrackRef, String> {
        let index = self.state.current_index
            .ok_or_else(|| "the queue has no current track".to_owned())?;
        self.state.queue.get(index)
            .ok_or_else(|| "the queue has no current track (index out of range)".to_owned())
    }

    fn load_current_with_boundary(
        &mut self,
        start_playing: bool,
        natural_boundary: bool,
    ) -> Result<(), String> {
        let track = self.current_track()?;
        let uri = playable_track_uri(track)?;
        let incoming = track.uri.starts_with("spotify:track:").then(|| track.id.clone());
        let position_ms = self.state.position_ms;
        self.spotify_listening.prepare_load();
        self.configure_current_audio(position_ms, (!natural_boundary).then_some(self.loop_pass));
        self.play_request_id = None;
        self.loop_decoder_eof = false;
        self.loop_jump_pending = false;
        let reconnecting = !self.state.ready && (self.auth_running || self.awaiting_transport_retry);
        let player = if reconnecting {
            crate::audio::pause_output();
            if let Some(player) = &self.player {
                player.stop();
            }
            None
        } else {
            Some(Arc::clone(self.player()?))
        };
        self.reset_load_state(reconnecting);
        self.state.playing = start_playing;
        self.update_position(position_ms);
        self.note_track_change(Instant::now());
        let outgoing = std::mem::replace(&mut self.loaded_track_id, incoming)
            .filter(|outgoing| self.loaded_track_id.as_ref() != Some(outgoing));
        if let Some(player) = player {
            self.prepare_cache_reload(&uri);
            let request = player.load(uri, start_playing, position_ms,
                crate::audio::decoder_transition(self.audio_revision));
            self.play_request_id = Some(request);
            self.spotify_listening.loaded(LoadId {
                generation: self.player_generation.unwrap_or(self.generation), request,
            });
        }
        self.mark_cached_tracks(outgoing);
        Ok(())
    }

    fn preload_next(&self) {
        let (Some(player), Some(uri)) = (&self.player, self.preload_target()) else {
            return;
        };
        self.prepare_cache_reload(&uri);
        player.preload(uri);
    }

    fn preload_target(&self) -> Option<SpotifyUri> {
        playable_track_uri(self.preload_row()?).ok()
    }

    fn preload_row(&self) -> Option<&TrackRef> {
        if !self.state.ready
            || !self.preload_armed
            || self.loading_failed
            || !self.recent_unavailable.is_empty()
        {
            return None;
        }
        let row = self.state.queue.get(self.peek_next_index()?)?;
        playable_track_uri(row).is_ok().then_some(row)
    }

    /// Compiled-timeline preload watermark, capped at half the track for short interludes.
    fn at_preload_watermark(&self) -> bool {
        let (position_ms, duration_ms) = self.transport_position_and_duration();
        if duration_ms == 0 {
            return false;
        }
        duration_ms.saturating_sub(position_ms) <= PRELOAD_WATERMARK_MS.min(duration_ms / 2)
    }

    /// Handles a failed current-row load: optional cache eviction, pause hold, burst stop, single retry, or skip.
    fn fail_current_load(&mut self, track_id: SpotifyUri) -> bool {
        let burst = self.record_unavailable(Instant::now());
        self.key_hold = None;
        self.end_failed_load();
        self.state.error = Some(format!("Spotify track is unavailable: {track_id}"));

        if !burst.clustered {
            self.evict_track_audio_cache(track_id.clone());
        }

        if !self.state.playing {
            eprintln!("transport: load failed for {track_id} while paused; holding this row");
            return true;
        }

        if burst.consecutive >= UNAVAILABLE_STOP_LIMIT {
            self.state.playing = false;
            self.state.error = Some(format!(
                "{} songs in a row didn't load; playback stopped",
                burst.consecutive
            ));
            eprintln!(
                "transport: {} load failures within {} s; stopping instead of skipping past {track_id}",
                burst.consecutive,
                UNAVAILABLE_BURST_WINDOW.as_secs(),
            );
            return true;
        }

        if !self.failure_retried {
            self.failure_retried = true;
            self.retry_current_at = Some(Instant::now() + LOAD_RETRY_BACKOFF);
            self.state.error = Some("This song didn't load; trying once more".to_owned());
            eprintln!(
                "transport: load failed for {track_id}; retrying this row in {} s",
                LOAD_RETRY_BACKOFF.as_secs(),
            );
            return true;
        }

        if let Err(error) = self.advance_with_current_skip(false, true, false) {
            self.state.playing = false;
            self.state.error = Some(error);
        }
        true
    }

    fn stop_key_retries(&mut self, message: &str) {
        self.state.playing = false;
        self.retry_current_at = None;
        self.key_retries = 0;
        self.key_hold = None;
        self.state.error = Some(message.to_owned());
    }

    /// Holds the current row on audio-key failures with bounded retries (or fast-stops for Free/legacy-refused accounts).
    fn hold_current_for_key(&mut self, request: u64, track_id: SpotifyUri, failure: AudioKeyFailure) -> bool {
        self.end_failed_load();
        self.clear_error();
        if failure == AudioKeyFailure::Refused && !self.is_premium_account() {
            self.stop_key_retries(PREMIUM_REQUIRED_MESSAGE);
            eprintln!(
                "transport: audio key track={track_id} request={request} reason={failure} outcome=premium_required",
            );
            return true;
        }
        if failure == AudioKeyFailure::Refused && !self.session_decoded_audio {
            self.session_refused_key_tracks.insert(track_id.clone());
        }
        let attempt = self.key_retries + 1;
        let exhausted = self.key_retries >= KEY_RETRY_LIMIT;
        let account_legacy_refused = failure == AudioKeyFailure::Refused
            && !self.session_decoded_audio
            && (self.session_refused_key_tracks.len() >= 2 || exhausted);
        if account_legacy_refused {
            self.stop_key_retries(LEGACY_AUDIO_KEY_REFUSED_MESSAGE);
            eprintln!(
                "transport: audio key track={track_id} request={request} reason={failure} key_attempt={attempt} outcome=account_legacy_refused distinct_tracks={} exhausted={exhausted}",
                self.session_refused_key_tracks.len(),
            );
            return true;
        }
        self.key_hold = Some(KeyHold { failure, exhausted });
        if exhausted || !self.state.playing {
            self.state.playing = false;
            let outcome = if exhausted { "exhausted" } else { "paused" };
            eprintln!(
                "transport: audio key track={track_id} request={request} reason={failure} key_attempt={attempt} outcome={outcome} retries={}/{KEY_RETRY_LIMIT}",
                self.key_retries,
            );
            return true;
        }
        let wait = KEY_RETRY_LADDER[self.key_retries.min(KEY_RETRY_LADDER.len() - 1)];
        self.key_retries += 1;
        self.retry_current_at = Some(Instant::now() + wait);
        eprintln!(
            "transport: audio key track={track_id} request={request} reason={failure} key_attempt={attempt} outcome=scheduled retry={}/{KEY_RETRY_LIMIT} delay={}s",
            self.key_retries, wait.as_secs(),
        );
        true
    }

    fn end_failed_load(&mut self) {
        self.loading_failed = true;
        self.finalize_listening(false);
        if let Some(player) = &self.player {
            player.stop();
        }
        // Clear `play_request_id` so the resulting `Stopped` event won't clear `state.playing`.
        self.play_request_id = None;
        self.invalidate_audio_signals();
    }

    fn forget_row_retries(&mut self) {
        self.retry_current_at = None;
        self.failure_retried = false;
        self.key_retries = 0;
        self.key_hold = None;
    }

    fn reset_load_state(&mut self, needs_load: bool) {
        self.pending_load_at = None;
        self.play_request_id = None;
        self.loading_failed = false;
        self.current_needs_load = needs_load;
        self.current_load_produced_audio = false;
        self.loop_decoder_eof = false;
        self.loop_jump_pending = false;
        self.forget_row_retries();
        self.preload_armed = false;
        self.drain_stop_at = None;
    }

    /// Dispatches a paced load, or drives preload watermark arming and due row retries.
    pub fn tick_playback_health(&mut self) -> bool {
        if self.pending_load_at.is_some() {
            if !self.pending_load_deadline().is_some_and(|at| TokioInstant::now() >= at) {
                return false;
            }
            // Never capture playing/position/index with the deadline: later commands own them.
            return match self.dispatch_command_load(self.state.playing) {
                Ok(()) => !self.cached_marks.is_empty(),
                Err(error) => {
                    self.state.playing = false;
                    self.state.error = Some(error);
                    true
                }
            };
        }

        if self.current_load_produced_audio && !self.recent_unavailable.is_empty() {
            self.clear_unavailable_burst();
        }

        self.tick_position();
        let armed = !self.preload_armed && self.state.playing && self.at_preload_watermark();
        if armed {
            self.preload_armed = true;
            self.preload_next();
        }

        if !self.retry_deadline().is_some_and(|at| Instant::now() >= at) {
            return armed;
        }
        let (failure_retried, key_retries) = (self.failure_retried, self.key_retries);
        let key_hold = self.key_hold;
        let result = self.load_current(true);
        if let (Some(hold), Some(track)) = (key_hold, self.state.current_uri()) {
            let outcome = match (&result, self.play_request_id) {
                (Err(_), _) => "dispatch_failed",
                (Ok(()), None) => "deferred",
                (Ok(()), Some(_)) => "fired",
            };
            eprintln!(
                "transport: audio key track={track} reason={} retry={key_retries}/{KEY_RETRY_LIMIT} outcome={outcome} request={:?}",
                hold.failure, self.play_request_id,
            );
        }
        if let Err(error) = result {
            self.retry_current_at = None;
            self.key_hold = None;
            self.state.playing = false;
            self.state.error = Some(error);
            return true;
        }
        self.failure_retried = failure_retried;
        self.key_retries = key_retries;
        if self.play_request_id.is_some() {
            self.key_hold = key_hold;
        }
        true
    }

    /// Armed retry fires only while playing and when an audio player is available.
    fn retry_deadline(&self) -> Option<Instant> {
        self.retry_current_at
            .filter(|_| self.state.playing && self.audio_unavailable.is_none())
    }

    fn take_next_index_with_skip(
        &mut self,
        at_end: bool,
        skip_current_for_repeat: bool,
    ) -> Option<usize> {
        if matches!(self.queue_kind, QueueKind::OnlyTrack) && self.priority_queue.is_empty() {
            return None;
        }
        let current = self.state.current_index?;
        if at_end
            && !skip_current_for_repeat
            && self.state.repeat == RepeatMode::Track
            && self
                .state
                .queue
                .get(current)
                .is_some_and(|track| !track.unavailable)
        {
            return Some(current);
        }
        while let Some(next) = self.priority_queue.pop_front() {
            if self.automatic_track_eligible(next) {
                if self.context_anchor.is_none() && !self.priority_rows.contains(&current) {
                    self.context_anchor = Some(current + 1);
                }
                return Some(next);
            }
        }
        if self.state.shuffle {
            self.context_anchor = None;
            if let Some(index) = self.draw_shuffle_index() {
                return Some(index);
            }
            if self.state.repeat == RepeatMode::Context {
                self.rebuild_shuffle_pool();
                return self.draw_shuffle_index().or_else(|| {
                    if at_end && !skip_current_for_repeat {
                        self.shuffled_context_repeat_current()
                    } else {
                        None
                    }
                });
            }
            return None;
        }
        let next = self.next_sequential_index(current);
        if next.is_some() {
            self.context_anchor = None;
        }
        next
    }

    fn next_sequential_index(&self, current: usize) -> Option<usize> {
        let len = self.state.queue.len();
        if len == 0 {
            return None;
        }
        let start = self
            .context_anchor
            .unwrap_or_else(|| current.saturating_add(1))
            .min(len);
        let eligible_bg = |i: usize| !self.priority_rows.contains(&i) && self.automatic_track_eligible(i);
        if let Some(found) = (start..len).find(|&i| eligible_bg(i)) {
            return Some(found);
        }
        if self.state.repeat == RepeatMode::Context {
            return (0..start).find(|&i| eligible_bg(i));
        }
        None
    }

    fn shuffled_context_repeat_current(&self) -> Option<usize> {
        if !self.state.shuffle
            || self.state.repeat != RepeatMode::Context
            || matches!(self.queue_kind, QueueKind::OnlyTrack)
        {
            return None;
        }
        self.state
            .current_index
            .filter(|&index| !self.priority_rows.contains(&index) && self.automatic_track_eligible(index))
    }

    fn next_shuffle_offset(&self) -> Option<usize> {
        self.shuffle_pool.iter().rposition(|&index| self.automatic_track_eligible(index))
    }

    fn draw_shuffle_index(&mut self) -> Option<usize> {
        let offset = self.next_shuffle_offset()?;
        Some(self.shuffle_pool.remove(offset))
    }

    fn peek_next_index(&self) -> Option<usize> {
        if matches!(self.queue_kind, QueueKind::OnlyTrack) && self.priority_queue.is_empty() {
            return None;
        }
        let current = self.state.current_index?;
        if self.state.repeat == RepeatMode::Track
            && self
                .state
                .queue
                .get(current)
                .is_some_and(|track| !track.unavailable)
        {
            return Some(current);
        }
        if let Some(pos) = self.next_priority_offset() {
            return Some(self.priority_queue[pos]);
        }
        if self.state.shuffle {
            return self.next_shuffle_offset().map(|offset| self.shuffle_pool[offset]);
        }
        self.next_sequential_index(current)
    }

    /// Planned upcoming queue indices (excluding current; ignores repeat-one),
    /// paired with the number of leading entries belonging to `priority_queue`.
    fn upcoming_indices_with_priority(&self) -> (Vec<usize>, usize) {
        if matches!(self.queue_kind, QueueKind::OnlyTrack) && self.priority_queue.is_empty() {
            return (Vec::new(), 0);
        }
        let mut cache = self.eligibility_cache.lock();
        let fresh = cache.as_ref().is_some_and(|entry| {
            entry.rows_revision == self.rows_revision
                && entry.preview_mode == self.preview_mode
                && entry.queue_len == self.state.queue.len()
        });
        if !fresh {
            let eligible = (0..self.state.queue.len())
                .map(|index| self.automatic_track_eligible(index))
                .collect();
            *cache = Some(EligibilityCache {
                rows_revision: self.rows_revision,
                preview_mode: self.preview_mode,
                queue_len: self.state.queue.len(),
                eligible,
            });
        }
        let eligible = &cache.as_ref().expect("eligibility cache populated").eligible;
        let is_eligible = |index: usize| eligible.get(index).copied().unwrap_or(false);

        let mut upcoming: Vec<usize> = self
            .priority_queue
            .iter()
            .copied()
            .filter(|&index| Some(index) != self.state.current_index && is_eligible(index))
            .collect();
        let priority_count = upcoming.len();

        let Some(current) = self.state.current_index else {
            upcoming.extend(
                (0..self.state.queue.len())
                    .filter(|index| !self.priority_rows.contains(index) && is_eligible(*index)),
            );
            return (upcoming, priority_count);
        };
        if self.state.shuffle {
            upcoming.extend(
                self.shuffle_pool
                    .iter()
                    .rev()
                    .copied()
                    .filter(|index| !self.priority_rows.contains(index) && is_eligible(*index)),
            );
            return (upcoming, priority_count);
        }
        let len = self.state.queue.len();
        let start = self
            .context_anchor
            .unwrap_or_else(|| current.saturating_add(1))
            .min(len);
        upcoming.extend(
            (start..len)
                .filter(|index| !self.priority_rows.contains(index) && is_eligible(*index)),
        );
        if self.state.repeat == RepeatMode::Context {
            upcoming.extend(
                (0..start)
                    .filter(|index| !self.priority_rows.contains(index) && is_eligible(*index)),
            );
        }
        (upcoming, priority_count)
    }

    /// Planned upcoming queue indices (excluding current; ignores repeat-one).
    #[cfg(test)]
    fn upcoming_indices(&self) -> Vec<usize> {
        self.upcoming_indices_with_priority().0
    }

    // Keep skipped playlist rows in the lap so unskipping can restore their place.
    fn shuffle_pool_eligible(&self, index: usize) -> bool {
        let track = &self.state.queue[index];
        if self.preview_mode || matches!(self.queue_kind, QueueKind::Playlist(_)) {
            !track.unavailable
        } else {
            automatic_track_eligible(&self.track_edits, track)
        }
    }

    /// Draws a fresh shuffle bag (never contains `current_index`; empty when shuffle is off).
    fn rebuild_shuffle_pool(&mut self) {
        self.order_changed();
        self.shuffle_pool.clear();
        if !self.state.shuffle {
            return;
        }
        let current = self.state.current_index;
        for index in 0..self.state.queue.len() {
            if Some(index) != current
                && !self.priority_rows.contains(&index)
                && self.shuffle_pool_eligible(index)
            {
                self.shuffle_pool.push(index);
            }
        }
        if self.shuffle_pool.len() <= 1 {
            return;
        }
        if !self.freshness_shuffle {
            for index in (1..self.shuffle_pool.len()).rev() {
                let swap = (self.next_random() as usize) % (index + 1);
                self.shuffle_pool.swap(index, swap);
            }
            return;
        }
        self.freshness_shuffle_pool(crate::history::now_millis());
    }

    /// Generates `FRESHNESS_CANDIDATES` random prefixes of length `min(len, FRESHNESS_PREFIX_MAX)`
    /// via partial Fisher–Yates with in-place undo, picks the lowest-penalty prefix (with random
    /// tie-breaking), finishes Fisher–Yates for the tail, and reverses into `shuffle_pool`
    /// (which is popped from the back).
    fn freshness_shuffle_pool(&mut self, now_ms: i64) {
        let len = self.shuffle_pool.len();
        if len <= 1 {
            return;
        }
        let prefix_len = len.min(FRESHNESS_PREFIX_MAX);
        let recent = self.listening_history.recent_play_timestamps(now_ms);

        let mut pos_weights = [0.0_f64; FRESHNESS_PREFIX_MAX];
        let mut weight = 1.0_f64;
        for slot in pos_weights.iter_mut().take(prefix_len) {
            *slot = weight;
            weight *= FRESHNESS_POS_DECAY;
        }

        let mut swaps = [0usize; FRESHNESS_PREFIX_MAX];
        let mut best_swaps = [0usize; FRESHNESS_PREFIX_MAX];
        let mut best_score = f64::INFINITY;
        let mut tie_count = 0u64;

        let current_artist = self
            .state
            .current_index
            .and_then(|idx| self.state.queue.get(idx))
            .and_then(primary_artist)
            .map(str::to_owned);

        for _ in 0..FRESHNESS_CANDIDATES {
            for pos in 0..prefix_len {
                let pick = pos + (self.next_random() as usize) % (len - pos);
                swaps[pos] = pick;
                self.shuffle_pool.swap(pos, pick);
            }

            let mut score = 0.0_f64;
            let mut prev_artist: Option<&str> = current_artist.as_deref();
            for pos in 0..prefix_len {
                let track = &self.state.queue[self.shuffle_pool[pos]];
                let pos_weight = pos_weights[pos];
                if let Some(&started_at) = recent.get(&track.id) {
                    let age_hours = (now_ms.saturating_sub(started_at).max(0) as f64) / 3_600_000.0;
                    let recency = 1.0 / (1.0 + age_hours / FRESHNESS_HALF_LIFE_HOURS);
                    score += recency * pos_weight;
                }
                let artist = primary_artist(track);
                if artist.is_some() && artist == prev_artist {
                    score += FRESHNESS_ARTIST_CLUMP_PENALTY * pos_weight;
                }
                prev_artist = artist;
            }

            if score + FRESHNESS_TIE_EPS < best_score {
                best_score = score;
                tie_count = 1;
                best_swaps[..prefix_len].copy_from_slice(&swaps[..prefix_len]);
            } else if (score - best_score).abs() <= FRESHNESS_TIE_EPS {
                tie_count += 1;
                if (self.next_random() % tie_count) == 0 {
                    best_swaps[..prefix_len].copy_from_slice(&swaps[..prefix_len]);
                }
            }

            for pos in (0..prefix_len).rev() {
                self.shuffle_pool.swap(pos, swaps[pos]);
            }
        }

        for pos in 0..prefix_len {
            self.shuffle_pool.swap(pos, best_swaps[pos]);
        }
        for pos in prefix_len..len {
            let pick = pos + (self.next_random() as usize) % (len - pos);
            self.shuffle_pool.swap(pos, pick);
        }
        self.shuffle_pool.reverse();
    }

    /// Remaps existing shuffle-bag indices in place across queue mutations so "up next" order survives.
    fn repair_shuffle_pool(&mut self, remap: impl Fn(usize) -> Option<usize>) {
        self.order_changed();
        if !self.state.shuffle {
            self.shuffle_pool.clear();
            return;
        }
        let length = self.state.queue.len();
        let current = self.state.current_index;
        self.shuffle_pool = std::mem::take(&mut self.shuffle_pool)
            .into_iter()
            .filter_map(remap)
            .filter(|index| *index < length && Some(*index) != current && !self.priority_rows.contains(index))
            .collect();
    }

    /// Uniformly interleaves `added` into `self.shuffle_pool` in O(N + K) time
    /// while preserving the existing pool's relative order.
    fn splice_many_into_shuffle_pool(&mut self, mut added: Vec<usize>) {
        if added.is_empty() {
            return;
        }
        if added.len() == 1 {
            let position = (self.next_random() as usize) % (self.shuffle_pool.len() + 1);
            self.shuffle_pool.insert(position, added[0]);
            return;
        }
        for i in (1..added.len()).rev() {
            let swap = (self.next_random() as usize) % (i + 1);
            added.swap(i, swap);
        }
        let mut old_rem = self.shuffle_pool.len();
        let mut new_rem = added.len();
        self.shuffle_pool.resize(old_rem + new_rem, 0);
        let mut write = old_rem + new_rem;
        while new_rem > 0 {
            write -= 1;
            let pick_new = old_rem == 0
                || ((self.next_random() as usize) % (old_rem + new_rem)) < new_rem;
            if pick_new {
                new_rem -= 1;
                self.shuffle_pool[write] = added[new_rem];
            } else {
                old_rem -= 1;
                self.shuffle_pool[write] = self.shuffle_pool[old_rem];
            }
        }
    }

    fn splice_new_rows_into_shuffle_pool(&mut self, first_new: usize) {
        self.order_changed();
        if !self.state.shuffle {
            self.shuffle_pool.clear();
            return;
        }
        let added: Vec<usize> = (first_new..self.state.queue.len())
            .filter(|&index| self.state.current_index != Some(index) && self.shuffle_pool_eligible(index))
            .collect();
        self.splice_many_into_shuffle_pool(added);
    }

    fn repair_shuffle_pool_for_eligibility(&mut self) {
        self.order_changed();
        if !self.state.shuffle {
            self.shuffle_pool.clear();
            return;
        }
        let eligible: Vec<bool> = (0..self.state.queue.len())
            .map(|index| self.automatic_track_eligible(index))
            .collect();
        let pooled: HashSet<usize> = self.shuffle_pool.iter().copied().collect();
        self.shuffle_pool
            .retain(|index| eligible.get(*index).copied().unwrap_or(false));
        let current = self.state.current_index;
        let added: Vec<usize> = (0..eligible.len())
            .filter(|&index| {
                eligible[index]
                    && Some(index) != current
                    && !self.priority_rows.contains(&index)
                    && !pooled.contains(&index)
            })
            .collect();
        self.splice_many_into_shuffle_pool(added);
    }

    fn next_random(&mut self) -> u64 {
        crate::playlist_queue::next_random(&mut self.random_state)
    }

    fn update_loaded_metadata(&mut self, uri: &str, duration_ms: u32, name: &str) -> bool {
        let mut changed = false;
        for track in &mut self.state.queue {
            if track.uri == uri {
                if track.duration_ms != duration_ms {
                    track.duration_ms = duration_ms;
                    changed = true;
                }
                if track.name != name {
                    track.name = name.to_owned();
                    changed = true;
                }
            }
        }
        if !changed {
            return false;
        }
        self.state.duration_ms = duration_ms;
        self.state.position_ms = self.state.position_ms.min(duration_ms);
        self.rows_changed();
        true
    }

    fn on_player_event(&mut self, event: PlayerEvent) -> bool {
        match event {
            PlayerEvent::PlayRequestIdChanged { .. } => false,
            PlayerEvent::TrackChanged { audio_item, play_request_id } if self.play_request_id == Some(play_request_id) => {
                let Some(index) = self.state.current_index else { return false; };
                if audio_item.uri != self.state.queue[index].uri {
                    return false;
                }
                self.update_loaded_metadata(&audio_item.uri, audio_item.duration_ms, &audio_item.name)
            }
            PlayerEvent::Loading {
                play_request_id,
                track_id,
                position_ms,
            } if self.is_current_event(play_request_id, &track_id) => {
                let previous_position = self.state.position_ms;
                let had_error = self.state.error.is_some();
                self.loading_failed = false;
                self.update_position(position_ms);
                self.loop_jump_pending = false;
                // Keep retry banner visible until real audio arrives.
                if !self.failure_retried && self.key_retries == 0 {
                    self.clear_error();
                }
                self.state.position_ms != previous_position
                    || had_error != self.state.error.is_some()
            }
            PlayerEvent::Playing {
                play_request_id,
                track_id,
                position_ms,
            } if self.is_current_event(play_request_id, &track_id) => {
                if !self.state.playing {
                    return false;
                }
                self.loading_failed = false;
                self.loop_jump_pending = false;
                if let Some(index) = self.state.current_index {
                    if let Some(track) = self.state.queue.get(index).cloned() {
                        self.start_listening(&track);
                    }
                }
                let was_failed = self.state.error.is_some();
                self.update_player_position(position_ms);
                self.clear_error();
                was_failed
            }
            // Pause already captured the consumer clock synchronously; ignore delayed decoder echoes.
            PlayerEvent::Paused {
                play_request_id,
                track_id,
                ..
            } if self.is_current_event(play_request_id, &track_id) => false,
            PlayerEvent::PositionChanged {
                play_request_id,
                track_id,
                position_ms,
            }
            | PlayerEvent::PositionCorrection {
                play_request_id,
                track_id,
                position_ms,
            }
            | PlayerEvent::Seeked {
                play_request_id,
                track_id,
                position_ms,
            } if self.is_current_event(play_request_id, &track_id) => {
                let previous_position = self.state.position_ms;
                self.update_player_position(position_ms);
                self.state.position_ms != previous_position
            }
            PlayerEvent::EndOfTrack {
                play_request_id,
                track_id,
                decoder_revision,
            } if decoder_revision == self.audio_revision && self.is_current_event(play_request_id, &track_id) => {
                if !self.end_of_track_is_genuine() {
                    eprintln!(
                        "transport: {track_id} ended at {} ms of {} ms having produced {}; treating it as a failed load",
                        self.state.position_ms,
                        self.state.duration_ms,
                        if self.current_load_produced_audio { "audio" } else { "no audio at all" },
                    );
                    return self.fail_current_load(track_id);
                }
                if let Some(loop_range) = self
                    .current_loop()
                    .filter(|loop_range| self.loop_pass < loop_range.play_count)
                {
                    if self.loop_jump_pending {
                        let start_playing = self.state.playing;
                        self.update_position(loop_range.start_ms);
                        if let Err(error) = self.load_current_at_loop_pass(start_playing) {
                            self.state.playing = false;
                            self.state.error = Some(error);
                        }
                        return true;
                    }
                    self.loop_decoder_eof = true;
                    return false;
                }
                if let Err(error) = self.advance_with_current_skip(true, false, false) {
                    self.state.playing = false;
                    self.state.error = Some(error);
                }
                true
            }
            PlayerEvent::Unavailable {
                play_request_id,
                track_id,
            } if self.is_current_event(play_request_id, &track_id) => {
                self.fail_current_load(track_id)
            }
            PlayerEvent::AudioKeyUnavailable {
                play_request_id,
                track_id,
                failure,
            } if self.is_current_event(play_request_id, &track_id) => {
                self.hold_current_for_key(play_request_id, track_id, failure)
            }
            // Failed preload carries the current play_request_id with the preloaded track_id.
            PlayerEvent::Unavailable {
                play_request_id,
                track_id,
            } if self.play_request_id == Some(play_request_id) => {
                let burst = self.record_unavailable(Instant::now());
                eprintln!(
                    "transport: preload failed for {track_id} ({} in this run); holding further preloads back",
                    burst.consecutive,
                );
                false
            }
            PlayerEvent::Stopped {
                play_request_id,
                track_id,
            } if self.is_current_event(play_request_id, &track_id) => {
                self.finalize_listening(false);
                std::mem::replace(&mut self.state.playing, false)
            }
            event @ (PlayerEvent::Playing { .. }
            | PlayerEvent::Paused { .. }
            | PlayerEvent::EndOfTrack { .. }
            | PlayerEvent::Stopped { .. }
            | PlayerEvent::Unavailable { .. }
            | PlayerEvent::AudioKeyUnavailable { .. }) => {
                eprintln!(
                    "transport: ignored {event:?}; engine holds play request {:?}",
                    self.play_request_id
                );
                false
            }
            _ => false,
        }
    }

    fn is_current_event(&self, play_request_id: u64, uri: &SpotifyUri) -> bool {
        if self.play_request_id != Some(play_request_id) {
            return false;
        }
        let Some(index) = self.state.current_index else {
            return false;
        };
        let Some(track) = self.state.queue.get(index) else {
            return false;
        };
        uri.to_uri().is_ok_and(|value| value == track.uri)
    }

    fn shutdown_playback(&mut self) {
        self.cancel_cache_evictions();
        self.finalize_all_listening(false);
        self.spotify_listening.logout();
        audio::set_listening_counter(self.audio_revision, None);
        self.stop_playback_handles();
    }

    fn stop_playback_handles(&mut self) {
        self.detach_player();
        self.recent_unavailable.clear();
        if let Some(session) = self.session.take() {
            session.shutdown();
        }
    }

    /// Drops the installed player while preserving session, queue, and playhead.
    fn detach_player(&mut self) {
        self.tick_position();
        self.audio_probe_generation = None;
        crate::audio::pause_output();
        if let Some(player) = self.player.take() {
            player.stop();
        }
        self.player_generation = None;
        self.invalidate_audio_signals();
        self.reset_load_state(self.state.current_index.is_some());
        self.recent_track_changes.clear();
        self.mixer = None;
    }
}

/// Stops and drops a retired `Player` off the Tokio command loop so its thread join never stalls workers.
fn retire_player_off_thread(player: Arc<Player>) {
    player.stop();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || drop(player));
    } else {
        std::thread::spawn(move || drop(player));
    }
}

fn fill_queue_context(queue: &mut [TrackRef], fallback: &str) {
    let fallback = fallback.trim();
    if fallback.is_empty() {
        return;
    }
    for track in queue {
        if track.context.trim().is_empty() {
            track.context = fallback.to_owned();
        }
    }
}

fn with_preview_edit(
    mut track: TrackRef,
    cuts: Vec<TimeRange>,
    loop_range: Option<LoopRange>,
) -> Result<TrackRef, String> {
    if !matches!(parse_track_uri(&track)?, SpotifyUri::Track { .. }) {
        return Err("podcast episodes cannot have song edits".to_owned());
    }
    let edit = TrackEdit { cuts, loop_range };
    validate_definition(&track.id, track.duration_ms, &edit.cuts, edit.loop_range)?;
    track.effective_edit = Some(edit);
    Ok(track)
}

fn parse_track_uri(track: &TrackRef) -> Result<SpotifyUri, String> {
    let uri = SpotifyUri::from_uri(&track.uri)
        .map_err(|error| format!("invalid Spotify audio URI '{}': {error}", track.uri))?;
    if !matches!(&uri, SpotifyUri::Track { .. } | SpotifyUri::Episode { .. }) {
        return Err(format!(
            "queue item is not a Spotify audio URI: {}",
            track.uri
        ));
    }
    Ok(uri)
}

fn playable_track_uri(track: &TrackRef) -> Result<SpotifyUri, String> {
    if track.unavailable {
        return Err(track
            .unavailable_reason
            .clone()
            .unwrap_or_else(|| "this track is permanently unavailable".to_owned()));
    }
    parse_track_uri(track)
}

fn automatic_playlist_id(context: &str) -> Option<&str> {
    let playlist_id = context.strip_prefix("playlist:")?;
    (!playlist_id.trim().is_empty()).then_some(playlist_id)
}

fn automatic_track_eligible(store: &TrackEditStore, track: &TrackRef) -> bool {
    if track.unavailable {
        return false;
    }
    let Some(playlist_id) = automatic_playlist_id(&track.context) else {
        return true;
    };
    !store
        .is_excluded(playlist_id, &track.id)
        .is_ok_and(|excluded| excluded)
}

fn find_wrapping(len: usize, start: usize, mut pred: impl FnMut(usize) -> bool) -> Option<usize> {
    (start..len).find(|&i| pred(i)).or_else(|| (0..start.min(len)).find(|&i| pred(i)))
}

#[cfg(test)]
fn first_automatic_from(queue: &[TrackRef], start: usize, store: &TrackEditStore) -> Option<usize> {
    (start..queue.len()).find(|&i| automatic_track_eligible(store, &queue[i]))
}

fn first_automatic_wrapping(queue: &[TrackRef], start: usize, store: &TrackEditStore) -> Option<usize> {
    find_wrapping(queue.len(), start, |i| automatic_track_eligible(store, &queue[i]))
}

#[cfg(test)]
fn sequential_automatic_index(
    queue: &[TrackRef],
    current: usize,
    repeat: RepeatMode,
    store: &TrackEditStore,
) -> Option<usize> {
    if repeat == RepeatMode::Context {
        find_wrapping(queue.len(), current.saturating_add(1), |i| {
            automatic_track_eligible(store, &queue[i])
        })
    } else {
        first_automatic_from(queue, current.saturating_add(1), store)
    }
}

fn first_available_from(queue: &[TrackRef], start: usize) -> Option<usize> {
    (start..queue.len()).find(|&i| !queue[i].unavailable)
}

fn first_available_wrapping(queue: &[TrackRef], start: usize) -> Option<usize> {
    find_wrapping(queue.len(), start, |i| !queue[i].unavailable)
}

fn audio_stalled_message() -> String {
    "the audio output stopped responding; playback resumes by itself when an output device is \
     available"
        .to_owned()
}

fn audio_unavailable_is_news(previous: Option<&str>, message: &str) -> bool {
    previous != Some(message)
}

fn remap_current_index_after_move(current: usize, from: usize, to: usize) -> usize {
    if current == from {
        to
    } else if from < current && to >= current {
        current - 1
    } else if from > current && to <= current {
        current + 1
    } else {
        current
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashSet, VecDeque};
    use std::path::PathBuf;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::time::{Duration, Instant};

    use super::{
        AUDIO_BLOCKED_PROBE_BACKOFF_MAX, AUDIO_PROBE_BACKOFF_MAX, AUDIO_PROBE_BACKOFF_MIN,
        AudioKeyFailure, AudioSignal, AuthFailure, AuthSignal, ConnectedSession, Engine,
        EngineCommand as Command, EngineEvent, KEY_RETRY_LADDER, KEY_RETRY_LIMIT,
        LEGACY_AUDIO_KEY_REFUSED_MESSAGE, LOAD_RETRY_BACKOFF, PRELOAD_WATERMARK_MS,
        PlaybackHandles, PlaybackSpeeds, PlaybackState, PlayerSignal, PublishedPlaybackState,
        QueueKind, QueueNavigation, RECONNECT_BACKOFF_MAX, RECONNECT_BACKOFF_MIN,
        TRACK_CHANGE_BURST_WINDOW, TRACK_CHANGE_MIN_INTERVAL, UNAVAILABLE_BURST_WINDOW,
        UNAVAILABLE_STOP_LIMIT, VOLUME_PERSIST_QUIET, audio_unavailable_is_news,
        automatic_track_eligible, first_automatic_from, first_automatic_wrapping,
        first_available_from, first_available_wrapping, remap_current_index_after_move,
        sequential_automatic_index, with_preview_edit,
    };
    use crate::audio::{self, OutputError};
    use crate::auth::{PREMIUM_REQUIRED_MESSAGE, PlaybackError, create_playback, percent_to_volume};
    use crate::customization::TrackEditStore;
    use crate::playlist_queue::PlaylistOrigins;
    use crate::spotify_listening::LoadId;
    use crate::types::{
        AuthState, HistoryEntry as HistoryItem, HistoryQuery, LoopRange, RepeatMode, TimeRange,
        Track as TrackRef, TrackEdit,
    };
    use librespot_core::SpotifyUri;
    use librespot_playback::audio_backend::{Sink, SinkResult};
    use librespot_playback::config::PlayerConfig;
    use librespot_playback::convert::Converter;
    use librespot_playback::decoder::AudioPacket;
    use librespot_playback::mixer::{Mixer, MixerConfig, NoOpVolume, softmixer::SoftMixer};
    use librespot_playback::player::{Player, PlayerEvent};
    use tokio::sync::mpsc;

    type EventLog = Arc<std::sync::Mutex<mpsc::UnboundedReceiver<EngineEvent>>>;

    /// RAII temporary directory used across all engine tests requiring disk state.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let ordinal = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "renderer-engine-{prefix}-{}-{nanos}-{ordinal}",
                std::process::id(),
            ));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn drain_events(log: &EventLog) -> Vec<EngineEvent> {
        let mut rx = log.lock().expect("event log lock");
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn captured_states(log: &EventLog) -> Vec<(PublishedPlaybackState, Vec<String>, Vec<String>)> {
        drain_events(log)
            .into_iter()
            .map(|event| match event {
                EngineEvent::State { state, cached_ids, uncached_ids } => {
                    (state, cached_ids, uncached_ids)
                }
                other => panic!("expected state event, got {other:?}"),
            })
            .collect()
    }

    fn no_path_cache() -> librespot_core::cache::Cache {
        librespot_core::cache::Cache::new(
            None::<PathBuf>,
            None::<PathBuf>,
            None::<PathBuf>,
            None,
        )
        .expect("cache with no paths")
    }

    fn device_present() -> audio::SinkOpener {
        Arc::new(|_| Ok(Box::new(TestSink)))
    }

    fn device_always_present() -> audio::DevicePresence {
        Arc::new(|| true)
    }

    fn test_engine() -> (Engine, EventLog) {
        test_engine_in(PathBuf::new())
    }

    fn test_engine_in(state_directory: PathBuf) -> (Engine, EventLog) {
        test_engine_with_audio(state_directory, device_present(), device_always_present())
    }

    fn test_engine_with_audio(
        state_directory: PathBuf,
        audio_device: audio::SinkOpener,
        audio_device_present: audio::DevicePresence,
    ) -> (Engine, EventLog) {
        test_engine_with_cache(
            state_directory,
            no_path_cache(),
            audio_device,
            audio_device_present,
        )
    }

    fn test_engine_with_cache(
        state_directory: PathBuf,
        cache: librespot_core::cache::Cache,
        audio_device: audio::SinkOpener,
        audio_device_present: audio::DevicePresence,
    ) -> (Engine, EventLog) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Engine::new(
                tx,
                cache,
                PathBuf::new(),
                PathBuf::new(),
                state_directory,
                false,
                audio_device,
                audio_device_present,
                false,
            ),
            Arc::new(std::sync::Mutex::new(rx)),
        )
    }

    struct TestSink;

    impl Sink for TestSink {
        fn write(&mut self, _: librespot_playback::decoder::AudioPacketPosition, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct TestAudioDevice {
        present: AtomicBool,
        asked: AtomicUsize,
        opened: AtomicUsize,
    }

    impl TestAudioDevice {
        fn absent() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn present() -> Arc<Self> {
            let device = Arc::new(Self::default());
            device.plug_in();
            device
        }

        fn plug_in(&self) {
            self.present.store(true, Ordering::Release);
        }

        fn unplug(&self) {
            self.present.store(false, Ordering::Release);
        }

        fn opened(&self) -> usize {
            self.opened.load(Ordering::Acquire)
        }

        fn asked(&self) -> usize {
            self.asked.load(Ordering::Acquire)
        }

        fn opener(self: &Arc<Self>) -> audio::SinkOpener {
            let device = Arc::clone(self);
            Arc::new(move |_| {
                device.asked.fetch_add(1, Ordering::AcqRel);
                if !device.present.load(Ordering::Acquire) {
                    return Err(OutputError::NoDeviceAvailable);
                }
                device.opened.fetch_add(1, Ordering::AcqRel);
                Ok(Box::new(TestSink))
            })
        }

        fn presence(self: &Arc<Self>) -> audio::DevicePresence {
            let device = Arc::clone(self);
            Arc::new(move || device.present.load(Ordering::Acquire))
        }
    }

    struct SinkProbe {
        alive: Arc<AtomicBool>,
    }

    struct ProbeSink {
        alive: Arc<AtomicBool>,
    }

    impl SinkProbe {
        fn new() -> Self {
            Self { alive: Arc::new(AtomicBool::new(true)) }
        }

        fn sink(&self) -> ProbeSink {
            ProbeSink { alive: Arc::clone(&self.alive) }
        }

        fn is_alive(&self) -> bool {
            self.alive.load(Ordering::Acquire)
        }
    }

    impl Sink for ProbeSink {
        fn start(&mut self) -> SinkResult<()> { Ok(()) }
        fn stop(&mut self) -> SinkResult<()> { Ok(()) }
        fn write(&mut self, _: librespot_playback::decoder::AudioPacketPosition, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            Ok(())
        }
    }

    impl Drop for ProbeSink {
        fn drop(&mut self) {
            self.alive.store(false, Ordering::Release);
        }
    }

    fn probe_player(probe: &SinkProbe) -> (Arc<Player>, librespot_core::Session) {
        let session = librespot_core::Session::new(librespot_core::SessionConfig::default(), None);
        let sink = probe.sink();
        let player = Player::new(
            PlayerConfig::default(),
            session.clone(),
            Box::new(NoOpVolume),
            move || Box::new(sink),
        );
        (player, session)
    }

    fn playback_handles(player: Arc<Player>) -> PlaybackHandles {
        let events = player.get_player_event_channel();
        PlaybackHandles {
            player,
            events,
            mixer: Arc::new(SoftMixer::open(MixerConfig::default()).expect("software mixer")),
            volume_percent: 50,
        }
    }

    fn connected_handles(player: Arc<Player>, session: librespot_core::Session) -> ConnectedSession {
        ConnectedSession {
            session,
            playback: Ok(playback_handles(player)),
            is_premium: true,
        }
    }

    fn track_ref() -> TrackRef {
        TrackRef {
            id: "0123456789ABCDEFGHIJKL".to_owned(),
            uri: "spotify:track:0123456789ABCDEFGHIJKL".to_owned(),
            ..TrackRef::default()
        }
    }

    fn track_uri() -> SpotifyUri {
        SpotifyUri::from_uri("spotify:track:0123456789ABCDEFGHIJKL").expect("valid track uri")
    }

    fn track_ended(engine: &Engine, play_request_id: u64) -> PlayerEvent {
        PlayerEvent::EndOfTrack {
            play_request_id,
            track_id: track_uri(),
            decoder_revision: engine.audio_revision,
        }
    }

    fn playback_state(duration_ms: u32) -> PlaybackState {
        PlaybackState {
            ready: true,
            auth_state: AuthState::Ready,
            auth_url: None,
            playing: false,
            position_ms: 0,
            duration_ms,
            volume: 50,
            shuffle: false,
            repeat: RepeatMode::Off,
            speeds: PlaybackSpeeds::NORMAL,
            current_index: Some(0),
            queue: vec![TrackRef { duration_ms, ..track_ref() }],
            error: None,
        }
    }

    fn two_track_state() -> PlaybackState {
        let mut state = playback_state(240_000);
        state.queue.push(TrackRef {
            id: "0123456789ABCDEFGHIJKM".to_owned(),
            uri: "spotify:track:0123456789ABCDEFGHIJKM".to_owned(),
            duration_ms: 180_000,
            ..TrackRef::default()
        });
        state
    }

    fn five_track_state() -> PlaybackState {
        let mut state = playback_state(240_000);
        for suffix in ['M', 'N', 'P', 'Q'] {
            let id = format!("0123456789ABCDEFGHIJK{suffix}");
            state.queue.push(TrackRef {
                uri: format!("spotify:track:{id}"),
                id,
                duration_ms: 180_000,
                ..TrackRef::default()
            });
        }
        state
    }

    fn edited_playback_state(
        duration_ms: u32,
        cuts: Vec<TimeRange>,
        loop_range: Option<LoopRange>,
    ) -> PlaybackState {
        let mut state = playback_state(duration_ms);
        state.queue[0].id = "0123456789ABCDEFGHIJKL".to_owned();
        state.queue[0].duration_ms = duration_ms;
        state.queue[0].effective_edit = Some(TrackEdit { cuts, loop_range });
        state
    }

    fn range(start_ms: u32, end_ms: u32) -> TimeRange {
        TimeRange { start_ms, end_ms }
    }

    fn loop_range(start_ms: u32, end_ms: u32, play_count: u32) -> LoopRange {
        LoopRange { start_ms, end_ms, play_count }
    }

    fn playing_engine() -> Engine {
        let (mut engine, _) = test_engine();
        engine.state = playback_state(240_000);
        engine.play_request_id = Some(7);
        engine
    }

    fn engine_with_player() -> (Engine, SinkProbe, EventLog) {
        let probe = SinkProbe::new();
        let (player, session) = probe_player(&probe);
        let (mut engine, events) = test_engine();
        engine.state = playback_state(240_000);
        engine.play_request_id = Some(7);
        engine.player = Some(player);
        engine.session = Some(session);
        (engine, probe, events)
    }

    #[tokio::test(start_paused = true)]
    async fn playlist_queue_duplicate_jump_preview_detour_and_exact_resume() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        engine.track_edits = TrackEditStore::in_memory();
        engine.state.shuffle = true;
        engine.state.repeat = RepeatMode::Track;
        let (auth, _) = mpsc::unbounded_channel();
        let mut rows = five_track_state().queue;
        rows[0].added_at = Some(42);
        let mut duplicate = rows[0].clone();
        duplicate.name = "second occurrence".to_owned();
        rows.push(duplicate.clone());
        let song = duplicate.id.clone();
        engine.save_track_edit(song.clone(), 240_000, vec![range(1_000, 4_000)],
            Some(loop_range(20_000, 50_000, 3))).unwrap();
        engine.set_playlist_track_edit_enabled("mix", &song, true).unwrap();
        assert_eq!(engine.process_command(Command::PlayPlaylistQueue {
            queue: rows, index: 1, context: "playlist:mix".to_owned(),
            automatic_start: false, force_shuffle: false, occurrences: None, start_playing: true,
        }, &auth).await, Ok(true));
        let outgoing_plan = engine.upcoming_indices();
        assert_eq!(engine.process_command(Command::JumpPlaylistRow {
            context: "playlist:mix".to_owned(), track: duplicate.clone(), occurrence: 1, start_playing: true,
        }, &auth).await, Ok(true));
        assert_eq!(engine.current_track().unwrap().name, "second occurrence");
        let plan: Vec<_> = outgoing_plan.into_iter().filter(|&index| index != 5).collect();
        assert_eq!(engine.upcoming_indices(), plan);
        engine.update_position(25_000);
        engine.loop_pass = 2;

        assert_eq!(engine.process_command(Command::PreviewTrackEdit {
            track: duplicate.clone(), cuts: vec![range(70_000, 80_000)], loop_range: None,
            position_ms: 10_000, preview_lease_id: 7,
        }, &auth).await, Ok(true));
        let restore = |preview_lease_id| Command::RestoreQueue {
            queue: Vec::new(), index: 0, position_ms: 0, context: String::new(),
            preview_lease_id, only_if_preview: true, resume_playing: false, automatic_start: false,
        };
        assert_eq!(engine.process_command(restore(6), &auth).await, Ok(false));
        assert_eq!(engine.process_command(restore(7), &auth).await, Ok(true));
        assert_eq!(engine.playlist_queue_status("mix"), "active");
        assert_eq!(engine.current_track().unwrap().name, "second occurrence");
        assert_eq!(engine.upcoming_indices(), plan);
        assert_eq!((engine.transport_position_and_duration().0, engine.loop_pass), (22_000, 2));
        assert!(!engine.state.playing);

        duplicate.name = "newly added copy".to_owned();
        assert_eq!(engine.process_command(Command::JumpPlaylistRow {
            context: "playlist:mix".to_owned(), track: duplicate, occurrence: 2, start_playing: true,
        }, &auth).await, Ok(true));
        assert_eq!(engine.current_track().unwrap().name, "newly added copy");
        assert_eq!(engine.playlist_queue_status("mix"), "saved");
        assert_eq!(engine.state.queue.len(), 1);
        assert!(engine.advance(true).unwrap());
        assert!(!engine.state.playing, "the detour must stop even with Repeat Track");
        assert!(engine.state.shuffle);
        assert_eq!(engine.state.repeat, RepeatMode::Track);
        assert_eq!(engine.process_command(Command::JumpPlaylistRow {
            context: "playlist:mix".to_owned(), track: track_ref(), occurrence: 0, start_playing: true,
        }, &auth).await, Ok(false));

        engine.save_track_edit(song, 240_000, vec![range(1_000, 11_000)],
            Some(loop_range(20_000, 50_000, 3))).unwrap();
        assert_eq!(engine.process_command(Command::ResumePlaylistQueue {
            playlist_id: "mix".to_owned(), members: None, start_playing: true,
        }, &auth).await, Ok(true));
        assert_eq!(engine.current_track().unwrap().name, "second occurrence");
        assert_eq!(engine.upcoming_indices(), plan);
        assert_eq!((engine.transport_position_and_duration().0, engine.loop_pass), (15_000, 2));
        engine.seek_transport(0).unwrap();
        engine.previous().unwrap();
        assert_eq!(engine.state.current_index, Some(1), "Previous follows the original run's history");
        engine.play_only_track(track_ref(), "search:detour").unwrap();
        assert_eq!(engine.resume_playlist_queue("mix", Some(&[])).await, Ok(false));
        assert_eq!(engine.playlist_queue_status("mix"), "none");
        assert_eq!(engine.current_context(), "search:detour");
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn playlist_queue_membership_and_exclusions_filter_without_reordering_the_run() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        engine.track_edits = TrackEditStore::in_memory();
        engine.state.shuffle = true;
        let mut rows = five_track_state().queue;
        for (index, row) in rows.iter_mut().enumerate() {
            row.name = format!("playlist row {index}");
            row.cached = true;
            row.added_at = Some(42);
        }
        let mut duplicate = rows[0].clone();
        duplicate.name = "deleted duplicate".to_owned();
        let mut members = rows.iter().rev().map(|row| (row.uri.clone(), row.added_at)).collect::<Vec<_>>();
        let mut manual = rows[0].clone();
        manual.name = "manual occurrence".to_owned();
        manual.context = "album:another".to_owned();
        let independent = TrackRef {
            id: "0123456789ABCDEFGHIJKR".to_owned(),
            uri: "spotify:track:0123456789ABCDEFGHIJKR".to_owned(),
            duration_ms: 90_000,
            ..TrackRef::default()
        };
        members.insert(0, (independent.uri.clone(), independent.added_at));
        members.push((rows[0].uri.clone(), Some(99)));
        rows.push(duplicate);
        engine.play_playlist_queue(rows, 5, "playlist:mix".to_owned(), false, false, None, true).unwrap();
        engine.move_queue(5, 0).unwrap();
        engine.add_queue(manual, String::new()).unwrap();
        assert_eq!(engine.current_track().unwrap().name, "deleted duplicate");
        let plan = engine.upcoming_indices();
        let skip = plan.iter().copied().find(|&index| {
            engine.state.queue[index].context == "playlist:mix" && index > 1
        }).unwrap();
        let excluded = engine.state.queue[skip].id.clone();
        let expected = plan.iter().copied().filter(|&index| index != skip)
            .map(|index| engine.state.queue[index].name.clone()).collect::<Vec<_>>();
        engine.update_position(81_000);
        engine.play_only_track(independent, "playlist:another").unwrap();
        assert_eq!(engine.playlist_queue_status("another"), "detour");
        engine.set_playlist_track_excluded("mix", &excluded, true).unwrap();
        assert_eq!(engine.resume_playlist_queue("mix", Some(&members)).await, Ok(true));
        assert_eq!(engine.current_track().unwrap().name, expected[0].as_str());
        assert_eq!(engine.transport_position_and_duration().0, 0);
        let upcoming = engine.upcoming_indices().into_iter()
            .map(|index| engine.state.queue[index].name.as_str()).collect::<Vec<_>>();
        assert_eq!(upcoming, expected[1..].iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(engine.state.queue.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            ["playlist row 0", "playlist row 1", "playlist row 2", "playlist row 3", "playlist row 4", "manual occurrence"]);
        assert!(!engine.state.queue.iter().any(|row| row.cached));
        while !engine.upcoming_indices().is_empty() {
            engine.advance_with_current_skip(false, false, true).unwrap();
        }
        assert!(engine.advance(true).unwrap());
        assert_eq!(engine.playlist_queue_status("mix"), "none");
        assert_eq!(engine.resume_playlist_queue("mix", None).await, Ok(false));
        assert!(!engine.state.playing);
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn playlist_queue_keeps_unskipped_rows_and_repeats_after_removing_the_final_cursor() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        engine.track_edits = TrackEditStore::in_memory();
        let rows = two_track_state().queue;
        let (first, last) = (rows[0].clone(), rows[1].clone());
        engine.set_playlist_track_excluded("mix", &last.id, true).unwrap();
        engine.state.repeat = RepeatMode::Context;
        engine.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), true, true, None, true).unwrap();
        assert_eq!(engine.current_track().unwrap().id, first.id);
        assert!(engine.upcoming_indices().is_empty());
        engine.set_playlist_track_excluded("mix", &last.id, false).unwrap();
        assert_eq!(engine.upcoming_indices(), [1]);

        engine.save_track_edit(last.id.clone(), last.duration_ms, vec![range(0, 7_000)], None).unwrap();
        engine.set_playlist_track_edit_enabled("mix", &last.id, true).unwrap();
        engine.advance_with_current_skip(false, false, true).unwrap();
        assert_eq!(engine.current_track().unwrap().id, last.id);
        assert_eq!(engine.state.position_ms, 7_000, "a newly enabled cut applies at automatic advance");
        assert!(engine.upcoming_indices().is_empty());

        engine.play_only_track(first.clone(), "search:detour").unwrap();
        assert!(engine.resume_playlist_queue("mix", Some(&[(first.uri.clone(), first.added_at)])).await.unwrap());
        assert_eq!(engine.current_track().unwrap().id, first.id);
        assert_eq!(engine.state.position_ms, 0, "the only retained song starts a new repeat-all lap");
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn removing_current_playlist_row_starts_the_successor_after_its_new_intro_cut() {
        let (mut engine, _probe, events) = engine_with_player();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        engine.track_edits = TrackEditStore::in_memory();
        let rows = two_track_state().queue;
        let successor = rows[1].clone();
        engine.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), false, false, None, true).unwrap();
        engine.save_track_edit(successor.id.clone(), successor.duration_ms, vec![range(0, 7_000)], None).unwrap();
        engine.set_playlist_track_edit_enabled("mix", &successor.id, true).unwrap();

        let (auth, _) = mpsc::unbounded_channel();
        assert_eq!(engine.process_command(Command::RemoveQueue { index: 0 }, &auth).await, Ok(true));
        assert_eq!(engine.state.position_ms, 7_000);
        engine.emit_state().unwrap();
        let state = captured_states(&events).pop().unwrap().0;
        assert_eq!(state.current_uri, successor.uri);
        assert!(state.playing);
        assert_eq!((state.position_ms, state.duration_ms), (0, successor.duration_ms - 7_000));
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn resuming_a_playlist_bookmark_at_eof_rolls_over_to_the_next_lap() {
        for (shuffle, single_eligible) in [(false, true), (true, true), (true, false)] {
            let (mut engine, _probe, _events) = engine_with_player();
            engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
            engine.track_edits = TrackEditStore::in_memory();
            let rows = two_track_state().queue;
            let expected = rows[0].uri.clone();
            if single_eligible {
                engine.set_playlist_track_excluded("mix", &rows[1].id, true).unwrap();
            }
            engine.state.repeat = RepeatMode::Context;
            engine.state.shuffle = shuffle;
            engine.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), false, false, None, true).unwrap();
            if !single_eligible {
                engine.advance(false).unwrap();
                assert_ne!(engine.current_track().unwrap().uri, expected);
                let metadata = engine.queue_metadata(None).unwrap();
                assert!(metadata.upcoming.is_empty() && !metadata.repeat_current_on_eof);
            }
            engine.update_position(engine.state.duration_ms);
            let detour = contextual_track(QUEUE_IDS[0], "search:detour");
            engine.play_only_track(detour, "search:detour").unwrap();
            // With both rows included, the old refill could draw row 1 (the already-finished row).
            engine.random_state = 1;
            assert_eq!(engine.resume_playlist_queue("mix", None).await, Ok(true));
            assert_eq!(engine.current_track().unwrap().uri, expected);
            assert_eq!(engine.state.position_ms, 0);
            engine.shutdown();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn previous_keeps_a_skipped_departure_available_for_later_unskip() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        engine.track_edits = TrackEditStore::in_memory();
        let rows = two_track_state().queue;
        let next = rows[1].clone();
        engine.state.shuffle = true;
        engine.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), false, false, None, true).unwrap();
        engine.advance(false).unwrap();
        assert_eq!(engine.current_track().unwrap().uri, next.uri);

        engine.set_playlist_track_excluded("mix", &next.id, true).unwrap();
        engine.previous().unwrap();
        assert_eq!(engine.state.current_index, Some(0));
        assert!(engine.queue_metadata(None).unwrap().upcoming.is_empty());
        engine.set_playlist_track_excluded("mix", &next.id, false).unwrap();
        engine.advance(false).unwrap();
        assert_eq!(engine.state.current_index, Some(1));
        assert!(engine.state.playing);
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn shuffled_cursor_consumes_playable_visits_but_leaves_skipped_rows_in_order() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        engine.track_edits = TrackEditStore::in_memory();
        let rows = five_track_state().queue;
        engine.state.shuffle = true;
        engine.random_state = 1;
        engine.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), false, false, None, false).unwrap();
        let order = engine.queue_metadata(None).unwrap().upcoming;
        let skipped = [&engine.state.queue[order[0]], &engine.state.queue[order[1]]]
            .map(|row| row.id.clone());
        for id in &skipped {
            engine.set_playlist_track_excluded("mix", id, true).unwrap();
        }

        engine.set_queue_cursor_mode(order[3], 8_000, true).unwrap();
        assert_eq!((engine.state.current_index, engine.state.position_ms), (Some(order[3]), 8_000));
        for id in &skipped {
            engine.set_playlist_track_excluded("mix", id, false).unwrap();
        }
        assert_eq!(engine.queue_metadata(None).unwrap().upcoming, &order[..2]);
        engine.seek_transport(0).unwrap();
        engine.previous().unwrap();
        assert_eq!(engine.state.current_index, Some(order[2]));
        engine.shutdown();
    }

    #[test]
    fn shuffled_cursor_next_keeps_excluded_draws_in_their_original_order() {
        let (mut engine, _) = test_engine();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        engine.track_edits = TrackEditStore::in_memory();
        engine.state.shuffle = true;
        engine.state.repeat = RepeatMode::Track;
        let rows = five_track_state().queue;
        engine.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), false, false, None, false).unwrap();
        let order = engine.queue_metadata(None).unwrap().upcoming;
        let skipped = [order[0], order[2]].map(|index| engine.state.queue[index].id.clone());
        for id in &skipped {
            engine.set_playlist_track_excluded("mix", id, true).unwrap();
        }

        engine.set_queue_cursor_mode(order[1], 8_000, true).unwrap();
        assert_eq!((engine.state.current_index, engine.state.position_ms), (Some(order[1]), 8_000));
        assert_eq!(engine.history, [0]);
        assert_eq!(engine.queue_metadata(None).unwrap().upcoming, [order[3]]);
        for id in &skipped {
            engine.set_playlist_track_excluded("mix", id, false).unwrap();
        }
        assert_eq!(engine.queue_metadata(None).unwrap().upcoming, [order[0], order[2], order[3]]);
    }

    #[test]
    fn shuffled_cursor_last_draw_refills_from_the_new_current_row() {
        let (mut engine, _) = test_engine();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        engine.track_edits = TrackEditStore::in_memory();
        engine.state.shuffle = true;
        engine.state.repeat = RepeatMode::Context;
        let rows = two_track_state().queue;
        let first = rows[0].id.clone();
        engine.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), false, false, None, false).unwrap();
        engine.set_playlist_track_excluded("mix", &first, true).unwrap();

        engine.set_queue_cursor_mode(1, 0, true).unwrap();
        let metadata = engine.queue_metadata(None).unwrap();
        assert!(metadata.upcoming.is_empty() && metadata.repeat_current_on_eof);
        engine.set_queue_cursor_mode(1, 7_000, true).unwrap();
        assert_eq!(engine.history, [0]);
        engine.set_playlist_track_excluded("mix", &first, false).unwrap();
        let metadata = engine.queue_metadata(None).unwrap();
        assert_eq!(metadata.upcoming, [0]);
        assert!(!metadata.repeat_current_on_eof);
    }

    #[tokio::test(start_paused = true)]
    async fn enabling_shuffle_repeat_all_reseeds_an_exhausted_non_singleton_lap() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        let rows = two_track_state().queue;
        engine.state.shuffle = true;
        engine.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), false, false, None, false).unwrap();
        engine.set_queue_cursor_mode(1, 0, true).unwrap();
        assert!(engine.queue_metadata(None).unwrap().upcoming.is_empty());

        engine.set_repeat(RepeatMode::Context).unwrap();
        let metadata = engine.queue_metadata(None).unwrap();
        assert_eq!(metadata.upcoming, [0]);
        assert!(!metadata.repeat_current_on_eof);
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn playlist_queue_restarts_are_account_scoped_lru_and_generic_restore_cannot_replace_them() {
        let scratch = TempDir::new("playlist-checkpoints");
        let root = scratch.path().join("playlists");
        let playlist_rows = || two_track_state().queue;
        let (mut engine, _probe, _events) = engine_with_player();
        engine.playlist_checkpoints = crate::playlist_queue::PlaylistCheckpoints::new(root.clone());
        engine.playlist_checkpoints.set_account(Some("Listener".to_owned()));
        engine.load_playlist_checkpoints().await;
        for number in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 10] {
            engine.play_playlist_queue(playlist_rows(), 1, format!("playlist:p{number}"), false, number == 1, None, true).unwrap();
            engine.update_position(20_000 + number * 1_000);
            if number == 1 {
                assert!(!engine.playlist_checkpoints.get_loaded("p0").unwrap().shuffle);
            }
        }
        engine.shutdown();
        engine.flush_playlist_checkpoints().await.unwrap();

        let (mut reopened, _probe, _events) = engine_with_player();
        reopened.playlist_checkpoints = crate::playlist_queue::PlaylistCheckpoints::new(root.clone());
        reopened.playlist_checkpoints.set_account(Some("listener".to_owned()));
        reopened.load_playlist_checkpoints().await;
        assert_eq!(reopened.playlist_queue_status("p10"), "none");
        reopened.playlist_checkpoints.set_account(Some("Listener".to_owned()));
        reopened.load_playlist_checkpoints().await;
        assert_eq!(reopened.playlist_queue_status("p0"), "saved");
        assert_eq!(reopened.playlist_queue_status("p1"), "none");
        assert_eq!(reopened.playlist_queue_status("p10"), "saved");
        reopened.restore_queue(playlist_rows(), 1, 4_000, "playlist:p10".to_owned(), 0, false, false, false).unwrap();
        assert_eq!(reopened.playlist_queue_status("p10"), "saved");
        assert_eq!(reopened.resume_playlist_queue("p10", None).await, Ok(true));
        assert_eq!(reopened.transport_position_and_duration().0, 30_000);

        reopened.update_position(44_000);
        reopened.checkpoint_playlist_queue().await.unwrap();
        assert_eq!(reopened.playlist_queue_status("p10"), "active");
        let mut observer = crate::playlist_queue::PlaylistCheckpoints::new(root);
        observer.set_account(Some("Listener".to_owned()));
        observer.load().await;
        assert_eq!(observer.load_entry("p10").await.unwrap().position_ms, 44_000);
        reopened.shutdown();
        reopened.flush_playlist_checkpoints().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn playlist_queue_preserves_canonical_occurrences_across_sorted_starts_and_detour_adds() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        let (auth, _) = mpsc::unbounded_channel();
        let mut first = five_track_state().queue[0].clone();
        first.added_at = Some(7);
        first.name = "first copy".to_owned();
        let mut second = first.clone();
        second.name = "second copy".to_owned();
        let other = five_track_state().queue[1].clone();
        // Projected/sorted order reverses the two duplicate copies: canonical ranks [1, 0, 0].
        let sorted = vec![second.clone(), other.clone(), first.clone()];
        assert_eq!(engine.process_command(Command::PlayPlaylistQueue {
            queue: sorted,
            index: 1,
            context: "playlist:sorted".to_owned(),
            automatic_start: false,
            force_shuffle: false,
            occurrences: Some(vec![1, 0, 0]),
            start_playing: true,
        }, &auth).await, Ok(true));
        // Jumping to canonical occurrence 0 lands on "first copy" at index 2, not "second copy".
        assert_eq!(engine.process_command(Command::JumpPlaylistRow {
            context: "playlist:sorted".to_owned(), track: first.clone(), occurrence: 0, start_playing: true,
        }, &auth).await, Ok(true));
        assert_eq!(engine.current_track().unwrap().name, "first copy");

        // Detouring with PlayOnlyTrack saves the run; appending to queue promotes the detour so queued tracks play.
        engine.play_only_track(other.clone(), "playlist:sorted").unwrap();
        assert_eq!(engine.playlist_queue_status("sorted"), "saved");
        assert!(engine.upcoming_indices().is_empty());
        engine.add_queue(first.clone(), String::new()).unwrap();
        assert_eq!(engine.upcoming_indices(), vec![1]);
        assert_eq!(engine.playlist_queue_status("sorted"), "saved");

        // Removing one copy of the duplicate drops rank 1 ("second copy") and retains rank 0 ("first copy").
        let members = vec![(first.uri.clone(), first.added_at), (other.uri.clone(), other.added_at)];
        assert_eq!(engine.resume_playlist_queue("sorted", Some(&members)).await, Ok(true));
        assert_eq!(engine.current_track().unwrap().name, "first copy");
        assert_eq!(
            engine.state.queue.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            vec![other.name.as_str(), "first copy"],
        );
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn soloist_startup_restores_the_exact_shuffle_lap_and_active_playlist() {
        let (mut original, _probe, _events) = engine_with_player();
        original.playlist_checkpoints.set_account(Some("listener".into()));
        original.track_edits = TrackEditStore::in_memory();
        original.state.shuffle = true;
        original.random_state = 1;
        let mut rows = five_track_state().queue;
        rows[1] = rows[0].clone();
        original.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), false, false, None, false).unwrap();
        let initial_order = original.upcoming_indices();
        let current = initial_order[1];
        original.set_queue_cursor_mode(current, 12_345, true).unwrap();
        let excluded = initial_order[2..].iter().copied()
            .find(|&row| original.state.queue[row].id != original.state.queue[current].id)
            .unwrap_or(initial_order[2]);
        let excluded_id = original.state.queue[excluded].id.clone();
        original.set_playlist_track_excluded("mix", &excluded_id, true).unwrap();
        let expected = original.upcoming_indices();
        let navigation = original.shared_queue_navigation().unwrap();
        let navigation = serde_json::from_slice(&serde_json::to_vec(&navigation).unwrap()).unwrap();

        let (mut restored, _probe, _events) = engine_with_player();
        restored.playlist_checkpoints.set_account(Some("listener".into()));
        restored.track_edits = TrackEditStore::in_memory();
        restored.state.shuffle = true;
        restored.random_state = 100;
        restored.track_edits.set_excluded("mix", &excluded_id, true).unwrap();
        let (auth, _) = mpsc::unbounded_channel();
        restored.process_command(Command::RestorePlayback {
            queue: original.state.queue.clone(), index: current, position_ms: 12_345, navigation: Some(navigation),
        }, &auth).await.unwrap();

        assert_eq!(restored.playlist_queue_status("mix"), "active");
        assert_eq!((restored.state.current_index, restored.state.position_ms), (Some(current), 12_345));
        assert!(!restored.state.playing);
        assert_eq!(restored.upcoming_indices(), expected);
        restored.set_playlist_track_excluded("mix", &excluded_id, false).unwrap();
        assert_eq!(restored.upcoming_indices(), initial_order[2..]);
        assert_eq!(restored.history.iter().copied().collect::<Vec<_>>(), [0, initial_order[0]]);
        restored.shutdown();
        original.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn soloist_selecting_a_shuffled_row_does_not_spend_earlier_draws_or_revive_spent_ones() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state.shuffle = true;
        engine.random_state = 1;
        engine.restore_queue(five_track_state().queue, 0, 0, String::new(), 0, false, false, false).unwrap();
        let order = engine.upcoming_indices();
        engine.set_queue_cursor_mode(order[0], 0, true).unwrap();
        let (auth, _) = mpsc::unbounded_channel();
        engine.process_command(Command::SelectPausedQueueRow { index: order[2] }, &auth).await.unwrap();
        assert_eq!(engine.state.current_index, Some(order[2]));
        assert_eq!(engine.upcoming_indices(), [order[1], order[3]]);
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn soloist_paused_playlist_and_preserved_cursor_keep_playlist_active() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
        let (auth, _) = mpsc::unbounded_channel();
        let rows = five_track_state().queue;
        // Start playlist paused (Soloist mode): engine stays paused, playlist is active.
        assert_eq!(
            engine.process_command(Command::PlayPlaylistQueue {
                queue: rows.clone(),
                index: 1,
                context: "playlist:sol".to_owned(),
                automatic_start: false,
                force_shuffle: false,
                occurrences: None,
                start_playing: false,
            }, &auth).await,
            Ok(true)
        );
        assert!(!engine.state.playing);
        assert_eq!(engine.playlist_queue_status("sol"), "active");

        // Preserved cursor update (Soloist start/pause/advance) keeps status "active".
        assert_eq!(
            engine.process_command(Command::SetQueueCursor {
                index: 2, position_ms: 15_000, preserve_playlist: true,
            }, &auth).await,
            Ok(true)
        );
        assert_eq!(engine.playlist_queue_status("sol"), "active");
        assert_eq!(engine.state.current_index, Some(2));

        // Switching to another playlist checkpoints "sol", then ResumePlaylistQueue + cursor
        // immediately restores "sol" as "active" (never leaving it "saved").
        assert_eq!(
            engine.process_command(Command::PlayPlaylistQueue {
                queue: rows,
                index: 0,
                context: "playlist:other".to_owned(),
                automatic_start: false,
                force_shuffle: false,
                occurrences: None,
                start_playing: false,
            }, &auth).await,
            Ok(true)
        );
        assert_eq!(engine.playlist_queue_status("sol"), "saved");
        assert_eq!(
            engine.process_command(Command::ResumePlaylistQueue {
                playlist_id: "sol".to_owned(), members: None, start_playing: false,
            }, &auth).await,
            Ok(true)
        );
        assert_eq!(
            engine.process_command(Command::SetQueueCursor {
                index: 2, position_ms: 15_000, preserve_playlist: true,
            }, &auth).await,
            Ok(true)
        );
        assert_eq!(engine.playlist_queue_status("sol"), "active");
        engine.shutdown();
    }

    fn fail_current_row(engine: &mut Engine, play_request_id: u64) -> bool {
        let index = engine.state.current_index.expect("a current row");
        let track_id =
            SpotifyUri::from_uri(&engine.state.queue[index].uri).expect("queue uris are valid");
        engine.play_request_id = Some(play_request_id);
        engine.on_player_event(PlayerEvent::Unavailable { play_request_id, track_id })
    }

    fn withhold_key(engine: &mut Engine, play_request_id: u64, failure: AudioKeyFailure) -> bool {
        let index = engine.state.current_index.expect("a current row");
        let track_id =
            SpotifyUri::from_uri(&engine.state.queue[index].uri).expect("queue uris are valid");
        engine.play_request_id = Some(play_request_id);
        engine.on_player_event(PlayerEvent::AudioKeyUnavailable {
            play_request_id,
            track_id,
            failure,
        })
    }

    fn fire_due_retry(engine: &mut Engine) {
        engine.retry_current_at = Some(Instant::now() - Duration::from_millis(1));
        assert!(engine.tick_playback_health(), "the armed retry fires");
    }

    fn note_audio(engine: &mut Engine) {
        let revision = engine.audio_revision;
        engine.on_audio_signal(AudioSignal::Output { revision });
    }

    fn hear_audio(engine: &mut Engine) {
        note_audio(engine);
        engine.tick_playback_health();
    }

    fn history_playing_engine() -> (Engine, TempDir) {
        let dir = TempDir::new("history");
        let (mut engine, _) = test_engine_in(dir.path().to_path_buf());
        engine.state = playback_state(240_000);
        engine.state.playing = true;
        engine.state.queue[0].id = "0123456789ABCDEFGHIJKL".to_owned();
        engine.state.queue[0].duration_ms = 240_000;
        engine.play_request_id = Some(7);
        (engine, dir)
    }

    fn listened(engine: &mut Engine) {
        engine.listening_history.pretend_listened();
    }

    fn history_rows(engine: &Engine) -> Vec<HistoryItem> {
        engine
            .history_reader()
            .page(&HistoryQuery { limit: usize::MAX, ..HistoryQuery::default() })
            .unwrap()
            .entries
    }

    fn unavailable_track(id: &str) -> TrackRef {
        TrackRef {
            id: id.to_owned(),
            uri: format!("spotify:track:{id}"),
            duration_ms: 180_000,
            unavailable: true,
            unavailable_reason: Some("not available in your country".to_owned()),
            ..TrackRef::default()
        }
    }

    fn store_with_exclusions(exclusions: &[(&str, &str)]) -> TrackEditStore {
        let mut store = TrackEditStore::in_memory();
        for &(playlist_id, track_id) in exclusions {
            store.set_excluded(playlist_id, track_id, true).expect("set exclusion");
        }
        store
    }

    fn contextual_track(id: &str, context: &str) -> TrackRef {
        TrackRef {
            id: id.to_owned(),
            uri: format!("spotify:track:{id}"),
            duration_ms: 180_000,
            context: context.to_owned(),
            ..TrackRef::default()
        }
    }

    fn engine_with_queue(store: TrackEditStore, queue: Vec<TrackRef>, current: usize) -> Engine {
        let (mut engine, _) = test_engine();
        let duration_ms = queue[current].duration_ms;
        engine.track_edits = store;
        engine.state.queue = queue;
        engine.state.current_index = Some(current);
        engine.state.duration_ms = duration_ms;
        engine.state.position_ms = 0;
        engine.state.playing = true;
        engine
    }

    struct AudioCacheFixture {
        dir: TempDir,
        cache: librespot_core::cache::Cache,
        id: String,
        file_id: librespot_core::FileId,
    }

    impl AudioCacheFixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let ordinal = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = TempDir::new("audio-cache");
            let cache = librespot_core::cache::Cache::new(
                None::<PathBuf>, None::<PathBuf>, Some(dir.path().to_path_buf()), None,
            ).expect("isolated audio cache");
            Self {
                dir,
                cache,
                id: format!("2event{ordinal:016}"),
                file_id: librespot_core::FileId::from_raw(&[0x91; 20]),
            }
        }

        fn track(&self) -> TrackRef {
            TrackRef {
                id: self.id.clone(),
                uri: format!("spotify:track:{}", self.id),
                duration_ms: 100_000,
                ..TrackRef::default()
            }
        }

        fn engine(&self) -> (Engine, EventLog) {
            let (mut engine, buffer) = test_engine_with_cache(
                PathBuf::new(), self.cache.clone(), device_present(), device_always_present(),
            );
            engine.restore_queue(
                vec![self.track()], 0, 0, String::new(), 0, false, false, false,
            ).expect("restore without playback or browse");
            (engine, buffer)
        }

        fn write_file_id(&self, file_id: librespot_core::FileId, bytes: &[u8]) -> PathBuf {
            let path = self.cache.file_path(file_id).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            path
        }

        fn write_file(&self) {
            self.write_file_id(self.file_id, b"complete audio cache fixture");
        }

        fn event(&self, downloaded: bool) -> librespot_audio::AudioCacheEvent {
            librespot_audio::AudioCacheEvent::Stored {
                track_uri: SpotifyUri::from_uri(&self.track().uri).unwrap(),
                file_id: self.file_id,
                downloaded,
                epoch: librespot_audio::cache_epoch(),
            }
        }
    }

    fn assert_cache_delta(log: &EventLog, id: &str) {
        let messages = captured_states(log);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].1, vec![id.to_owned()]);
        assert!(messages[0].2.is_empty());
    }

    #[test]
    fn cache_eviction_leases_and_generation_guards() {
        let (mut engine, _) = test_engine();
        let id = "0123456789ABCDEFGHIJKL";
        let uri = SpotifyUri::from_uri(&format!("spotify:track:{id}")).unwrap();
        engine.state.queue = vec![TrackRef {
            id: id.into(), uri: format!("spotify:track:{id}"), cached: true, ..Default::default()
        }];
        engine.cached_marks.push(id.into());
        engine.invalidate_cache_mark(id);
        assert!(!engine.state.queue[0].cached);
        assert!(engine.cached_marks.is_empty());
        assert_eq!(engine.uncached_marks, [id]);

        let lease = Arc::new(parking_lot::Mutex::new(true));
        engine.cache_evictions.insert(id.into(), Arc::clone(&lease));
        let signal = super::CacheSignal { id: id.into(), generation: engine.generation, lease: Arc::clone(&lease) };
        assert!(engine.on_cache_signal(signal));
        assert!(engine.invalidated_cache_ids.contains(id));

        engine.cache_evictions.insert(id.into(), Arc::clone(&lease));
        engine.prepare_cache_reload(&uri);
        assert!(!*lease.lock());
        engine.invalidated_cache_ids.remove(id);
        engine.state.queue[0].cached = true;
        assert!(!engine.on_cache_signal(super::CacheSignal { id: id.into(), generation: engine.generation, lease }));
        assert!(engine.state.queue[0].cached);

        // Stale generation cannot invalidate new session rows.
        let stale_lease = Arc::new(parking_lot::Mutex::new(true));
        engine.cache_evictions.insert(id.into(), Arc::clone(&stale_lease));
        let old_gen = engine.generation;
        engine.generation = old_gen.wrapping_add(1);
        assert!(!engine.on_cache_signal(super::CacheSignal { id: id.into(), generation: old_gen, lease: stale_lease }));
        assert!(engine.state.queue[0].cached);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn work_deadlines_track_only_active_timers() {
        let (mut engine, _rx) = test_engine();
        assert_eq!(engine.next_work_deadline(), None);

        // Volume persist + reconnect deadlines.
        engine.set_volume(65).unwrap();
        let volume_due = engine.pending_volume.as_ref().unwrap().changed_at + VOLUME_PERSIST_QUIET;
        assert_eq!(engine.next_work_deadline(), Some(volume_due));
        settle_volume(&mut engine);
        engine.tick_volume_persist();
        assert_eq!(engine.next_work_deadline(), None);

        let reconnect = Instant::now() + RECONNECT_BACKOFF_MIN;
        engine.awaiting_transport_retry = true;
        engine.next_reconnect = Some(reconnect);
        assert_eq!(engine.next_work_deadline(), Some(reconnect));
        engine.auth_running = true;
        assert_eq!(engine.next_work_deadline(), None, "in-flight auth is event-driven");
        engine.auth_running = false;
        engine.awaiting_transport_retry = false;
        engine.next_reconnect = None;

        // Pausing cancels a load-retry deadline without idle polling.
        let retry = Instant::now() + LOAD_RETRY_BACKOFF;
        engine.retry_current_at = Some(retry);
        engine.state.playing = true;
        assert_eq!(engine.next_work_deadline(), Some(retry));
        engine.state.playing = false;
        assert_eq!(engine.next_work_deadline(), None);
        engine.retry_current_at = None;

        // Paused audio recovery keeps a deadline only with a live session.
        engine.session = Some(librespot_core::Session::new(Default::default(), None));
        let retry_at = Instant::now() + AUDIO_PROBE_BACKOFF_MIN;
        engine.audio_unavailable = Some(super::AudioUnavailable {
            message: "recovering output".to_owned(),
            retry_at: Some(retry_at),
        });
        assert_eq!(engine.next_work_deadline(), Some(retry_at));
        engine.session = None;
        assert_eq!(engine.next_work_deadline(), None);

        // Idle/paused player vs active playback vs preserved player during reconnect.
        let (mut engine, _probe, _events) = engine_with_player();
        assert_eq!(engine.next_work_deadline(), None);
        engine.state.playing = true;
        let deadline = engine.next_work_deadline().expect("active session observation");
        assert_eq!(engine.next_work_deadline(), Some(deadline));
        engine.state.playing = false;
        assert_eq!(engine.next_work_deadline(), None);

        engine.state.playing = true;
        engine.awaiting_transport_retry = true;
        let reconnect = Instant::now() + RECONNECT_BACKOFF_MAX;
        engine.next_reconnect = Some(reconnect);
        assert_eq!(engine.next_work_deadline(), Some(reconnect));
        note_audio(&mut engine);
        assert!(engine.next_work_deadline().is_some_and(|due| due < reconnect));
        engine.awaiting_transport_retry = false;
        engine.next_reconnect = None;
        engine.player = None;
        assert_eq!(engine.next_work_deadline(), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inflight_device_probe_does_not_rearm_until_default_output_changes() {
        let (mut engine, _) = test_engine();
        engine.session = Some(librespot_core::Session::new(Default::default(), None));
        engine.state = playback_state(240_000);
        engine.audio_unavailable = Some(super::AudioUnavailable {
            message: "opening".to_owned(),
            retry_at: Some(Instant::now() - Duration::from_millis(1)),
        });
        engine.audio_probe_generation = Some(engine.generation);
        assert_eq!(engine.next_work_deadline(), None);
        let (sender, _receiver) = mpsc::unbounded_channel();
        assert!(!engine.tick_audio_device(&sender));
        let enabled = !engine.normalisation.load(Ordering::Acquire);
        assert!(engine.set_normalisation(enabled, &sender));
        assert_eq!(engine.audio_probe_generation, Some(engine.generation));
        assert!(engine.on_default_output_changed());
        assert_eq!(engine.audio_probe_generation, None);
        assert!(engine.next_work_deadline().is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn spotify_listening_selected_audio_drain_and_eof_tail() {
        // Delayed SelectedAudio resolves only its own retired load across generations.
        let (mut engine, _) = test_engine();
        engine.state = playback_state(240_000);
        let session = librespot_core::Session::new(Default::default(), None);
        session.set_username("listener");
        engine.spotify_listening.set_session(session.clone());
        let mut reports = engine.spotify_listening.observe_reports();
        let requested = engine.state.current_uri().unwrap().to_owned();
        let uri = SpotifyUri::from_uri(&requested).unwrap();
        engine.spotify_listening.begin(&requested, "", false, false, false);
        engine.spotify_listening.loaded(LoadId { generation: 1, request: 7 });
        engine.spotify_listening.counter().unwrap().record(480, 48_000, 1.0);
        engine.spotify_listening.prepare_load();
        engine.spotify_listening.begin(&requested, "", false, false, false);
        engine.spotify_listening.loaded(LoadId { generation: 2, request: 7 });
        engine.spotify_listening.counter().unwrap().record(960, 48_000, 1.0);
        engine.player_generation = Some(2);
        engine.play_request_id = Some(7);
        engine.spotify_listening.collect();
        assert!(reports.try_recv().is_err());
        for (generation, play_request_id, file) in [(1, 7, 1), (1, 7, 3), (2, 8, 4), (2, 7, 2), (2, 7, 5)] {
            assert!(!engine.on_player_signal(PlayerSignal::Event {
                generation,
                event: PlayerEvent::SelectedAudio {
                    play_request_id, track_id: uri.clone(), resolved_track_id: uri.clone(),
                    file_id: librespot_core::FileId([file; 20]),
                    format: librespot_metadata::audio::AudioFileFormat::OGG_VORBIS_320,
                },
            }));
            engine.spotify_listening.collect();
        }
        let (_sender, mut events) = mpsc::unbounded_channel();
        engine.drain_spotify_listening(&mut events).await;
        let old = reports.try_recv().unwrap();
        let new = reports.try_recv().unwrap();
        assert_eq!((old.file_id, old.played), (librespot_core::FileId([1; 20]), Duration::from_millis(10)));
        assert_eq!((new.file_id, new.played), (librespot_core::FileId([2; 20]), Duration::from_millis(20)));
        assert!(reports.try_recv().is_err());

        // Shutdown waits for queued SelectedAudio forwarder events before draining.
        let (mut engine, _) = test_engine();
        engine.state = playback_state(240_000);
        engine.spotify_listening.set_session(session.clone());
        let mut reports = engine.spotify_listening.observe_reports();
        engine.spotify_listening.begin(&requested, "", false, false, false);
        engine.spotify_listening.loaded(LoadId { generation: 1, request: 7 });
        engine.spotify_listening.counter().unwrap().record(480, 48_000, 1.0);
        let (selected, selected_events) = mpsc::unbounded_channel();
        let (sender, mut events) = mpsc::unbounded_channel();
        selected.send(PlayerEvent::SelectedAudio {
            play_request_id: 7, track_id: uri.clone(), resolved_track_id: uri,
            file_id: librespot_core::FileId([1; 20]),
            format: librespot_metadata::audio::AudioFileFormat::OGG_VORBIS_320,
        }).unwrap();
        drop(selected);
        engine.forward_player_events(selected_events, 1, sender);
        engine.drain_spotify_listening(&mut events).await;
        let report = reports.try_recv().unwrap();
        assert_eq!((report.file_id, report.played), (librespot_core::FileId([1; 20]), Duration::from_millis(10)));
        assert!(reports.try_recv().is_err() && engine.player_event_tasks.is_empty());

        // Paused retired PCM has no reporting poll, while natural EOF keeps its one-shot drain.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.spotify_listening.set_session(session);
        engine.spotify_listening.begin("spotify:track:0123456789ABCDEFGHIJKL", "", false, false, false);
        let counter = engine.spotify_listening.counter().unwrap();
        counter.pending_packets.store(1, Ordering::Release);
        counter.record(240, 48_000, 1.0);
        engine.spotify_listening.finish(true);
        assert_eq!(engine.next_work_deadline(), None);
        let drain = Instant::now() + Duration::from_secs(1);
        engine.drain_stop_at = Some(drain);
        assert_eq!(engine.next_work_deadline(), Some(drain));
        counter.pending_packets.store(0, Ordering::Release);
        engine.drain_stop_at = Some(Instant::now());
        engine.tick_output_drain();
        assert_eq!(engine.next_work_deadline(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_stuck_event_forwarders_within_the_delivery_deadline() {
        let (mut engine, _) = test_engine();
        let task = tokio::spawn(std::future::pending());
        let observer = task.abort_handle();
        engine.player_event_tasks.push_back(task);
        let (_sender, mut events) = mpsc::unbounded_channel();
        let started = tokio::time::Instant::now();
        engine.drain_spotify_listening(&mut events).await;
        assert_eq!(started.elapsed(), Duration::from_secs(3));
        tokio::task::yield_now().await;
        assert!(observer.is_finished() && engine.player_event_tasks.is_empty());
    }

    #[test]
    fn queue_metadata_and_episode_validation() {
        let excluded = "0abcdefghijklmnopqrstu";
        let eligible = "1abcdefghijklmnopqrstu";
        let (mut engine, _) = test_engine();
        engine.track_edits = store_with_exclusions(&[("one", excluded)]);
        engine.state.queue = vec![
            contextual_track(eligible, "playlist:one"),
            contextual_track(excluded, "playlist:one"),
            contextual_track(eligible, "playlist:one"),
        ];
        engine.state.current_index = Some(0);
        let current = engine.queue_metadata(None).unwrap();
        assert_eq!(current.excluded_track_ids, [excluded]);
        assert_eq!(current.upcoming, [2]);
        let other = engine.queue_metadata(Some("playlist:two")).unwrap();
        assert!(other.excluded_track_ids.is_empty() && other.upcoming == [2]);

        let episode = TrackRef {
            id: "0123456789ABCDEFGHIJKL".to_owned(),
            uri: "spotify:episode:0123456789ABCDEFGHIJKL".to_owned(),
            duration_ms: 12_345,
            cached: true,
            ..TrackRef::default()
        };
        assert!(matches!(super::parse_track_uri(&episode), Ok(SpotifyUri::Episode { .. })));
        assert!(Engine::validate_queue(std::slice::from_ref(&episode), 0).is_ok());
        assert!(with_preview_edit(episode.clone(), Vec::new(), None).is_err());
        let mut with_edit = episode.clone();
        with_edit.effective_edit = Some(TrackEdit::default());
        assert!(Engine::validate_queue(&[with_edit], 0).is_err());
        assert!(super::parse_track_uri(&TrackRef {
            uri: "spotify:show:0123456789ABCDEFGHIJKL".to_owned(), ..episode.clone()
        }).is_err());

        // Restoring a mixed queue clears only episode download marks.
        let song = TrackRef {
            id: "0123456789ABCDEFGHIJKL".to_owned(),
            uri: "spotify:track:0123456789ABCDEFGHIJKL".to_owned(),
            duration_ms: 12_345,
            cached: true,
            ..TrackRef::default()
        };
        engine.restore_queue(vec![song, episode], 0, 0, String::new(), 0, false, false, false).unwrap();
        assert!(engine.state.queue[0].cached && !engine.state.queue[1].cached);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replacement_loads_ignore_buffered_failures_for_the_same_uri() {
        for revisit in [false, true] {
            let (mut engine, _probe, _events) = engine_with_player();
            engine.state = two_track_state();
            engine.load_current(true).unwrap();
            let old = engine.play_request_id.unwrap();
            let old_revision = engine.audio_revision;
            if revisit {
                engine.state.current_index = Some(1);
                engine.load_current(true).unwrap();
                engine.state.current_index = Some(0);
            }
            engine.load_current(true).unwrap();
            let replacement = engine.play_request_id.unwrap();
            assert_ne!(old, replacement);
            for event in [
                PlayerEvent::PlayRequestIdChanged { play_request_id: old },
                PlayerEvent::Unavailable { play_request_id: old, track_id: track_uri() },
                PlayerEvent::EndOfTrack { play_request_id: old, track_id: track_uri(), decoder_revision: old_revision },
                PlayerEvent::Stopped { play_request_id: old, track_id: track_uri() },
            ] {
                assert!(!engine.on_player_event(event));
                assert_eq!(engine.play_request_id, Some(replacement));
                assert!(engine.state.playing && !engine.loading_failed);
                assert!(engine.retry_current_at.is_none() && engine.invalidated_cache_ids.is_empty());
            }
            engine.shutdown();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn audio_cache_clear_failure_and_regional_eviction() {
        // Successful clear advances epoch, rejects pre-clear hits, and accepts post-clear hits.
        let fixture = AudioCacheFixture::new();
        fixture.write_file();
        let (mut engine, _) = fixture.engine();
        let old_event = fixture.event(true);
        engine.on_audio_cache_event(fixture.event(false));
        assert!(engine.clear_audio_cache().await.unwrap());
        assert!(engine.state.queue.is_empty() && !engine.state.playing && engine.positive_cache_ids.is_empty());
        assert!(!fixture.cache.file_path(fixture.file_id).unwrap().exists());
        assert!(!engine.on_audio_cache_event(old_event) && engine.cached_marks.is_empty());
        fixture.write_file();
        assert!(engine.on_audio_cache_event(fixture.event(true)));

        // Selected regional file eviction respects reload lease cancellation.
        let uri = SpotifyUri::from_uri(&fixture.track().uri).unwrap();
        let files = engine.cache_eviction_files(&fixture.id);
        assert_eq!(files, vec![fixture.file_id]);
        let lease = Arc::new(parking_lot::Mutex::new(true));
        super::remove_leased_cache_files(&fixture.cache, &files, &lease);
        assert!(!fixture.cache.file_path(fixture.file_id).unwrap().exists());
        fixture.write_file();
        engine.cache_evictions.insert(fixture.id.clone(), Arc::clone(&lease));
        engine.prepare_cache_reload(&uri);
        super::remove_leased_cache_files(&fixture.cache, &files, &lease);
        assert!(fixture.cache.file_path(fixture.file_id).unwrap().exists());

        // Failed deletion reports error and publishes state without acknowledging success.
        let bad = AudioCacheFixture::new();
        let (mut engine, buffer) = bad.engine();
        engine.emit_state().unwrap();
        drain_events(&buffer);
        std::fs::remove_dir_all(bad.dir.path()).unwrap();
        std::fs::write(bad.dir.path(), b"invalid cache root remains untouched").unwrap();
        assert!(engine.clear_audio_cache().await.is_err());
        assert_eq!(std::fs::read(bad.dir.path()).unwrap(), b"invalid cache root remains untouched");
        assert!(!engine.state.playing && engine.current_needs_load);
        assert!(engine.state.error.as_deref().is_some_and(|e| e.contains("could not clear audio cache")));
        assert_eq!(captured_states(&buffer).len(), 1);
        std::fs::remove_file(bad.dir.path()).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn audio_cache_file_removal_withdraws_only_carried_marks() {
        let fixture = AudioCacheFixture::new();
        fixture.write_file();
        let (mut engine, buffer) = fixture.engine();
        engine.on_audio_cache_event(fixture.event(false));

        let other_id = "2unannounced0000000000".to_owned();
        let other_file = librespot_core::FileId::from_raw(&[0x93; 20]);
        let other_path = fixture.write_file_id(other_file, b"another song");
        assert!(engine.on_audio_cache_event(librespot_audio::AudioCacheEvent::Stored {
            track_uri: SpotifyUri::from_uri(&format!("spotify:track:{other_id}")).unwrap(),
            file_id: other_file, downloaded: true, epoch: librespot_audio::cache_epoch(),
        }));
        std::fs::remove_file(&other_path).unwrap();
        engine.emit_state().unwrap();
        drain_events(&buffer);

        // A download does not revalidate unrelated marks on disk.
        let third = librespot_core::FileId::from_raw(&[0x95; 20]);
        fixture.write_file_id(third, b"third song");
        engine.on_audio_cache_event(librespot_audio::AudioCacheEvent::Stored {
            track_uri: SpotifyUri::from_uri("spotify:track:0123456789ABCDEFGHIJKL").unwrap(),
            file_id: third, downloaded: true, epoch: librespot_audio::cache_epoch(),
        });
        assert!(engine.positive_cache_ids.contains(&other_id));
        engine.emit_state().unwrap();
        assert!(captured_states(&buffer)[0].2.is_empty());

        // Size-bound prune (unnamed song) removes only the pruned file's mark.
        std::fs::remove_file(fixture.cache.file_path(fixture.file_id).unwrap()).unwrap();
        assert!(engine.on_audio_cache_event(librespot_audio::AudioCacheEvent::Removed {
            track_uri: None, file_id: fixture.file_id, epoch: librespot_audio::cache_epoch(),
        }));
        assert!(!engine.state.queue[0].cached && !engine.invalidated_cache_ids.contains(&fixture.id));
        assert!(engine.positive_cache_ids.contains(&other_id));
        engine.emit_state().unwrap();
        assert_eq!(captured_states(&buffer)[0].2, vec![fixture.id.clone()]);

        // Decoder rejection (named song) removes the mark; unknown file removal is a no-op.
        fixture.write_file();
        engine.on_audio_cache_event(fixture.event(true));
        engine.emit_state().unwrap();
        drain_events(&buffer);
        let session = librespot_core::Session::new(Default::default(), Some(fixture.cache.clone()));
        let uri = SpotifyUri::from_uri(&fixture.track().uri).unwrap();
        librespot_audio::remove_cached_audio(&session, &uri, fixture.file_id, librespot_audio::cache_epoch()).unwrap();
        assert!(engine.on_audio_cache_event(librespot_audio::AudioCacheEvent::Removed {
            track_uri: Some(uri), file_id: fixture.file_id, epoch: librespot_audio::cache_epoch(),
        }));
        assert!(!engine.state.queue[0].cached && !engine.invalidated_cache_ids.contains(&fixture.id));
        engine.emit_state().unwrap();
        assert_eq!(captured_states(&buffer)[0].2, vec![fixture.id.clone()]);
        assert!(!engine.on_audio_cache_event(librespot_audio::AudioCacheEvent::Removed {
            track_uri: None, file_id: librespot_core::FileId::from_raw(&[0x96; 20]), epoch: librespot_audio::cache_epoch(),
        }));
    }

    #[test]
    fn audio_cache_stored_events_badges_quarantine_and_episodes() {
        // 1. Completion marks duplicate song rows but never episodes with the same id.
        let fixture = AudioCacheFixture::new();
        let (mut engine, buffer) = fixture.engine();
        engine.state.queue.push(fixture.track());
        engine.state.queue.push(TrackRef { uri: format!("spotify:episode:{}", fixture.id), ..fixture.track() });
        crate::browse::remember_cached_file(&fixture.id, fixture.file_id);
        engine.mark_cached_tracks(None);
        assert!(engine.state.queue.iter().all(|t| !t.cached));
        engine.emit_state().unwrap();
        drain_events(&buffer);
        fixture.write_file();
        assert!(engine.on_audio_cache_event(fixture.event(true)));
        assert!(engine.state.queue[..2].iter().all(|t| t.cached) && !engine.state.queue[2].cached);
        assert!(engine.session.is_none());
        engine.emit_state().unwrap();
        assert_cache_delta(&buffer, &fixture.id);

        // 2. Never-browsed song learns cache hit once; duplicate non-download hits do not re-emit,
        //    while a fresh download republishes a known positive.
        let fixture = AudioCacheFixture::new();
        fixture.write_file();
        let ids = vec![fixture.id.clone()];
        assert!(crate::browse::cached_track_ids(&ids, Some(&fixture.cache)).is_empty());
        let (mut engine, buffer) = fixture.engine();
        engine.mark_cached_tracks(None);
        assert!(!engine.state.queue[0].cached);
        engine.emit_state().unwrap();
        drain_events(&buffer);
        assert!(engine.on_audio_cache_event(fixture.event(false)));
        assert_eq!(crate::browse::cached_track_ids(&ids, Some(&fixture.cache)), ids);
        engine.emit_state().unwrap();
        assert_cache_delta(&buffer, &fixture.id);
        assert!(!engine.on_audio_cache_event(fixture.event(false)));
        engine.emit_state().unwrap();
        assert!(captured_states(&buffer)[0].1.is_empty());
        assert!(engine.on_audio_cache_event(fixture.event(true)));
        assert_eq!(engine.cached_marks, vec![fixture.id.clone()]);
        engine.emit_state().unwrap();
        assert_cache_delta(&buffer, &fixture.id);

        // 3. Deleted event file cannot borrow another cached format's positive badge.
        let fixture = AudioCacheFixture::new();
        fixture.write_file();
        let other = librespot_core::FileId::from_raw(&[0x92; 20]);
        crate::browse::remember_cached_file(&fixture.id, other);
        fixture.write_file_id(other, b"another format");
        std::fs::remove_file(fixture.cache.file_path(fixture.file_id).unwrap()).unwrap();
        let (mut engine, buffer) = fixture.engine();
        engine.emit_state().unwrap();
        drain_events(&buffer);
        for downloaded in [false, true] {
            assert!(!engine.on_audio_cache_event(fixture.event(downloaded)));
        }
        assert!(!engine.state.queue[0].cached && engine.cached_marks.is_empty());
        engine.emit_state().unwrap();
        assert!(captured_states(&buffer)[0].1.is_empty());

        // 4. Quarantined cache event still seeds file mapping; only real decoded audio restores badge.
        for downloaded in [false, true] {
            let fixture = AudioCacheFixture::new();
            fixture.write_file();
            let (mut engine, buffer) = fixture.engine();
            engine.loaded_track_id = Some(fixture.id.clone());
            engine.emit_state().unwrap();
            drain_events(&buffer);
            engine.invalidate_cache_mark(&fixture.id);
            assert!(!engine.on_audio_cache_event(fixture.event(downloaded)));
            assert_eq!(crate::browse::cached_track_ids(&[fixture.id.clone()], Some(&fixture.cache)), vec![fixture.id.clone()]);
            engine.mark_cached_tracks(None);
            assert!(!engine.state.queue[0].cached);
            assert!(!engine.on_audio_signal(AudioSignal::Output { revision: engine.audio_revision.wrapping_sub(1) }));
            assert!(!engine.on_audio_signal(AudioSignal::OutputReady { revision: engine.audio_revision }));
            assert!(engine.invalidated_cache_ids.contains(&fixture.id) && engine.cached_marks.is_empty());
            note_audio(&mut engine);
            assert!(!engine.invalidated_cache_ids.contains(&fixture.id));
            assert!(engine.state.queue[0].cached && engine.uncached_marks.is_empty());
            engine.emit_state().unwrap();
            assert_cache_delta(&buffer, &fixture.id);
            assert!(!engine.on_audio_cache_event(fixture.event(false)));
        }

        // 5. Off-queue completion publishes library badge once; episode events do not.
        let fixture = AudioCacheFixture::new();
        fixture.write_file();
        let (mut engine, buffer) = fixture.engine();
        engine.state.queue.clear();
        engine.state.current_index = None;
        engine.emit_state().unwrap();
        drain_events(&buffer);
        let episode = librespot_audio::AudioCacheEvent::Stored {
            track_uri: SpotifyUri::from_uri(&format!("spotify:episode:{}", fixture.id)).unwrap(),
            file_id: fixture.file_id,
            downloaded: true,
            epoch: librespot_audio::cache_epoch(),
        };
        assert!(!engine.on_audio_cache_event(episode));
        assert!(crate::browse::cached_track_ids(&[fixture.id.clone()], Some(&fixture.cache)).is_empty());
        assert!(engine.cached_marks.is_empty());
        assert!(engine.on_audio_cache_event(fixture.event(true)));
        engine.emit_state().unwrap();
        assert_cache_delta(&buffer, &fixture.id);
        assert!(!engine.on_audio_cache_event(fixture.event(false)));
    }

    #[tokio::test(start_paused = true)]
    async fn paced_next_accepts_controls_and_dispatches_the_latest_paused_cursor() {
        let (mut engine, _probe, events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.queue[2].effective_edit = Some(TrackEdit {
            cuts: vec![range(10_000, 20_000)],
            loop_range: None,
        });
        let target = engine.state.queue[2].uri.clone();
        let (auth, _) = mpsc::unbounded_channel();
        let start = tokio::time::Instant::now();
        assert_eq!(engine.process_command(Command::PlayQueueIndex { index: 0 }, &auth).await, Ok(true));
        let old_request = engine.play_request_id.unwrap();
        let old_revision = engine.audio_revision;
        let old_transition = audio::decoder_transition(old_revision);
        assert!((old_transition.commit)());
        let old_rows = engine.rows_revision();

        assert_eq!(engine.process_command(Command::Next, &auth).await, Ok(true));
        assert_eq!(engine.state.current_index, Some(1));
        assert!(!(old_transition.is_current)(), "selection fences incumbent PCM before admission");
        assert_eq!(engine.process_command(Command::Next, &auth).await, Ok(true));
        assert_eq!(engine.state.current_index, Some(2));
        assert!(!engine.on_player_event(PlayerEvent::EndOfTrack {
            play_request_id: old_request, track_id: track_uri(), decoder_revision: old_revision,
        }));
        assert!(!engine.on_audio_signal(AudioSignal::DecodeFailed { revision: old_revision }));
        assert_eq!(engine.process_command(Command::MoveQueue { from: 2, to: 0 }, &auth).await, Ok(true));
        assert_eq!(engine.process_command(Command::PlayExistingQueueRow {
            expected_revision: old_rows, index: 2, local: true, start_playing: true, automatic_start: false,
        }, &auth).await, Ok(false));
        assert_eq!(engine.process_command(Command::SetVolume { percent: 73 }, &auth).await, Ok(false));
        assert!(matches!(events.lock().unwrap().try_recv(), Ok(EngineEvent::Volume(73))));
        for command in [Command::Pause, Command::Seek { position_ms: 42_000 }, Command::Play, Command::Pause] {
            assert_eq!(engine.process_command(command, &auth).await, Ok(true));
        }
        assert_eq!(start.elapsed(), Duration::ZERO, "no command waits for decoder admission");
        assert_eq!(engine.state.current_uri(), Some(target.as_str()));
        assert_eq!(engine.state.current_index, Some(0));
        assert_eq!(engine.transport_position_and_duration().0, 42_000);
        assert!(!engine.state.playing && engine.play_request_id.is_none());
        assert_eq!(engine.next_work_deadline(), Some((start + TRACK_CHANGE_MIN_INTERVAL).into_std()));

        let step = Duration::from_millis(1);
        tokio::time::advance(TRACK_CHANGE_MIN_INTERVAL - step).await;
        assert!(!engine.tick_playback_health());
        assert!(engine.play_request_id.is_none());
        tokio::time::advance(step).await;
        engine.tick_playback_health();
        let request = engine.play_request_id.unwrap();
        let uri = SpotifyUri::from_uri(&target).unwrap();
        assert_ne!(request, old_request);
        assert!(engine.is_current_event(request, &uri));
        assert_eq!(engine.audio_start_position_ms, 52_000);
        assert!(!engine.state.playing && !engine.current_needs_load);
        assert!(!engine.on_player_event(PlayerEvent::Playing { play_request_id: request, track_id: uri, position_ms: 0 }));
        assert_eq!(engine.transport_position_and_duration().0, 42_000);
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn restore_logout_and_shutdown_cancel_paced_decoder_dispatch() {
        for logout in [false, true] {
            let (mut engine, _probe, _events) = engine_with_player();
            engine.state = two_track_state();
            let (auth, _) = mpsc::unbounded_channel();
            engine.process_command(Command::PlayQueueIndex { index: 0 }, &auth).await.unwrap();
            engine.process_command(Command::Next, &auth).await.unwrap();
            assert!(engine.next_work_deadline().is_some() && engine.play_request_id.is_none());

            engine.process_command(Command::RestoreQueue {
                queue: two_track_state().queue, index: 0, position_ms: 12_000,
                context: String::new(), preview_lease_id: 0, only_if_preview: false,
                resume_playing: false, automatic_start: false,
            }, &auth).await.unwrap();
            assert_eq!(engine.next_work_deadline(), None);
            assert_eq!((engine.state.current_index, engine.state.position_ms, engine.state.playing),
                (Some(0), 12_000, false));

            engine.process_command(Command::Play, &auth).await.unwrap();
            assert!(engine.next_work_deadline().is_some() && engine.play_request_id.is_none());
            if logout {
                engine.process_command(Command::Logout, &auth).await.unwrap();
                assert!(engine.state.queue.is_empty());
            } else {
                engine.shutdown();
            }
            tokio::time::advance(TRACK_CHANGE_MIN_INTERVAL).await;
            assert!(!engine.tick_playback_health());
            assert_eq!(engine.next_work_deadline(), None);
            assert!(!engine.state.playing && engine.play_request_id.is_none());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn play_existing_queue_row_and_start_paused() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.track_edits = TrackEditStore::in_memory();
        engine.state.shuffle = true;
        let (auth, _) = mpsc::unbounded_channel();
        let mut rows = two_track_state().queue;
        rows.push(rows[0].clone());
        rows[2].name = "second occurrence".into();
        let install = Command::PlayQueue {
            queue: rows, index: 0, position_ms: 0, context: "playlist:p".into(),
            automatic_start: false, start_paused: false,
        };
        assert_eq!(engine.process_command(install, &auth).await, Ok(true));
        let rev = engine.rows_revision;
        let rows_ptr = engine.state.queue.as_ptr();
        engine.history.push_back(1);
        engine.shuffle_pool.clear();

        assert_eq!(
            engine.process_command(Command::PlayExistingQueueRow {
                expected_revision: rev + 1, index: 2, local: true, start_playing: true, automatic_start: false,
            }, &auth).await,
            Ok(false)
        );
        assert_eq!((engine.state.current_index, engine.history.len()), (Some(0), 1));

        assert_eq!(
            engine.process_command(Command::PlayExistingQueueRow {
                expected_revision: rev, index: 2, local: true, start_playing: true, automatic_start: false,
            }, &auth).await,
            Ok(true)
        );
        assert_eq!(engine.state.current_index, Some(2));
        assert_eq!(engine.state.queue[2].name, "second occurrence");
        assert!(engine.state.playing && engine.history.is_empty());
        engine.shuffle_pool.sort_unstable();
        assert_eq!(engine.shuffle_pool, [0, 1]);
        assert_eq!((engine.state.queue.as_ptr(), engine.rows_revision), (rows_ptr, rev));

        engine.move_queue(0, 1).unwrap();
        let at = engine.state.current_index;
        assert_eq!(
            engine.process_command(Command::PlayExistingQueueRow {
                expected_revision: rev, index: 0, local: true, start_playing: true, automatic_start: false,
            }, &auth).await,
            Ok(false)
        );
        assert_eq!(engine.state.current_index, at);
        engine.shutdown();

        for start_paused in [true, false] {
            let (mut engine, _probe, _events) = engine_with_player();
            let command = Command::PlayQueue {
                queue: two_track_state().queue, index: 1, position_ms: 0,
                context: "playlist:p".into(), automatic_start: false, start_paused,
            };
            assert_eq!(engine.process_command(command, &auth).await, Ok(true));
            assert_eq!(engine.state.current_index, Some(1));
            assert_eq!(engine.state.playing, !start_paused);
            assert!(engine.play_request_id.is_some());
            assert_eq!(engine.state.queue[1].context, "playlist:p");
            engine.shutdown();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_selection_pause_retry_and_rejection() {
        let (auth_sender, _) = mpsc::unbounded_channel();
        for (new_queue, supersede) in [(false, false), (true, false), (false, true), (true, true)] {
            let (mut engine, _probe, _events) = engine_with_player();
            engine.state = two_track_state();
            engine.session.as_ref().unwrap().shutdown();
            assert_eq!(engine.prepare_session_reconnect(), Some(true));
            let generation = engine.begin_cached_authentication(false);
            let command = if new_queue {
                Command::PlayQueue {
                    queue: engine.state.queue.clone(), index: 1, position_ms: 0,
                    context: String::new(), automatic_start: false, start_paused: false,
                }
            } else {
                Command::PlayQueueIndex { index: 1 }
            };
            assert_eq!(engine.process_command(command, &auth_sender).await, Ok(true));
            assert_eq!(engine.state.current_index, Some(1));
            assert!(engine.state.playing && engine.current_needs_load && engine.player.is_none());
            assert!(engine.process_command(Command::PlayQueueIndex { index: 99 }, &auth_sender).await.is_err());
            assert_eq!(engine.state.current_index, Some(1));
            if supersede {
                assert_eq!(engine.process_command(Command::PlayQueueIndex { index: 0 }, &auth_sender).await, Ok(true));
            }
            let expected_index = if supersede { 0 } else { 1 };
            let expected_track = SpotifyUri::from_uri(&engine.state.queue[expected_index].uri).unwrap();
            let replacement = SinkProbe::new();
            let (player, session) = probe_player(&replacement);
            let (player_sender, mut events) = mpsc::unbounded_channel();
            assert!(engine.on_auth_signal(AuthSignal::Complete {
                generation, result: Ok(connected_handles(player, session)),
            }, player_sender));
            assert_eq!(engine.state.current_index, Some(expected_index));
            assert!(engine.state.playing && !engine.current_needs_load);
            let loaded = tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(signal) = events.recv().await {
                    if let PlayerSignal::Event { event: PlayerEvent::Loading { track_id, position_ms, .. }, .. } = signal {
                        return (track_id, position_ms);
                    }
                }
                panic!("replacement did not report its load");
            }).await.unwrap();
            assert_eq!(loaded, (expected_track, 0));
            engine.shutdown();
        }

        // Pause cancels selection; transport retry retains intent.
        for pause in [false, true] {
            let (mut engine, _probe, _events) = engine_with_player();
            engine.state = two_track_state();
            let generation = engine.begin_cached_authentication(false);
            assert_eq!(engine.process_command(Command::PlayQueueIndex { index: 1 }, &auth_sender).await, Ok(true));
            let (player_sender, _) = mpsc::unbounded_channel();
            assert!(engine.on_auth_signal(AuthSignal::Complete {
                generation, result: Err(AuthFailure::Unreachable("network offline".to_owned())),
            }, player_sender.clone()));
            assert!(engine.state.playing && engine.current_needs_load);
            assert_eq!(engine.state.error.as_deref(), Some("network offline"));
            if pause {
                assert_eq!(engine.process_command(Command::Pause, &auth_sender).await, Ok(true));
                assert!(!engine.state.playing && engine.state.error.as_deref() == Some("network offline"));
            }
            let generation = engine.begin_cached_authentication(false);
            assert_eq!(engine.state.playing, !pause);
            let replacement = SinkProbe::new();
            let (player, session) = probe_player(&replacement);
            assert!(engine.on_auth_signal(AuthSignal::Complete {
                generation, result: Ok(connected_handles(player, session)),
            }, player_sender));
            assert_eq!((engine.state.current_index, engine.state.playing, engine.current_needs_load), (Some(1), !pause, pause));
            engine.shutdown();
        }

        // Rejected authentication cancels accepted selection; idle dead session keeps Play intent.
        let (mut engine, _probe, _events) = engine_with_player();
        let generation = engine.begin_cached_authentication(false);
        assert_eq!(engine.process_command(Command::PlayQueueIndex { index: 0 }, &auth_sender).await, Ok(true));
        let (player_sender, _) = mpsc::unbounded_channel();
        assert!(engine.on_auth_signal(AuthSignal::Complete {
            generation, result: Err(AuthFailure::Rejected("grant rejected".to_owned())),
        }, player_sender));
        assert!(!engine.state.playing && engine.state.current_index.is_none() && engine.state.queue.is_empty());
        assert_eq!(engine.state.auth_state, AuthState::NeedsLogin);
        assert_eq!(engine.state.error.as_deref(), Some("grant rejected"));
        assert_eq!(engine.next_work_deadline(), None);

        let (mut engine, _probe, _events) = engine_with_player();
        engine.state.playing = false;
        engine.session.as_ref().unwrap().shutdown();
        assert_eq!(engine.next_work_deadline(), None);
        assert_eq!(engine.prepare_session_reconnect(), Some(true));
        engine.begin_cached_authentication(false);
        assert!(engine.auth_running && engine.process_command(Command::Play, &auth_sender).await.unwrap());
        assert!(engine.state.playing);
        engine.shutdown();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pause_and_handover_preserve_playhead_and_loop_pass() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state.playing = true;
        engine.update_position(42_000);
        note_audio(&mut engine);
        assert_eq!(engine.pause(), Ok(true));
        let position = engine.state.position_ms;
        for event in [
            PlayerEvent::Playing { play_request_id: 7, track_id: track_uri(), position_ms: 1 },
            PlayerEvent::Paused { play_request_id: 7, track_id: track_uri(), position_ms: 1 },
        ] {
            engine.on_player_event(event);
            assert!(!engine.state.playing && engine.state.position_ms == position);
        }
        assert!(engine.on_audio_signal(AudioSignal::OutputStalled { revision: engine.audio_revision }));
        assert!(!engine.state.playing && engine.audio_unavailable.is_some() && engine.current_needs_load);
        let replacement = SinkProbe::new();
        let (player, _) = probe_player(&replacement);
        let (player_sender, _) = mpsc::unbounded_channel();
        assert!(engine.on_auth_signal(AuthSignal::PlayerRebuilt {
            generation: engine.generation, normalisation: false, result: Ok(playback_handles(player)),
        }, player_sender));
        assert!(!engine.state.playing && engine.state.position_ms == position && engine.current_needs_load);
        engine.shutdown();

        for (output_loss, paused) in [(false, false), (true, false), (false, true), (true, true)] {
            let (mut engine, _probe, _events) = engine_with_player();
            engine.state = edited_playback_state(100_000, Vec::new(), Some(loop_range(20_000, 40_000, 3)));
            engine.state.playing = !paused;
            engine.loop_pass = 2;
            engine.current_load_produced_audio = true;
            engine.audio_revision = u64::MAX;
            engine.update_position(25_000);
            engine.position_anchor = Some((25_000, Instant::now() - Duration::from_secs(2)));
            if output_loss {
                assert!(engine.on_audio_signal(AudioSignal::OutputStalled { revision: engine.audio_revision }));
            } else {
                engine.normalisation.store(true, Ordering::Release);
            }
            let replacement = SinkProbe::new();
            let (player, _) = probe_player(&replacement);
            let (player_sender, mut events) = mpsc::unbounded_channel();
            assert!(engine.on_auth_signal(AuthSignal::PlayerRebuilt {
                generation: engine.generation, normalisation: !output_loss, result: Ok(playback_handles(player)),
            }, player_sender));
            if paused {
                assert_eq!(engine.state.position_ms, 25_000);
                assert!(!engine.state.playing && engine.current_needs_load);
                assert_eq!(engine.play(), Ok(true));
            } else {
                assert!((27_000..28_000).contains(&engine.state.position_ms));
            }
            assert_eq!(engine.loop_pass, 2);
            receive_load(&mut events).await;
            assert!(engine.on_audio_signal(AudioSignal::LoopBoundary { revision: engine.audio_revision, position_ms: 20_000 }));
            assert_eq!(engine.loop_pass, 3);
            assert!(!engine.on_audio_signal(AudioSignal::LoopBoundary { revision: engine.audio_revision, position_ms: 20_000 }));
            engine.shutdown();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn natural_eof_advances_respecting_pause_and_drops_preload() {
        // Late natural EOF advances a paused queue without starting playback.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = two_track_state();
        engine.state.playing = true;
        note_audio(&mut engine);
        engine.update_position(engine.state.duration_ms);
        assert_eq!(engine.pause(), Ok(true));
        assert!(engine.on_player_event(track_ended(&engine, 7)));
        assert_eq!((engine.state.current_index, engine.state.playing), (Some(1), false));
        engine.shutdown();

        // Natural advance moves the row and drops the preload in the same handler.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = two_track_state();
        engine.state.playing = true;
        note_audio(&mut engine);
        engine.update_position(engine.state.duration_ms - 1_000);
        assert!(engine.tick_playback_health());
        let next = engine.state.queue[1].uri.clone();
        assert_eq!(engine.preload_row().map(|row| row.uri.clone()), Some(next));
        engine.update_position(engine.state.duration_ms);
        assert!(engine.on_player_event(track_ended(&engine, 7)));
        assert_eq!(engine.state.current_index, Some(1));
        assert!(engine.preload_row().is_none());
        engine.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn shuffled_repeat_all_restarts_the_only_eligible_row_at_genuine_eof() {
        for with_other_rows in [false, true] {
            let (mut engine, _probe, _events) = engine_with_player();
            engine.playlist_checkpoints.set_account(Some("listener".to_owned()));
            engine.track_edits = TrackEditStore::in_memory();
            let mut rows = playback_state(240_000).queue;
            if with_other_rows {
                rows.push(contextual_track(QUEUE_IDS[0], "playlist:mix"));
                rows.push(unavailable_track(QUEUE_IDS[1]));
                engine.set_playlist_track_excluded("mix", QUEUE_IDS[0], true).unwrap();
            }
            engine.state.repeat = RepeatMode::Context;
            engine.state.shuffle = true;
            engine.play_playlist_queue(rows, 0, "playlist:mix".to_owned(), false, false, None, true).unwrap();
            let end_track = |engine: &mut Engine| {
                note_audio(engine);
                engine.update_position(engine.state.duration_ms);
                let play_request_id = engine.play_request_id.unwrap();
                assert!(engine.on_player_event(track_ended(engine, play_request_id)));
                play_request_id
            };
            for _ in 0..2 {
                let metadata = engine.queue_metadata(None).unwrap();
                assert!(metadata.upcoming.is_empty() && metadata.repeat_current_on_eof);
                let finished_request = end_track(&mut engine);
                assert!(engine.state.playing);
                assert_eq!((engine.state.current_index, engine.state.position_ms), (Some(0), 0));
                assert_ne!(engine.play_request_id, Some(finished_request));
            }

            if with_other_rows {
                let current = engine.current_track().unwrap().id.clone();
                engine.set_playlist_track_excluded("mix", &current, true).unwrap();
                assert!(!engine.queue_metadata(None).unwrap().repeat_current_on_eof);
                end_track(&mut engine);
            } else {
                let request = engine.play_request_id.unwrap();
                assert!(fail_current_row(&mut engine, request));
                fire_due_retry(&mut engine);
                let retry = engine.play_request_id.unwrap();
                assert!(fail_current_row(&mut engine, retry));
            }
            assert!(!engine.state.playing, "an excluded or failed row must not repeat");
            assert_eq!(engine.playlist_queue_status("mix"), "none");
            engine.shutdown();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_output_ready_and_decode_failed_signals() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state.playing = false;
        engine.audio_probe_backoff = AUDIO_PROBE_BACKOFF_MAX;
        assert!(!engine.on_audio_signal(AudioSignal::OutputReady { revision: engine.audio_revision.wrapping_sub(1) }));
        assert_eq!(engine.audio_probe_backoff, AUDIO_PROBE_BACKOFF_MAX);
        assert!(!engine.on_audio_signal(AudioSignal::OutputReady { revision: engine.audio_revision }));
        assert_eq!(engine.audio_probe_backoff, AUDIO_PROBE_BACKOFF_MIN);
        assert!(!engine.state.playing);

        let mut engine = playing_engine();
        engine.state.playing = true;
        note_audio(&mut engine);
        assert!(!engine.on_audio_signal(AudioSignal::DecodeFailed { revision: engine.audio_revision.wrapping_sub(1) }));
        assert!(!engine.loading_failed);
        assert!(engine.on_audio_signal(AudioSignal::DecodeFailed { revision: engine.audio_revision }));
        assert!(engine.loading_failed && engine.state.playing && engine.retry_current_at.is_some() && engine.audio_unavailable.is_none());
    }

    #[test]
    fn ordered_cursor_next_skips_blocked_rows_and_wraps_in_context_repeat() {
        let mut rows = playlist_queue(&QUEUE_IDS);
        rows[2].unavailable = true;
        let store = store_with_exclusions(&[("playlist", QUEUE_IDS[1])]);
        let mut engine = engine_with_queue(store, rows, 0);
        engine.state.playing = false;
        engine.state.repeat = RepeatMode::Track;

        engine.set_queue_cursor(3, 5_000).unwrap();
        assert_eq!((engine.state.current_index, engine.state.position_ms), (Some(3), 5_000));
        assert_eq!(engine.history, [0]);
        assert!(engine.queue_metadata(None).unwrap().upcoming.is_empty());

        engine.set_repeat(RepeatMode::Context).unwrap();
        engine.set_queue_cursor(0, 0).unwrap();
        assert_eq!(engine.state.current_index, Some(0));
        assert_eq!(engine.history, [0, 3]);
    }

    #[test]
    fn remote_cursor_and_metadata_corrections() {
        let mut engine = shuffling_engine(store_with_exclusions(&[]), 0, &[3, 2, 1]);
        engine.state.playing = false;
        let rows = engine.rows_revision;
        engine.set_queue_cursor(2, 12_000).unwrap();
        assert_eq!((engine.state.current_index, engine.rows_revision, engine.state.position_ms), (Some(2), rows, 12_000));
        assert_eq!(engine.history, [0, 1]);
        assert_eq!(engine.upcoming_indices(), vec![3]);
        assert!(engine.current_needs_load);
        engine.set_queue_cursor(1, 1_000).unwrap();
        assert_eq!(engine.history, [0]);
        assert_eq!(engine.upcoming_indices(), vec![2, 3]);
        engine.state.repeat = RepeatMode::Context;
        engine.set_queue_cursor(3, 0).unwrap();
        assert_eq!(engine.history, [0, 1, 2]);
        assert!(engine.upcoming_indices().len() == 3 && !engine.upcoming_indices().contains(&3));
        assert!(engine.set_queue_cursor(99, 0).is_err());
        assert_eq!(engine.state.current_index, Some(3));

        // Remote cursor starts the loop pass of its own position.
        let (mut engine, _) = test_engine();
        engine.state = two_track_state();
        for track in &mut engine.state.queue {
            track.effective_edit = Some(TrackEdit { cuts: Vec::new(), loop_range: Some(loop_range(20_000, 40_000, 3)) });
        }
        engine.loop_pass = 3;
        engine.set_queue_cursor(1, 0).unwrap();
        assert_eq!(engine.loop_pass, 1);
        engine.set_playback_speed(1.5).unwrap();
        assert_eq!(engine.loop_pass, 1);
        assert!(engine.play().is_err());
        assert_eq!(engine.loop_pass, 1);
        engine.set_queue_cursor(1, 50_000).unwrap();
        assert_eq!(engine.loop_pass, 3);

        // Metadata corrections publish once and empty orders clear the plan.
        let (mut engine, buffer) = test_engine();
        engine.state = two_track_state();
        engine.state.queue.push(engine.state.queue[0].clone());
        engine.emit_state().unwrap();
        let uri = engine.state.queue[0].uri.clone();
        assert!(engine.update_loaded_metadata(&uri, 180_000, "corrected"));
        engine.emit_state().unwrap();
        assert!(!engine.update_loaded_metadata(&uri, 180_000, "corrected"));
        engine.emit_state().unwrap();
        engine.set_queue_cursor(2, 0).unwrap();
        engine.emit_state().unwrap();
        let values = captured_states(&buffer);
        assert_eq!((values[1].0.queue[0].name.as_str(), values[1].0.queue[2].duration_ms), ("corrected", 180_000));
        assert_ne!(values[0].0.queue_revision, values[1].0.queue_revision);
        assert_eq!(values[1].0.queue_revision, values[2].0.queue_revision);
        assert!(Arc::ptr_eq(&values[1].0.queue, &values[2].0.queue));
        assert!(Arc::ptr_eq(&values[2].0.queue, &values[3].0.queue));
        assert!(values[3].0.upcoming.is_empty());
        assert_ne!(values[2].0.order_revision, values[3].0.order_revision);
    }

    #[test]
    fn preview_and_restore_lease_transitions() {
        // 1. Restore installs paused unloaded playhead and skips blocked index.
        let (mut engine, _) = test_engine();
        engine.state.ready = true;
        let playable = TrackRef {
            uri: "spotify:track:1abcdefghijklmnopqrstu".to_owned(),
            duration_ms: 240_000,
            ..TrackRef::default()
        };
        let queue = vec![unavailable_track("0abcdefghijklmnopqrstu"), playable.clone()];
        assert_eq!(engine.restore_queue(queue, 0, 42_000, String::new(), 0, false, false, false), Ok(true));
        assert_eq!((engine.state.current_index, engine.state.position_ms, engine.state.duration_ms), (Some(1), 0, playable.duration_ms));
        assert!(!engine.state.playing && engine.current_needs_load && engine.play_request_id.is_none());

        // 2. Guarded restore is a no-op after a real queue wins (even with invalid snapshot).
        let (mut engine, _) = test_engine();
        engine.state = playback_state(240_000);
        engine.state.playing = true;
        let orig = engine.state.queue.clone();
        assert_eq!(engine.restore_queue(vec![TrackRef::default()], 4, 12_000, String::new(), 1, true, true, false), Ok(false));
        assert_eq!((engine.state.queue.len(), engine.state.queue[0].uri.as_str()), (orig.len(), orig[0].uri.as_str()));
        assert!(engine.state.playing && !engine.preview_mode);

        // 3. Stale preview lease cannot overwrite newer preview.
        engine.preview_mode = true;
        engine.preview_lease_id = 22;
        assert_eq!(engine.restore_queue(vec![TrackRef::default()], 4, 12_000, String::new(), 11, true, false, false), Ok(false));
        assert!(engine.preview_mode && engine.preview_lease_id == 22 && engine.state.playing);

        // 4. Failed preview replacement transfers lease ownership to the new lease.
        engine.preview_lease_id = 1;
        let track = engine.state.queue[0].clone();
        engine.preview_track_edit(track.clone(), vec![range(10_000, 20_000), range(15_000, 25_000)], None, 5_000, 2).unwrap_err();
        assert!(engine.preview_mode && engine.preview_lease_id == 2 && engine.state.queue[0].uri == track.uri);
        assert_eq!(engine.restore_queue(vec![track.clone()], 0, 42_000, String::new(), 2, true, false, false), Ok(true));
        assert!(!engine.preview_mode && engine.preview_lease_id == 0);

        // 5. Failed first preview does not enter preview or claim a lease.
        engine.preview_track_edit(track.clone(), vec![range(20_000, 10_000)], None, 5_000, 3).unwrap_err();
        assert!(!engine.preview_mode && engine.preview_lease_id == 0 && engine.state.queue[0].uri == track.uri);

        // 6. Invalid restore does not leave preview or stop playback; failed resume leaves real queue paused in error.
        engine.state.playing = true;
        engine.preview_mode = true;
        engine.preview_lease_id = 1;
        engine.restore_queue(vec![TrackRef::default()], 4, 12_000, String::new(), 1, true, false, false).unwrap_err();
        assert!(engine.preview_mode && engine.state.playing && engine.state.queue[0].uri == track.uri);
        assert_eq!(engine.restore_queue(vec![track], 0, 42_000, String::new(), 1, true, true, false), Ok(true));
        assert!(!engine.preview_mode && engine.preview_lease_id == 0 && !engine.state.playing && engine.state.error.is_some());
        assert_eq!((engine.state.current_index, engine.state.position_ms), (Some(0), 42_000));
    }

    #[test]
    fn preview_draft_validation_and_state() {
        let track = TrackRef { duration_ms: 240_000, ..track_ref() };
        let cuts = vec![range(1_000, 2_500), range(10_000, 12_000)];
        let lr = Some(loop_range(20_000, 25_000, 2));
        let preview = with_preview_edit(track.clone(), cuts.clone(), lr).expect("valid draft");
        assert_eq!(preview.effective_edit, Some(TrackEdit { cuts: cuts.clone(), loop_range: lr }));

        let (mut engine, buffer) = test_engine();
        engine.state = playback_state(track.duration_ms);
        engine.state.queue = vec![preview];
        engine.emit_state().unwrap();
        assert_eq!(captured_states(&buffer)[0].0.queue[0].effective_edit, Some(TrackEdit { cuts, loop_range: lr }));
        assert!(with_preview_edit(track, vec![range(10_000, 12_000), range(11_000, 13_000)], None).is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn listening_history_preview_repeat_and_stall() {
        let uri = track_uri();
        // Repeated preview updates keep history empty through pause, delayed echo, EOF, and shutdown.
        let (mut engine, _dir) = history_playing_engine();
        let probe = SinkProbe::new();
        let (player, session) = probe_player(&probe);
        engine.player = Some(player);
        engine.session = Some(session);
        let track = engine.state.queue[0].clone();
        assert!(engine.preview_track_edit(track.clone(), vec![range(1_000, 2_000)], None, 5_000, 1).is_ok());
        engine.play_request_id = Some(8);
        assert!(!engine.on_player_event(PlayerEvent::Playing { play_request_id: 8, track_id: uri.clone(), position_ms: 5_000 }));
        assert_eq!(engine.pause(), Ok(true));
        engine.on_player_event(PlayerEvent::Playing { play_request_id: 8, track_id: uri.clone(), position_ms: 6_000 });
        assert!(!engine.state.playing);
        assert!(engine.preview_track_edit(track, vec![range(3_000, 4_000)], None, 7_000, 2).is_ok());
        engine.play_request_id = Some(9);
        assert!(!engine.on_player_event(PlayerEvent::Playing { play_request_id: 9, track_id: uri.clone(), position_ms: 7_000 }));
        assert!(engine.on_player_event(PlayerEvent::EndOfTrack {
            play_request_id: 9, track_id: uri.clone(), decoder_revision: engine.audio_revision,
        }));
        assert!(history_rows(&engine).is_empty());
        engine.shutdown();
        assert!(history_rows(&engine).is_empty());

        // Stalled output stops the listening-history wall clock.
        let (mut engine, _dir) = history_playing_engine();
        let probe = SinkProbe::new();
        let (player, session) = probe_player(&probe);
        engine.player = Some(player);
        engine.session = Some(session);
        engine.on_player_event(PlayerEvent::Playing { play_request_id: 7, track_id: uri, position_ms: 5_000 });
        listened(&mut engine);
        note_audio(&mut engine);
        assert!(engine.on_audio_signal(AudioSignal::OutputStalled { revision: engine.audio_revision }));
        let paused_ms = history_rows(&engine)[0].row.ms_played;
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(history_rows(&engine)[0].row.ms_played, paused_ms);
    }

    #[test]
    fn listening_history_preview_close_and_presentation() {
        let uri = track_uri();
        // Normal playback is finalized before preview, and preview events never create history rows.
        let (mut engine, _dir) = history_playing_engine();
        engine.on_player_event(PlayerEvent::Playing { play_request_id: 7, track_id: uri.clone(), position_ms: 5_000 });
        listened(&mut engine);
        assert_eq!(history_rows(&engine).len(), 1);
        let track = engine.state.queue[0].clone();
        assert!(engine.preview_track_edit(track, vec![range(1_000, 2_000)], None, 5_000, 1).is_err());
        assert!(engine.preview_mode);
        let rows = history_rows(&engine);
        assert_eq!((rows.len(), rows[0].row.track_id.as_str(), rows[0].row.completed), (1, "0123456789ABCDEFGHIJKL", false));
        engine.play_request_id = Some(8);
        assert!(!engine.on_player_event(PlayerEvent::Playing { play_request_id: 8, track_id: uri.clone(), position_ms: 5_000 }));
        assert_eq!(history_rows(&engine).len(), 1);

        // Normal queue replacement leaves preview without persisting it.
        let (mut engine, _dir) = history_playing_engine();
        let preview_track = engine.state.queue[0].clone();
        assert!(engine.preview_track_edit(preview_track, vec![range(1_000, 2_000)], None, 5_000, 1).is_err());
        assert!(engine.play_queue(vec![TrackRef { duration_ms: 240_000, ..track_ref() }], 0, 0, "library".to_owned()).is_err());
        assert!(!engine.preview_mode);
        engine.play_request_id = Some(10);
        engine.on_player_event(PlayerEvent::Playing { play_request_id: 10, track_id: uri.clone(), position_ms: 0 });
        listened(&mut engine);
        let rows = history_rows(&engine);
        assert_eq!((rows.len(), rows[0].row.track_id.as_str(), rows[0].row.context.as_str()), (1, "0123456789ABCDEFGHIJKL", "library"));

        // Unexpected player close finalizes history to disk, and presentation mode neither reads nor writes it.
        let (mut engine, dir) = history_playing_engine();
        engine.on_player_event(PlayerEvent::Playing { play_request_id: 7, track_id: uri.clone(), position_ms: 5_000 });
        listened(&mut engine);
        engine.player_generation = Some(0);
        assert!(engine.on_player_signal(PlayerSignal::Closed { generation: 0 }));
        drop(engine);
        let journal = dir.path().join("listening_history.jsonl");
        let archived = std::fs::read(&journal).unwrap();
        assert_eq!(std::str::from_utf8(&archived).unwrap().lines().filter(|l| !l.is_empty()).count(), 1);
        assert!(!dir.path().join("listening_history_active.json").exists());

        let (tx, _rx) = mpsc::unbounded_channel();
        let mut pres = Engine::new(
            tx, no_path_cache(), PathBuf::new(), PathBuf::new(), dir.path().to_path_buf(),
            false, device_present(), device_always_present(), true,
        );
        assert!(history_rows(&pres).is_empty());
        assert!(!pres.set_spotify_listening_enabled(true));
        pres.state = playback_state(240_000);
        pres.state.playing = true;
        pres.play_request_id = Some(7);
        pres.on_player_event(PlayerEvent::Playing { play_request_id: 7, track_id: uri, position_ms: 5_000 });
        listened(&mut pres);
        pres.player_generation = Some(0);
        pres.on_player_signal(PlayerSignal::Closed { generation: 0 });
        assert!(history_rows(&pres).is_empty());
        pres.save_track_edit("0123456789ABCDEFGHIJKL".to_owned(), 240_000, vec![range(1_000, 2_000)], None).unwrap();
        assert!(pres.track_edit_status("0123456789ABCDEFGHIJKL", None).definition.is_some());
        pres.shutdown();
        assert_eq!(std::fs::read(&journal).unwrap(), archived);
        assert!(!dir.path().join("listening_history_active.json").exists());
        assert!(!dir.path().join("track_edits.json").exists());
    }

    fn playlist_queue(ids: &[&str]) -> Vec<TrackRef> {
        ids.iter()
            .map(|id| contextual_track(id, "playlist:playlist"))
            .collect()
    }

    const QUEUE_IDS: [&str; 4] = [
        "0abcdefghijklmnopqrstu",
        "1abcdefghijklmnopqrstu",
        "2abcdefghijklmnopqrstu",
        "3abcdefghijklmnopqrstu",
    ];

    fn shuffling_engine(store: TrackEditStore, current: usize, pool: &[usize]) -> Engine {
        let mut engine = engine_with_queue(store, playlist_queue(&QUEUE_IDS), current);
        engine.state.shuffle = true;
        engine.shuffle_pool = pool.to_vec();
        engine.random_state = 0x2545_f491_4f6c_dd1d;
        engine
    }

    fn assert_shuffle_pool_invariants(engine: &Engine) {
        if !engine.state.shuffle {
            assert!(engine.shuffle_pool.is_empty());
            return;
        }
        let mut seen = std::collections::HashSet::new();
        for index in &engine.shuffle_pool {
            assert!(*index < engine.state.queue.len());
            assert!(Some(*index) != engine.state.current_index);
            assert!(seen.insert(*index));
        }
    }

    #[test]
    fn automatic_progression_and_exclusion_isolation() {
        // Permanent unavailability is skipped by every progression strategy.
        let playable = TrackRef { uri: "spotify:track:1abcdefghijklmnopqrstu".to_owned(), ..TrackRef::default() };
        let queue = vec![
            playable.clone(),
            unavailable_track("2abcdefghijklmnopqrstu"),
            unavailable_track("3abcdefghijklmnopqrstu"),
            playable,
        ];
        assert_eq!(first_available_from(&queue, 1), Some(3));
        assert_eq!(first_available_wrapping(&queue, 2), Some(3));
        let mut engine = engine_with_queue(store_with_exclusions(&[]), queue, 0);
        assert_eq!(engine.take_next_index_with_skip(false, false), Some(3));
        engine.state.current_index = Some(3);
        engine.state.repeat = RepeatMode::Context;
        assert_eq!(engine.take_next_index_with_skip(false, false), Some(0));
        let blocked = vec![unavailable_track("4abcdefghijklmnopqrstu"), unavailable_track("5abcdefghijklmnopqrstu")];
        assert_eq!(first_available_from(&blocked, 0), None);
        engine.state.queue = blocked;
        engine.state.current_index = Some(0);
        assert_eq!(engine.take_next_index_with_skip(false, false), None);

        // Automatic start skips excluded rows; direct play, index play, and restore accept them.
        let queue = playlist_queue(&QUEUE_IDS[..2]);
        let (mut auto_eng, _) = test_engine();
        auto_eng.track_edits = store_with_exclusions(&[("playlist", QUEUE_IDS[0])]);
        assert!(auto_eng.play_queue_with_automatic_start(queue.clone(), 0, 12_000, "playlist:playlist".into(), true, true).is_err());
        assert_eq!(auto_eng.state.current_index, Some(1));

        let (mut direct, _) = test_engine();
        direct.track_edits = store_with_exclusions(&[("playlist", QUEUE_IDS[0])]);
        direct.state.shuffle = true;
        assert!(direct.play_queue(queue.clone(), 0, 12_000, "playlist:playlist".into()).is_err());
        assert_eq!(direct.state.current_index, Some(0));

        let (mut idx_eng, _) = test_engine();
        idx_eng.track_edits = store_with_exclusions(&[("playlist", QUEUE_IDS[0])]);
        idx_eng.state.queue = queue.clone();
        idx_eng.state.current_index = Some(1);
        idx_eng.state.duration_ms = 180_000;
        assert!(idx_eng.play_queue_index(0).is_err());
        assert_eq!(idx_eng.state.current_index, Some(0));

        let (mut restored, _) = test_engine();
        restored.track_edits = store_with_exclusions(&[("playlist", QUEUE_IDS[0])]);
        assert_eq!(restored.restore_queue(queue, 0, 42_000, String::new(), 0, false, false, false), Ok(true));
        assert_eq!((restored.state.current_index, restored.state.position_ms, restored.current_needs_load), (Some(0), 42_000, true));

        // Ordered Next, natural EOF, repeat-context wrap, and shuffle pool all skip excluded rows.
        let mut engine = engine_with_queue(store_with_exclusions(&[("playlist", QUEUE_IDS[1])]), playlist_queue(&QUEUE_IDS[..3]), 0);
        assert_eq!(sequential_automatic_index(&engine.state.queue, 0, RepeatMode::Off, &engine.track_edits), Some(2));
        assert!(engine.advance(false).is_err() && engine.state.current_index == Some(2));
        engine.state.current_index = Some(0);
        engine.history.clear();
        assert!(engine.advance(true).is_err() && engine.state.current_index == Some(2));
        engine.state.current_index = Some(0);
        engine.state.shuffle = true;
        engine.rebuild_shuffle_pool();
        assert_eq!(engine.shuffle_pool, vec![2]);
        assert_eq!(engine.take_next_index_with_skip(false, false), Some(2));

        let mut wrap = engine_with_queue(store_with_exclusions(&[("playlist", QUEUE_IDS[0])]), playlist_queue(&QUEUE_IDS[..3]), 2);
        wrap.state.repeat = RepeatMode::Context;
        assert_eq!(sequential_automatic_index(&wrap.state.queue, 2, RepeatMode::Context, &wrap.track_edits), Some(1));
        assert_eq!(wrap.take_next_index_with_skip(false, false), Some(1));

        // Repeat-one continues a manually started excluded current; toggling current exclusion does not pause.
        let mut r1 = engine_with_queue(store_with_exclusions(&[("playlist", QUEUE_IDS[0])]), playlist_queue(&QUEUE_IDS[..1]), 0);
        r1.state.repeat = RepeatMode::Track;
        assert_eq!((r1.take_next_index_with_skip(true, false), r1.peek_next_index()), (Some(0), Some(0)));

        let mut live = engine_with_queue(store_with_exclusions(&[]), playlist_queue(&QUEUE_IDS[..2]), 0);
        live.state.position_ms = 7_500;
        assert_eq!(live.set_playlist_track_excluded("playlist", QUEUE_IDS[0], true), Ok(()));
        assert_eq!((live.state.current_index, live.state.playing, live.state.position_ms), (Some(0), true, 7_500));
        assert!(live.track_edit_status(QUEUE_IDS[0], Some("playlist")).excluded_from_automatic_playback);

        // All-excluded queues have no automatic target; playlist exclusions stay isolated per playlist.
        let all_ex = store_with_exclusions(&[("playlist", QUEUE_IDS[0]), ("playlist", QUEUE_IDS[1])]);
        let two = playlist_queue(&QUEUE_IDS[..2]);
        assert_eq!(first_automatic_from(&two, 0, &all_ex), None);
        assert_eq!(first_automatic_wrapping(&two, 1, &all_ex), None);
        assert_eq!(sequential_automatic_index(&two, 0, RepeatMode::Context, &all_ex), None);
        let mut all_eng = engine_with_queue(all_ex, two, 0);
        all_eng.state.repeat = RepeatMode::Context;
        assert_eq!(all_eng.take_next_index_with_skip(false, false), None);

        let isolated_store = store_with_exclusions(&[("one", QUEUE_IDS[0])]);
        let mixed = vec![
            contextual_track(QUEUE_IDS[0], "playlist:one"),
            contextual_track(QUEUE_IDS[0], "album:one"),
            contextual_track(QUEUE_IDS[0], "playlist:two"),
        ];
        assert!(!automatic_track_eligible(&isolated_store, &mixed[0]));
        assert!(automatic_track_eligible(&isolated_store, &mixed[1]));
        assert!(automatic_track_eligible(&isolated_store, &mixed[2]));
        assert_eq!(first_automatic_from(&mixed, 0, &isolated_store), Some(1));
    }

    #[test]
    fn automatic_shuffle_start_distribution_and_edge_cases() {
        let queue = vec![
            contextual_track(QUEUE_IDS[0], "playlist:playlist"),
            contextual_track(QUEUE_IDS[1], "playlist:playlist"),
            unavailable_track(QUEUE_IDS[2]),
            contextual_track(QUEUE_IDS[3], "playlist:playlist"),
        ];
        let mut drawn = std::collections::HashSet::new();
        for seed in 1..=32 {
            let (mut engine, _) = test_engine();
            engine.track_edits = store_with_exclusions(&[("playlist", QUEUE_IDS[1])]);
            engine.state.shuffle = true;
            engine.random_state = seed;
            assert!(engine.play_queue_with_automatic_start(queue.clone(), 0, 0, "playlist:playlist".into(), true, true).is_err());
            let expected = engine.state.current_index.unwrap();
            assert!([0, 3].contains(&expected));
            drawn.insert(expected);
            assert_eq!(engine.upcoming_indices(), vec![3 - expected]);
            assert_shuffle_pool_invariants(&engine);

            let (mut paused, _) = test_engine();
            paused.track_edits = store_with_exclusions(&[("playlist", QUEUE_IDS[1])]);
            paused.state.shuffle = true;
            paused.random_state = seed;
            paused.restore_queue(queue.clone(), 0, 0, "playlist:playlist".into(), 0, false, false, true).unwrap();
            assert_eq!((paused.state.current_index, paused.upcoming_indices(), paused.state.playing), (Some(expected), vec![3 - expected], false));
            assert_shuffle_pool_invariants(&paused);
            paused.restore_queue(queue.clone(), 1, 12_000, "playlist:playlist".into(), 0, false, false, false).unwrap();
            assert_eq!((paused.state.current_index, paused.state.position_ms), (Some(1), 12_000));
        }
        assert_eq!(drawn, std::collections::HashSet::from([0, 3]));

        for has_eligible in [false, true] {
            let mut q = vec![contextual_track(QUEUE_IDS[0], "playlist:playlist"), unavailable_track(QUEUE_IDS[1])];
            if has_eligible {
                q.push(contextual_track(QUEUE_IDS[2], "playlist:playlist"));
            }
            let (mut engine, _) = test_engine();
            engine.track_edits = store_with_exclusions(&[("playlist", QUEUE_IDS[0])]);
            engine.state.shuffle = true;
            engine.restore_queue(q, 0, 0, "playlist:playlist".into(), 0, false, false, true).unwrap();
            assert_eq!(engine.state.current_index, has_eligible.then_some(2));
            assert!(engine.upcoming_indices().is_empty() && !engine.state.playing);
        }
    }

    #[test]
    fn upcoming_indices_across_shuffle_repeat_and_exclusions() {
        let mut engine = engine_with_queue(store_with_exclusions(&[("playlist", QUEUE_IDS[2])]), playlist_queue(&QUEUE_IDS), 0);
        assert_eq!(engine.upcoming_indices(), vec![1, 3]);
        engine.state.shuffle = true;
        engine.rebuild_shuffle_pool();
        let popped: Vec<usize> = engine.shuffle_pool.iter().rev().copied().collect();
        assert_eq!(engine.upcoming_indices(), popped);
        engine.shuffle_pool = vec![3, 2, 1];
        assert_eq!(engine.upcoming_indices(), vec![1, 3]);

        let mut wrap = engine_with_queue(store_with_exclusions(&[("playlist", QUEUE_IDS[1])]), playlist_queue(&QUEUE_IDS), 2);
        wrap.state.repeat = RepeatMode::Context;
        assert_eq!(wrap.upcoming_indices(), vec![3, 0, 2]);
        wrap.state.current_index = None;
        assert_eq!(wrap.upcoming_indices(), vec![0, 2, 3]);

        let mut r1 = engine_with_queue(store_with_exclusions(&[]), playlist_queue(&QUEUE_IDS), 0);
        r1.state.repeat = RepeatMode::Track;
        assert_eq!(r1.upcoming_indices(), vec![1, 2, 3]);
    }

    #[test]
    fn shuffle_pool_repairs_on_remove_move_add_and_jump() {
        // Remove non-current shifts bag; remove current drops promoted replacement.
        let mut engine = shuffling_engine(store_with_exclusions(&[]), 0, &[3, 2, 1]);
        assert_eq!(engine.remove_queue(2), Ok(true));
        assert_eq!((engine.shuffle_pool.clone(), engine.upcoming_indices()), (vec![2, 1], vec![1, 2]));
        assert_shuffle_pool_invariants(&engine);

        let mut engine = shuffling_engine(store_with_exclusions(&[]), 1, &[3, 2, 0]);
        assert!(engine.remove_queue(1).is_err());
        assert_eq!((engine.state.current_index, engine.shuffle_pool.clone()), (Some(1), vec![2, 0]));
        assert_shuffle_pool_invariants(&engine);

        // Move remaps bag and current identically; moving onto current keeps it out of bag.
        let mut engine = shuffling_engine(store_with_exclusions(&[]), 1, &[3, 2, 0]);
        assert_eq!(engine.move_queue(0, 3), Ok(true));
        assert_eq!((engine.state.current_index, engine.shuffle_pool.clone()), (Some(0), vec![2, 1, 3]));
        assert_shuffle_pool_invariants(&engine);

        let mut engine = shuffling_engine(store_with_exclusions(&[]), 2, &[3, 1, 0]);
        assert_eq!(engine.move_queue(0, 2), Ok(true));
        assert_eq!(engine.state.current_index, Some(1));
        assert_shuffle_pool_invariants(&engine);

        // Move and remove preserve/remap Previous history visits accurately.
        let mut engine = shuffling_engine(store_with_exclusions(&[]), 3, &[1]);
        engine.history = VecDeque::from([1, 0, 1]);
        assert_eq!(engine.move_queue(0, 2), Ok(true));
        assert_eq!((engine.history.clone(), engine.state.current_index), (VecDeque::from([0, 2, 0]), Some(3)));
        engine.state.position_ms = 5_000;
        assert_eq!(engine.previous_index(), None);
        engine.state.position_ms = 0;
        for (target, id) in [(0, QUEUE_IDS[1]), (2, QUEUE_IDS[0]), (0, QUEUE_IDS[1])] {
            assert!(engine.previous().is_err());
            assert_eq!((engine.state.current_index, engine.state.queue[target].id.as_str()), (Some(target), id));
            assert_shuffle_pool_invariants(&engine);
        }
        assert!(engine.history.is_empty() && engine.previous_index().is_none());

        let mut engine = shuffling_engine(store_with_exclusions(&[]), 3, &[2, 1, 0]);
        engine.history = VecDeque::from([0, 1, 2, 1, 3, 2]);
        assert_eq!(engine.remove_queue(1), Ok(true));
        assert_eq!((engine.history.clone(), engine.state.current_index), (VecDeque::from([0, 1, 2, 1]), Some(2)));
        assert!(engine.previous().is_err());
        assert_eq!((engine.state.current_index, engine.state.queue[1].id.as_str()), (Some(1), QUEUE_IDS[2]));
        assert_shuffle_pool_invariants(&engine);

        // Appending one or a batch preserves history and survivor order; background appends splice into interior positions.
        let mut engine = shuffling_engine(store_with_exclusions(&[]), 2, &[3]);
        engine.history = VecDeque::from([0, 1]);
        assert_eq!(engine.add_queue(contextual_track("4abcdefghijklmnopqrstu", "playlist:playlist"), "playlist:playlist".into()), Ok(true));
        assert_eq!(engine.add_queue_batch(vec![
            contextual_track("5abcdefghijklmnopqrstu", "playlist:playlist"),
            contextual_track("6abcdefghijklmnopqrstu", "playlist:playlist"),
        ], "playlist:playlist".into(), false), Ok(true));
        assert_eq!(engine.priority_queue, VecDeque::from([4, 5, 6]));
        assert_eq!((engine.history.clone(), engine.state.current_index), (VecDeque::from([0, 1]), Some(2)));
        for (target, id) in [(1, QUEUE_IDS[1]), (0, QUEUE_IDS[0])] {
            assert!(engine.previous().is_err());
            assert_eq!((engine.state.current_index, engine.state.queue[target].id.as_str()), (Some(target), id));
            assert_shuffle_pool_invariants(&engine);
        }

        let mut engine = shuffling_engine(store_with_exclusions(&[]), 0, &[]);
        for ordinal in 4..8u32 {
            engine.state.queue.push(contextual_track(&format!("0abcdefghijklmnopqrst{ordinal}"), "playlist:playlist"));
        }
        engine.shuffle_pool = vec![2, 7, 4, 1, 6, 3, 5];
        assert_eq!(engine.add_queue_batch(vec![contextual_track("0abcdefghijklmnopqrst9", "playlist:playlist")], "playlist:playlist".into(), true), Ok(true));
        assert!(engine.shuffle_pool.contains(&8));
        assert_eq!(engine.shuffle_pool.iter().copied().filter(|&i| i != 8).collect::<Vec<_>>(), vec![2, 7, 4, 1, 6, 3, 5]);
        assert_shuffle_pool_invariants(&engine);

        let mut engine = shuffling_engine(store_with_exclusions(&[]), 0, &[3, 2, 1]);
        assert_eq!(engine.add_queue_batch(vec![
            contextual_track("4abcdefghijklmnopqrstu", "playlist:playlist"),
            contextual_track("5abcdefghijklmnopqrstu", "playlist:playlist"),
        ], "playlist:playlist".into(), true), Ok(true));
        assert_eq!(engine.shuffle_pool.iter().copied().filter(|&i| i < 4).collect::<Vec<_>>(), vec![3, 2, 1]);
        assert!(engine.shuffle_pool.contains(&4) && engine.shuffle_pool.contains(&5));
        assert_shuffle_pool_invariants(&engine);

        let mut engine = shuffling_engine(store_with_exclusions(&[]), 0, &[3, 2, 1]);
        let mut interior = false;
        for ordinal in 4..24u32 {
            let added = engine.state.queue.len();
            assert_eq!(engine.add_queue_batch(vec![contextual_track(&format!("{ordinal:02}bcdefghijklmnopqrstu"), "playlist:playlist")], "playlist:playlist".into(), true), Ok(true));
            let at = engine.shuffle_pool.iter().position(|&i| i == added).unwrap();
            interior |= at > 0 && at + 1 < engine.shuffle_pool.len();
        }
        assert!(interior);
        assert_shuffle_pool_invariants(&engine);

        // play_queue_index drops only the jumped-to row from the bag.
        let mut engine = shuffling_engine(store_with_exclusions(&[]), 0, &[3, 2, 1]);
        assert!(engine.play_queue_index(2).is_err());
        assert_eq!((engine.state.current_index, engine.shuffle_pool.clone()), (Some(2), vec![3, 1]));
        assert_shuffle_pool_invariants(&engine);
    }

    #[test]
    fn shuffle_pool_repairs_on_exclusions_preview_and_refill() {
        // Exclusion toggle repairs bag in both directions without redrawing survivors.
        let mut engine = shuffling_engine(store_with_exclusions(&[]), 0, &[3, 2, 1]);
        assert_eq!(engine.set_playlist_track_excluded("playlist", QUEUE_IDS[2], true), Ok(()));
        assert_eq!(engine.shuffle_pool, vec![3, 1]);
        assert_eq!(engine.set_playlist_track_excluded("playlist", QUEUE_IDS[2], false), Ok(()));
        assert!(engine.shuffle_pool.contains(&2));
        assert_eq!(engine.shuffle_pool.iter().copied().filter(|&i| i != 2).collect::<Vec<_>>(), vec![3, 1]);
        assert_shuffle_pool_invariants(&engine);

        // Duplicate track rows all leave/rejoin together.
        let repeated = QUEUE_IDS[0];
        let mut dup = engine_with_queue(store_with_exclusions(&[]), vec![
            contextual_track(QUEUE_IDS[1], "playlist:playlist"),
            contextual_track(repeated, "playlist:playlist"),
            contextual_track(QUEUE_IDS[2], "playlist:playlist"),
            contextual_track(repeated, "playlist:playlist"),
        ], 0);
        dup.state.shuffle = true;
        dup.shuffle_pool = vec![3, 2, 1];
        dup.random_state = 0x2545_f491_4f6c_dd1d;
        assert_eq!(dup.set_playlist_track_excluded("playlist", repeated, true), Ok(()));
        assert_eq!(dup.shuffle_pool, vec![2]);
        assert_eq!(dup.set_playlist_track_excluded("playlist", repeated, false), Ok(()));
        assert!(dup.shuffle_pool.len() == 3 && dup.shuffle_pool.contains(&1) && dup.shuffle_pool.contains(&3));
        assert_shuffle_pool_invariants(&dup);

        // Preview eligibility governs repairs; shuffle-off repairs never resurrect the bag.
        let mut prev = shuffling_engine(store_with_exclusions(&[("playlist", QUEUE_IDS[2])]), 0, &[3, 1]);
        prev.preview_mode = true;
        prev.repair_shuffle_pool_for_eligibility();
        assert!(prev.shuffle_pool.contains(&2));
        assert_shuffle_pool_invariants(&prev);
        prev.preview_mode = false;
        prev.repair_shuffle_pool_for_eligibility();
        assert_eq!(prev.shuffle_pool, vec![3, 1]);

        let mut off = engine_with_queue(store_with_exclusions(&[]), playlist_queue(&QUEUE_IDS), 0);
        for step in 0..3 {
            off.shuffle_pool = vec![3, 2, 1];
            match step {
                0 => assert_eq!(off.move_queue(1, 2), Ok(true)),
                1 => assert_eq!(off.remove_queue(3), Ok(true)),
                _ => assert_eq!(off.add_queue(contextual_track("4abcdefghijklmnopqrstu", "playlist:playlist"), "playlist:playlist".into()), Ok(true)),
            }
            assert!(off.shuffle_pool.is_empty());
        }
        off.shuffle_pool = vec![3, 2, 1];
        assert_eq!(off.set_playlist_track_excluded("playlist", QUEUE_IDS[1], true), Ok(()));
        assert!(off.shuffle_pool.is_empty());

        // Repeat-context refill draws a fresh lap excluding current.
        let mut refill = shuffling_engine(store_with_exclusions(&[]), 0, &[]);
        refill.state.repeat = RepeatMode::Context;
        let next = refill.take_next_index_with_skip(false, false).unwrap();
        assert!(next != 0 && refill.shuffle_pool.len() == 2);
        assert_shuffle_pool_invariants(&refill);
    }

    #[test]
    fn previous_history_and_preload_peek_skip_excluded() {
        let mut prev = engine_with_queue(store_with_exclusions(&[("playlist", QUEUE_IDS[0])]), playlist_queue(&QUEUE_IDS[..3]), 2);
        prev.history = VecDeque::from([1, 0]);
        assert_eq!(prev.previous_index(), Some(1));
        prev.history.clear();
        assert_eq!(prev.previous_index(), Some(1));

        let peek = engine_with_queue(store_with_exclusions(&[("playlist", QUEUE_IDS[1])]), playlist_queue(&QUEUE_IDS[..3]), 0);
        assert_eq!(peek.peek_next_index(), Some(2));
    }

    fn settle_volume(engine: &mut Engine) {
        let pending = engine.pending_volume.as_mut().expect("a volume change is pending");
        pending.changed_at = Instant::now() - VOLUME_PERSIST_QUIET - Duration::from_millis(1);
    }

    fn dragging_engine(cache: librespot_core::cache::Cache) -> (Engine, SinkProbe, EventLog) {
        let probe = SinkProbe::new();
        let (player, session) = probe_player(&probe);
        let (mut engine, buffer) = test_engine_with_cache(
            PathBuf::new(), cache, device_present(), device_always_present(),
        );
        engine.state = playback_state(240_000);
        engine.play_request_id = Some(7);
        engine.player = Some(player);
        engine.session = Some(session);
        (engine, probe, buffer)
    }

    #[test]
    fn setters_and_audio_unavailable_news() {
        let (mut engine, _) = test_engine();
        engine.history.push_back(3);
        engine.shuffle_pool.push(4);
        assert_eq!(engine.set_volume(50), Ok(false));
        assert_eq!(engine.set_shuffle(false), Ok(false));
        assert_eq!(engine.set_repeat(RepeatMode::Off), Ok(false));
        assert_eq!((engine.history.clone(), engine.shuffle_pool.clone()), (VecDeque::from([3]), vec![4]));

        assert_eq!(engine.set_shuffle(true), Ok(true));
        assert!(engine.state.shuffle && engine.history.is_empty());
        assert_eq!(engine.set_repeat(RepeatMode::Context), Ok(true));
        assert_eq!(engine.state.repeat, RepeatMode::Context);

        assert!(audio_unavailable_is_news(None, "no audio output device"));
        assert!(audio_unavailable_is_news(Some("the audio output stopped responding"), "no audio output device"));
        assert!(!audio_unavailable_is_news(Some("no audio output device"), "no audio output device"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn volume_scalar_lane_deferred_persist_and_flush() {
        let (auth_sender, _) = mpsc::unbounded_channel();

        // Scalar lane emits volume event only on change, never full state.
        let (mut engine, _probe, buffer) = dragging_engine(no_path_cache());
        assert_eq!(engine.process_command(Command::SetVolume { percent: 30 }, &auth_sender).await, Ok(false));
        assert_eq!(engine.state.volume, 30);
        let events = drain_events(&buffer);
        assert!(events.len() == 1 && matches!(events[0], EngineEvent::Volume(30)));
        assert_eq!(engine.process_command(Command::SetVolume { percent: 30 }, &auth_sender).await, Ok(false));
        assert!(drain_events(&buffer).is_empty());

        // Drag burst writes once after settling, and again for a later settled change.
        let dir = TempDir::new("volume-cache");
        let cache = librespot_core::cache::Cache::new(None::<PathBuf>, Some(dir.path().to_path_buf()), None::<PathBuf>, None).unwrap();
        let (mut engine, _probe, _buffer) = dragging_engine(cache.clone());
        for percent in [30u8, 31, 32, 33] {
            engine.process_command(Command::SetVolume { percent }, &auth_sender).await.unwrap();
        }
        engine.tick_volume_persist();
        assert_eq!(cache.volume(), None);
        settle_volume(&mut engine);
        engine.tick_volume_persist();
        assert_eq!(cache.volume(), Some(percent_to_volume(33)));
        engine.process_command(Command::SetVolume { percent: 40 }, &auth_sender).await.unwrap();
        engine.tick_volume_persist();
        assert_eq!(cache.volume(), Some(percent_to_volume(33)));
        settle_volume(&mut engine);
        engine.tick_volume_persist();
        assert_eq!(cache.volume(), Some(percent_to_volume(40)));

        // Player construction flushes pending volume before spawning.
        let dir = TempDir::new("volume-rebuild");
        let cache = librespot_core::cache::Cache::new(None::<PathBuf>, Some(dir.path().to_path_buf()), None::<PathBuf>, None).unwrap();
        let (mut engine, _probe, _buffer) = dragging_engine(cache.clone());
        engine.process_command(Command::SetVolume { percent: 62 }, &auth_sender).await.unwrap();
        assert_eq!(cache.volume(), None);
        assert!(engine.set_normalisation(true, &auth_sender));
        assert_eq!(cache.volume(), Some(percent_to_volume(62)));

        // Shutdown flushes pending volume.
        let dir = TempDir::new("volume-shutdown");
        let cache = librespot_core::cache::Cache::new(None::<PathBuf>, Some(dir.path().to_path_buf()), None::<PathBuf>, None).unwrap();
        let (mut engine, _probe, _buffer) = dragging_engine(cache.clone());
        engine.process_command(Command::SetVolume { percent: 25 }, &auth_sender).await.unwrap();
        assert_eq!(cache.volume(), None);
        engine.shutdown();
        assert_eq!(cache.volume(), Some(percent_to_volume(25)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pause_and_advance_transport_intent() {
        let arms: [(&str, fn(&mut Engine)); 3] = [
            ("pending load", |e| e.current_needs_load = true),
            ("failed load", |e| e.loading_failed = true),
            ("decoder EOF", |e| e.loop_decoder_eof = true),
        ];
        for (arm, set_flag) in arms {
            let mut unreachable = playing_engine();
            unreachable.state.playing = true;
            set_flag(&mut unreachable);
            assert!(unreachable.pause().is_err() && unreachable.state.playing, "{arm}");

            let (mut engine, _probe, _events) = engine_with_player();
            engine.state.playing = true;
            set_flag(&mut engine);
            assert_eq!(engine.pause(), Ok(true), "{arm}");
            assert!(!engine.state.playing, "{arm}");
        }

        for (initial_playing, resume, expected_playing) in [
            (false, false, false),
            (false, true, true),
            (true, false, true),
        ] {
            let (mut engine, _probe, _events) = engine_with_player();
            engine.state = two_track_state();
            engine.state.playing = initial_playing;
            assert_eq!(engine.advance_with_current_skip(false, false, resume), Ok(true));
            assert_eq!((engine.state.current_index, engine.state.playing), (Some(1), expected_playing));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_load_retry_pause_and_playhead_hold() {
        // Playing failure arms single retry; paused failure holds without retrying.
        let (mut playing, _probe, _events) = engine_with_player();
        playing.state = two_track_state();
        playing.state.playing = true;
        assert!(fail_current_row(&mut playing, 7));
        assert!(playing.state.current_index == Some(0) && playing.retry_current_at.is_some() && playing.state.playing);

        let (mut paused, _probe, _events) = engine_with_player();
        paused.state = two_track_state();
        paused.state.playing = false;
        assert!(fail_current_row(&mut paused, 7));
        assert!(paused.state.current_index == Some(0) && !paused.state.playing && paused.loading_failed && paused.retry_current_at.is_none());

        // Row is retried once after backoff, ignores own Stopped event, and skips on second failure.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        assert!(fail_current_row(&mut engine, 7));
        let due = engine.retry_current_at.unwrap();
        assert!(due.duration_since(Instant::now()) <= LOAD_RETRY_BACKOFF);
        assert!(!engine.on_player_event(PlayerEvent::Stopped { play_request_id: 7, track_id: track_uri() }));
        assert!(engine.state.playing && !engine.tick_playback_health());
        fire_due_retry(&mut engine);
        assert!(engine.state.current_index == Some(0) && engine.failure_retried && engine.retry_current_at.is_none());
        assert!(fail_current_row(&mut engine, 11));
        assert!(engine.state.current_index == Some(1) && engine.retry_current_at.is_none());

        // Pause cancels an armed retry.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        assert!(fail_current_row(&mut engine, 7) && engine.retry_current_at.is_some());
        assert_eq!(engine.pause(), Ok(true));
        engine.retry_current_at = Some(Instant::now() - Duration::from_millis(1));
        assert!(!engine.tick_playback_health() && !engine.state.playing && engine.state.current_index == Some(0));

        // Silent/failed load holds playhead at load offset so retries never jump to EOF; buffering clears on first packet.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = playback_state(1_000);
        engine.state.playing = true;
        engine.update_position(0);
        engine.position_anchor = Some((0, Instant::now() - Duration::from_secs(9)));
        assert!(!engine.tick_position() && engine.state.position_ms == 0);
        assert!(fail_current_row(&mut engine, 7));
        assert!(!engine.tick_position() && engine.state.position_ms == 0);
        fire_due_retry(&mut engine);
        assert!(engine.state.position_ms == 0 && engine.failure_retried);

        let (mut engine, buffer) = test_engine();
        engine.state = playback_state(240_000);
        engine.state.playing = true;
        engine.update_position(30_000);
        engine.emit_state().unwrap();
        let before = captured_states(&buffer).pop().unwrap().0;
        assert!(before.playing && before.buffering && before.position_ms == 30_000);
        assert!(engine.on_audio_signal(AudioSignal::Output { revision: engine.audio_revision }));
        engine.emit_state().unwrap();
        let after = captured_states(&buffer).pop().unwrap().0;
        assert!(!after.buffering && after.position_ms == 30_000);
        assert!(engine.tick_position() && (30_000..31_000).contains(&engine.state.position_ms));
        assert!(!engine.on_audio_signal(AudioSignal::Output { revision: engine.audio_revision }));
        engine.state.playing = false;
        engine.emit_state().unwrap();
        assert!(!captured_states(&buffer).pop().unwrap().0.buffering);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unavailable_breaker_and_preload_failure_counting() {
        // Consecutive failures trip the breaker and stop playback with an error.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        assert!(fail_current_row(&mut engine, 7) && engine.state.current_index == Some(0));
        fire_due_retry(&mut engine);
        assert!(fail_current_row(&mut engine, 101) && engine.state.current_index == Some(1) && engine.state.playing);
        assert!(fail_current_row(&mut engine, 102));
        assert!(!engine.state.playing && engine.state.current_index == Some(1));
        assert!(engine.retry_current_at.is_none() && engine.state.error.is_some());

        // Isolated failures skip and real audio resets the burst counter.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        for round in 0..UNAVAILABLE_STOP_LIMIT + 1 {
            let index = engine.state.current_index.unwrap();
            assert!(fail_current_row(&mut engine, 300 + round as u64) && engine.state.current_index == Some(index));
            fire_due_retry(&mut engine);
            assert!(fail_current_row(&mut engine, 400 + round as u64) && engine.state.playing);
            assert_eq!(engine.state.current_index, Some((index + 1) % engine.state.queue.len()));
            hear_audio(&mut engine);
            assert!(engine.recent_unavailable.is_empty());
        }

        // Failed preload counts toward the breaker and suppresses further preloads without disturbing playback.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        engine.preload_armed = true;
        let preloaded = SpotifyUri::from_uri(&engine.state.queue[1].uri).unwrap();
        assert!(!engine.on_player_event(PlayerEvent::Unavailable { play_request_id: 7, track_id: preloaded }));
        assert_eq!((engine.state.current_index, engine.state.playing, engine.loading_failed), (Some(0), true, false));
        assert_eq!(engine.recent_unavailable.len(), 1);
        assert!(engine.preload_target().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn end_of_track_distinguishes_genuine_from_silent_or_truncated() {
        // Silent load reporting EndOfTrack is treated as a failed load.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        assert!(!engine.on_player_event(PlayerEvent::Playing { play_request_id: 7, track_id: track_uri(), position_ms: 0 }));
        engine.update_position(3_000);
        assert!(engine.on_player_event(track_ended(&engine, 7)));
        assert!(engine.state.current_index == Some(0) && engine.loading_failed && engine.retry_current_at.is_some());
        assert_eq!(engine.recent_unavailable.len(), 1);

        // Decoder collapsing halfway through audio is also treated as a failed load.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        note_audio(&mut engine);
        engine.update_position(engine.state.duration_ms / 2);
        assert!(engine.on_player_event(track_ended(&engine, 7)));
        assert!(engine.state.current_index == Some(0) && engine.loading_failed);

        // Genuine end-of-track after decoded audio advances cleanly.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        assert!(!engine.on_player_event(PlayerEvent::Playing { play_request_id: 7, track_id: track_uri(), position_ms: 0 }));
        note_audio(&mut engine);
        engine.update_position(engine.state.duration_ms);
        assert!(engine.on_player_event(track_ended(&engine, 7)));
        assert!(engine.state.current_index == Some(1) && engine.state.playing && engine.recent_unavailable.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn seek_ignores_buffered_eof_for_its_incumbent_revision_but_accepts_later_eof() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = two_track_state();
        engine.play_queue_index(0).unwrap();
        let request = engine.play_request_id.unwrap();
        note_audio(&mut engine);
        let incumbent_revision = engine.audio_revision;
        let buffered = track_ended(&engine, request);
        assert_eq!(engine.seek_transport(12_000), Ok(true));
        assert_eq!(engine.play_request_id, Some(request));
        assert_ne!(engine.audio_revision, incumbent_revision);

        assert!(!engine.on_player_event(buffered));
        assert_eq!((engine.state.current_index, engine.state.position_ms), (Some(0), 12_000));
        assert!(engine.state.playing && engine.state.error.is_none());

        note_audio(&mut engine);
        engine.update_position(engine.state.duration_ms);
        assert!(engine.on_player_event(track_ended(&engine, request)));
        assert_eq!(engine.state.current_index, Some(1));
        engine.shutdown();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn audio_key_retry_ladder_replacement_pause_and_removal() {
        // 1. Ladder waits 5/10/20/30/30/30s, keeps banner across Loading/Playing echoes, clears on decoded audio.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        let expected = [5, 10, 20, 30, 30, 30].map(Duration::from_secs);
        assert_eq!(&expected[..KEY_RETRY_LADDER.len()], &KEY_RETRY_LADDER[..]);
        for (attempt, wait) in expected.into_iter().enumerate() {
            let failure = if attempt % 2 == 0 { AudioKeyFailure::Refused } else { AudioKeyFailure::Unanswered };
            assert!(withhold_key(&mut engine, 500 + attempt as u64, failure));
            assert!(engine.state.current_index == Some(0) && engine.state.playing && engine.loading_failed);
            let message = match failure {
                AudioKeyFailure::Refused => "Spotify refused this track's audio key. Retrying.",
                AudioKeyFailure::Unanswered => "No reply to the audio key request. Retrying.",
            };
            assert_eq!(engine.playback_error(), Some(message));
            let left = engine.retry_current_at.unwrap().duration_since(Instant::now());
            assert!(left <= wait && left + Duration::from_secs(1) > wait);
            assert!(engine.preload_target().is_none() && !engine.tick_playback_health());
            fire_due_retry(&mut engine);
            assert_eq!((engine.state.current_index, engine.key_retries), (Some(0), attempt + 1));
            let req = engine.play_request_id.unwrap();
            engine.on_player_event(PlayerEvent::Loading { play_request_id: req, track_id: track_uri(), position_ms: 0 });
            assert_eq!(engine.playback_error(), Some(message));
        }
        let req = engine.play_request_id.unwrap();
        engine.on_player_event(PlayerEvent::Playing { play_request_id: req, track_id: track_uri(), position_ms: 0 });
        assert_eq!(engine.playback_error(), Some("No reply to the audio key request. Retrying."));
        note_audio(&mut engine);
        assert!(engine.playback_error().is_none());

        // 2. Clicking another row replaces a held row and resets the ladder on proven sessions.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.session_decoded_audio = true;
        engine.state = five_track_state();
        engine.state.playing = true;
        assert!(withhold_key(&mut engine, 7, AudioKeyFailure::Refused));
        fire_due_retry(&mut engine);
        assert!(withhold_key(&mut engine, 8, AudioKeyFailure::Refused));
        assert_eq!(engine.play_queue_index(2), Ok(true));
        assert!(engine.state.current_index == Some(2) && engine.play_request_id.is_some());
        assert!(engine.retry_current_at.is_none() && engine.key_retries == 0 && !engine.loading_failed);
        assert!(!engine.tick_playback_health() && engine.state.current_index == Some(2));
        assert!(withhold_key(&mut engine, 9, AudioKeyFailure::Refused));
        assert!(engine.retry_current_at.unwrap().duration_since(Instant::now()) <= KEY_RETRY_LADDER[0]);

        // 3. Paused withhold holds without retrying; Play retries; Pause disarms active retry.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = false;
        assert!(withhold_key(&mut engine, 7, AudioKeyFailure::Refused));
        assert!(engine.retry_current_at.is_none());
        assert_eq!(engine.playback_error(), Some("Spotify refused this track's audio key. Press Play to retry."));
        assert_eq!(engine.play(), Ok(true));
        assert!(engine.state.playing && !engine.loading_failed && engine.play_request_id.is_some() && engine.playback_error().is_none());
        assert!(withhold_key(&mut engine, 8, AudioKeyFailure::Unanswered) && engine.retry_deadline().is_some());
        assert_eq!(engine.pause(), Ok(true));
        assert!(engine.retry_deadline().is_none());
        assert_eq!(engine.playback_error(), Some("No reply to the audio key request. Press Play to retry."));

        // 4. Removing a held row clears its retry and error message.
        let (mut emptied, _probe, _events) = engine_with_player();
        emptied.state = playback_state(240_000);
        emptied.state.playing = true;
        assert!(withhold_key(&mut emptied, 7, AudioKeyFailure::Refused));
        assert_eq!(emptied.remove_queue(0), Ok(true));
        assert!(emptied.state.queue.is_empty() && emptied.playback_error().is_none() && emptied.retry_current_at.is_none() && !emptied.loading_failed);

        let (mut stranded, _probe, _events) = engine_with_player();
        stranded.state = playback_state(240_000);
        stranded.state.queue.push(unavailable_track("0123456789ABCDEFGHIJKM"));
        stranded.state.playing = true;
        assert!(withhold_key(&mut stranded, 7, AudioKeyFailure::Refused));
        assert_eq!(stranded.remove_queue(0), Ok(true));
        assert_eq!(stranded.state.current_index, None);
        assert_eq!(stranded.playback_error(), Some("no eligible tracks remain for automatic playback"));
        assert!(stranded.retry_current_at.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn audio_key_free_and_unproven_legacy_refusal_guards() {
        // Free account fails fast without retrying.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        engine.account_premium = false;
        assert!(withhold_key(&mut engine, 77, AudioKeyFailure::Refused));
        assert!(!engine.state.playing && engine.retry_current_at.is_none() && engine.key_retries == 0);
        assert_eq!(engine.playback_error(), Some(PREMIUM_REQUIRED_MESSAGE));

        // Unproven session refused on 2 distinct tracks fast-stops with legacy explanation; decoded audio restores ladder.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        assert!(withhold_key(&mut engine, 7, AudioKeyFailure::Refused));
        assert!(engine.state.playing && engine.retry_current_at.is_some());
        assert_eq!(engine.playback_error(), Some("Spotify refused this track's audio key. Retrying."));
        assert_eq!(engine.play_queue_index(2), Ok(true));
        assert!(withhold_key(&mut engine, 9, AudioKeyFailure::Refused));
        assert!(!engine.state.playing && engine.retry_current_at.is_none() && engine.key_retries == 0);
        assert_eq!(engine.playback_error(), Some(LEGACY_AUDIO_KEY_REFUSED_MESSAGE));
        assert_eq!(engine.play_queue_index(1), Ok(true));
        tokio::time::advance(TRACK_CHANGE_MIN_INTERVAL).await;
        engine.tick_playback_health();
        note_audio(&mut engine);
        assert!(engine.session_decoded_audio && engine.session_refused_key_tracks.is_empty());
        assert_eq!(engine.play_queue_index(3), Ok(true));
        tokio::time::advance(TRACK_CHANGE_MIN_INTERVAL).await;
        engine.tick_playback_health();
        assert!(withhold_key(&mut engine, 11, AudioKeyFailure::Refused));
        assert!(engine.state.playing && engine.retry_current_at.is_some());
        assert_eq!(engine.playback_error(), Some("Spotify refused this track's audio key. Retrying."));

        // Unproven session exhausting refused retries on one track surfaces legacy explanation.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        for attempt in 0..KEY_RETRY_LIMIT {
            assert!(withhold_key(&mut engine, 800 + attempt as u64, AudioKeyFailure::Refused));
            fire_due_retry(&mut engine);
        }
        assert!(withhold_key(&mut engine, 900, AudioKeyFailure::Refused));
        assert!(!engine.state.playing && engine.retry_current_at.is_none());
        assert_eq!(engine.playback_error(), Some(LEGACY_AUDIO_KEY_REFUSED_MESSAGE));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn audio_key_isolation_budget_and_outage_deferral() {
        // Withheld keys never trip the failure breaker or invalidate cache; isolated real failures still do.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        let id = engine.state.queue[0].id.clone();
        for attempt in 0..UNAVAILABLE_STOP_LIMIT + 2 {
            assert!(withhold_key(&mut engine, 600 + attempt as u64, AudioKeyFailure::Refused));
            fire_due_retry(&mut engine);
        }
        assert!(engine.state.playing && engine.state.current_index == Some(0));
        assert!(engine.recent_unavailable.is_empty() && !engine.invalidated_cache_ids.contains(&id));
        engine.recent_track_changes.clear();
        assert!(fail_current_row(&mut engine, 700));
        assert!(engine.recent_unavailable.len() == 1 && engine.invalidated_cache_ids.contains(&id));

        // Key retries and failed-load retries maintain independent counters.
        let (mut keyed, _p1, _e1) = engine_with_player();
        keyed.state = five_track_state();
        keyed.state.playing = true;
        assert!(withhold_key(&mut keyed, 7, AudioKeyFailure::Refused));
        fire_due_retry(&mut keyed);
        assert!(fail_current_row(&mut keyed, 8) && keyed.state.current_index == Some(0));
        assert!(keyed.retry_current_at.unwrap().duration_since(Instant::now()) <= LOAD_RETRY_BACKOFF);

        let (mut failed, _p2, _e2) = engine_with_player();
        failed.state = five_track_state();
        failed.state.playing = true;
        assert!(fail_current_row(&mut failed, 7));
        fire_due_retry(&mut failed);
        assert!(withhold_key(&mut failed, 8, AudioKeyFailure::Refused));
        assert!(failed.retry_current_at.unwrap().duration_since(Instant::now()) <= KEY_RETRY_LADDER[0]);

        // Armed retry waits out an audio outage and fires once the player returns.
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = five_track_state();
        engine.state.playing = true;
        assert!(withhold_key(&mut engine, 7, AudioKeyFailure::Refused));
        let player = engine.player.take();
        engine.audio_unavailable = Some(super::AudioUnavailable { message: "no output device".into(), retry_at: None });
        engine.retry_current_at = Some(Instant::now() - Duration::from_millis(1));
        assert!(!engine.tick_playback_health() && engine.state.playing && engine.retry_current_at.is_some());
        assert!(engine.next_work_deadline().is_none_or(|at| at > Instant::now()));
        engine.audio_unavailable = None;
        engine.player = player;
        assert!(engine.tick_playback_health() && engine.state.playing && engine.play_request_id.is_some());

        // Exhausting budget publishes terminal reason and allows manual Play to restart from rung 0.
        for (failure, retry_message, terminal_message) in [
            (AudioKeyFailure::Refused, "Spotify refused this track's audio key. Retrying.",
                "Spotify refused this track's audio key. Retries stopped. Try this track in the Spotify app."),
            (AudioKeyFailure::Unanswered, "No reply to the audio key request. Retrying.",
                "No reply to the audio key request. Retries stopped. Check your connection."),
        ] {
            let (mut engine, _probe, buffer) = engine_with_player();
            engine.session_decoded_audio = true;
            engine.state = five_track_state();
            engine.state.playing = true;
            let mut waited = Duration::ZERO;
            for attempt in 0..KEY_RETRY_LIMIT {
                assert!(withhold_key(&mut engine, 800 + attempt as u64, failure));
                if attempt == 0 {
                    engine.emit_state().unwrap();
                    let held = captured_states(&buffer).pop().unwrap().0;
                    assert!(held.playing && held.buffering && held.current_index == Some(0) && held.error == retry_message);
                }
                waited += KEY_RETRY_LADDER[attempt.min(KEY_RETRY_LADDER.len() - 1)];
                fire_due_retry(&mut engine);
            }
            assert!((Duration::from_secs(4 * 60)..Duration::from_secs(5 * 60)).contains(&waited));
            assert!(withhold_key(&mut engine, 900, failure));
            engine.emit_state().unwrap();
            let stopped = captured_states(&buffer).pop().unwrap().0;
            assert!(stopped.ready && stopped.current_index == Some(0) && !stopped.playing && !stopped.buffering && stopped.error == terminal_message);
            assert!(engine.retry_current_at.is_none());
            assert_eq!(engine.play(), Ok(true));
            assert!(engine.play_request_id.is_some() && engine.key_retries == 0);
            engine.emit_state().unwrap();
            let retry = captured_states(&buffer).pop().unwrap().0;
            assert!(retry.playing && retry.buffering && retry.error.is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_auth_complete_and_unexpected_player_close_live_session() {
        let (mut engine, _) = test_engine();
        let probe = SinkProbe::new();
        let (player, session) = probe_player(&probe);
        engine.generation = 5;
        let (player_sender, _) = mpsc::unbounded_channel();
        assert!(!engine.on_auth_signal(AuthSignal::Complete {
            generation: 4, result: Ok(connected_handles(player, session.clone())),
        }, player_sender));
        assert!(session.is_invalid());

        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = playback_state(240_000);
        engine.state.playing = true;
        engine.player_generation = Some(0);
        let session = engine.session.clone().unwrap();
        assert!(engine.on_player_signal(PlayerSignal::Closed { generation: 0 }));
        assert!(!engine.state.playing && engine.state.ready && !session.is_invalid() && engine.audio_unavailable.is_some());
        assert_eq!(engine.state.error.as_deref(), Some("Playback stopped unexpectedly; restarting audio player."));
    }

    #[test]
    fn preload_watermark_gating_and_publication() {
        // Failure burst holds back preloads; recovery restores them.
        let mut engine = playing_engine();
        engine.state = two_track_state();
        engine.state.playing = true;
        engine.preload_armed = true;
        assert!(engine.preload_target().is_some());
        engine.record_unavailable(Instant::now());
        assert!(engine.preload_target().is_none());
        engine.clear_unavailable_burst();
        assert!(engine.preload_target().is_some());

        // Watermark threshold (standard track and short track capped at half duration).
        engine.update_position(0);
        assert!(!engine.at_preload_watermark());
        engine.update_position(240_000 - PRELOAD_WATERMARK_MS - 1_000);
        assert!(!engine.at_preload_watermark());
        engine.update_position(240_000 - PRELOAD_WATERMARK_MS);
        assert!(engine.at_preload_watermark());

        let mut short = playing_engine();
        short.state = playback_state(20_000);
        short.state.playing = true;
        short.update_position(9_000);
        assert!(!short.at_preload_watermark());
        short.update_position(10_000);
        assert!(short.at_preload_watermark());

        // Clicking through tracks early never arms preload.
        let mut churn = playing_engine();
        churn.state = five_track_state();
        churn.state.playing = true;
        for _ in 0..5 {
            churn.update_position(2_000);
            churn.tick_playback_health();
            assert!(!churn.preload_armed);
            churn.state.current_index = Some((churn.state.current_index.unwrap() + 1) % 5);
            churn.state.duration_ms = 180_000;
        }

        // Edge-triggered once per load, never while paused, and published via `preload_uri`.
        let (mut engine, buffer) = test_engine();
        engine.state = two_track_state();
        engine.state.playing = false;
        engine.update_position(239_000);
        engine.tick_playback_health();
        assert!(!engine.preload_armed);

        engine.state.playing = true;
        engine.update_position(1_000);
        assert!(!engine.tick_playback_health());
        engine.emit_state().unwrap();
        engine.update_position(239_000);
        assert!(engine.tick_playback_health() && !engine.tick_playback_health());
        engine.emit_state().unwrap();
        engine.update_position(1_000);
        engine.tick_playback_health();
        assert!(engine.preload_armed);
        engine.emit_state().unwrap();

        let values = captured_states(&buffer);
        let next = engine.state.queue[1].uri.as_str();
        assert!(values[0].0.preload_uri.is_empty());
        assert_eq!((values[1].0.preload_uri.as_str(), values[2].0.preload_uri.as_str()), (next, next));
    }

    fn episode_ref(id: &str, duration_ms: u32) -> TrackRef {
        TrackRef { id: id.to_owned(), uri: format!("spotify:episode:{id}"), duration_ms, ..TrackRef::default() }
    }

    #[test]
    fn loop_eof_races_and_play_reload() {
        // Decoder EOF arriving before the audible loop marker reloads on the marker.
        let mut engine = playing_engine();
        engine.state.playing = true;
        engine.state.queue[0].effective_edit = Some(TrackEdit {
            cuts: Vec::new(), loop_range: Some(loop_range(1_500, 2_000, 2)),
        });
        note_audio(&mut engine);
        assert!(!engine.on_player_event(track_ended(&engine, 7)));
        assert!(engine.loop_decoder_eof);
        assert!(engine.on_audio_signal(AudioSignal::LoopBoundary { position_ms: 1_500, revision: engine.audio_revision }));
        assert_eq!(engine.state.position_ms, 1_500);
        assert!(!engine.loop_decoder_eof);

        // Decoder EOF arriving after an audible marker immediately reloads and consumes the pending jump.
        let mut raced = playing_engine();
        raced.state.playing = true;
        raced.state.queue[0].effective_edit = Some(TrackEdit {
            cuts: Vec::new(), loop_range: Some(loop_range(900, 1_000, 2)),
        });
        note_audio(&mut raced);
        raced.loop_jump_pending = true;
        assert!(raced.on_player_event(track_ended(&raced, 7)));
        assert_eq!(raced.state.position_ms, 900);
        assert!(!raced.loop_jump_pending);

        // Manual play after decoder EOF reloads instead of calling play on EndOfTrack.
        let (mut reload, _) = test_engine();
        reload.state = edited_playback_state(100_000, Vec::new(), Some(loop_range(20_000, 40_000, 2)));
        reload.state.position_ms = 25_000;
        reload.loop_pass = 1;
        reload.loop_decoder_eof = true;
        assert!(reload.play().is_err());
        assert!(!reload.loop_decoder_eof);

        // EOF at or after loop end advances immediately without waiting for a marker.
        for position_ms in [40_000, 80_000] {
            let mut at_end = playing_engine();
            at_end.state.duration_ms = 100_000;
            at_end.state.queue[0].duration_ms = 100_000;
            at_end.state.queue[0].effective_edit = Some(TrackEdit {
                cuts: Vec::new(), loop_range: Some(loop_range(20_000, 40_000, 3)),
            });
            at_end.state.position_ms = position_ms;
            at_end.reset_loop_pass_for_position(position_ms);
            note_audio(&mut at_end);
            assert_eq!(at_end.loop_pass, 3);
            assert!(at_end.on_player_event(track_ended(&at_end, 7)));
            assert!(!at_end.loop_decoder_eof && !at_end.loop_jump_pending);
            assert_eq!(at_end.state.position_ms, 100_000);
        }
    }

    #[test]
    fn loop_pass_derivation_markers_and_speed_preservation() {
        for (position_ms, expected_pass) in [(0, 1), (20_000, 1), (39_999, 1), (40_000, 3), (80_000, 3)] {
            let (mut engine, _) = test_engine();
            engine.state = edited_playback_state(100_000, Vec::new(), Some(loop_range(20_000, 40_000, 3)));
            engine.state.position_ms = position_ms;
            engine.current_needs_load = true;
            engine.seek_source(position_ms).unwrap();
            assert_eq!(engine.loop_pass, expected_pass);
        }
        for (position_ms, expected_pass) in [(0, 1), (20_000, 1), (40_000, 3), (80_000, 3)] {
            let (mut engine, _) = test_engine();
            engine.state = edited_playback_state(100_000, Vec::new(), Some(loop_range(20_000, 40_000, 3)));
            engine.state.position_ms = position_ms;
            assert!(engine.load_current(true).is_err());
            assert_eq!(engine.loop_pass, expected_pass);
        }

        // Preview at or after loop end starts on the completed pass.
        let (mut preview, _) = test_engine();
        let track = TrackRef {
            id: "0123456789ABCDEFGHIJKL".to_owned(),
            uri: "spotify:track:0123456789ABCDEFGHIJKL".to_owned(),
            duration_ms: 100_000,
            ..TrackRef::default()
        };
        assert!(preview.preview_track_edit(track, Vec::new(), Some(loop_range(20_000, 40_000, 2)), 40_000, 1).is_err());
        assert_eq!((preview.state.position_ms, preview.loop_pass), (40_000, 2));

        // Finite loop markers stop after the requested total passes; stale revisions are ignored.
        for play_count in [2, 3] {
            let mut engine = playing_engine();
            engine.state.duration_ms = 100_000;
            engine.state.queue[0].duration_ms = 100_000;
            engine.state.queue[0].effective_edit = Some(TrackEdit {
                cuts: Vec::new(), loop_range: Some(loop_range(20_000, 40_000, play_count)),
            });
            engine.state.playing = true;
            engine.current_needs_load = true;
            for pass in 2..=play_count {
                assert!(engine.on_audio_signal(AudioSignal::LoopBoundary { position_ms: 20_000, revision: engine.audio_revision }));
                assert_eq!(engine.loop_pass, pass);
            }
            assert!(!engine.on_audio_signal(AudioSignal::LoopBoundary { position_ms: 20_000, revision: engine.audio_revision }));
            assert_eq!(engine.loop_pass, play_count);
        }

        let mut stale = playing_engine();
        stale.state.queue[0].effective_edit = Some(TrackEdit {
            cuts: Vec::new(), loop_range: Some(loop_range(20_000, 40_000, 2)),
        });
        let old_rev = stale.audio_revision;
        stale.invalidate_audio_signals();
        assert!(!stale.on_audio_signal(AudioSignal::LoopBoundary { position_ms: 20_000, revision: old_rev }));
        assert_eq!(stale.loop_pass, 1);

        // Speed reconfiguration preserves the active pass inside the loop and finishes at loop end.
        let (mut speed, _) = test_engine();
        speed.state = edited_playback_state(100_000, Vec::new(), Some(loop_range(20_000, 40_000, 3)));
        speed.current_needs_load = true;
        speed.state.position_ms = 25_000;
        speed.loop_pass = 2;
        assert_eq!(speed.set_playback_speed(1.5), Ok(true));
        assert_eq!(speed.loop_pass, 2);
        speed.state.position_ms = 40_000;
        assert_eq!(speed.set_playback_speed(2.0), Ok(true));
        assert_eq!(speed.loop_pass, 3);
    }

    #[test]
    fn playback_speed_validation_serialization_boundaries_and_resume() {
        // Valid speeds do not restart paused/loaded audio; invalid speeds fail cleanly.
        let (mut engine, _) = test_engine();
        engine.state = edited_playback_state(100_000, Vec::new(), Some(loop_range(20_000, 40_000, 3)));
        engine.state.position_ms = 25_000;
        engine.state.playing = false;
        engine.loop_pass = 2;
        engine.loop_decoder_eof = true;
        engine.loop_jump_pending = true;
        engine.history.push_back(0);
        let queue = serde_json::to_value(&engine.state.queue).unwrap();
        for speed in [0.5, 3.0, 4.0, 1.0] {
            assert_eq!(engine.set_playback_speed(speed), Ok(true));
            assert_eq!((engine.state.position_ms, engine.state.playing, engine.loop_pass), (25_000, false, 2));
            assert!(engine.loop_decoder_eof && engine.loop_jump_pending && engine.history == [0]);
            assert_eq!(serde_json::to_value(&engine.state.queue).unwrap(), queue);
        }
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.499, 4.001] {
            assert!(engine.set_playback_speed(invalid).is_err());
            assert_eq!((engine.state.playback_speed(), engine.state.position_ms), (1.0, 25_000));
        }
        assert_eq!(engine.set_playback_speed(1.0), Ok(false));

        // Both track and episode speeds ride the state line and apply to a restored queue before playback.
        let (mut restored, buffer) = test_engine();
        restored.state.ready = true;
        let speeds = PlaybackSpeeds { track: 1.25, episode: 1.75 };
        assert_eq!(restored.set_playback_speeds(speeds), Ok(true));
        assert_eq!(restored.set_playback_speeds(speeds), Ok(false));
        let song = TrackRef { uri: "spotify:track:1abcdefghijklmnopqrstu".to_owned(), duration_ms: 240_000, ..TrackRef::default() };
        assert_eq!(restored.restore_queue(vec![song, episode_ref("2abcdefghijklmnopqrstu", 300_000)], 1, 60_000, String::new(), 0, false, false, false), Ok(true));
        assert_eq!(restored.state.playback_speed(), 1.75);
        restored.emit_state().unwrap();
        let state = captured_states(&buffer).pop().unwrap().0;
        assert_eq!((state.playback_speed, state.audible_playback_speed, state.track_speed, state.episode_speed), (1.75, 1.75, 1.25, 1.75));
        for invalid in [f32::NAN, 0.25, 4.5] {
            assert!(restored.set_playback_speeds(PlaybackSpeeds { track: 1.0, episode: invalid }).is_err());
            assert!(restored.set_playback_speeds(PlaybackSpeeds { track: invalid, episode: 1.0 }).is_err());
            assert_eq!(restored.state.speeds, speeds);
        }

        // Speed boundary settles the old rate before projecting the new rate; stale revisions ignored.
        let (mut bound, _) = test_engine();
        bound.state = playback_state(100_000);
        bound.state.playing = true;
        bound.current_load_produced_audio = true;
        bound.audio_revision = u64::MAX;
        let start = Instant::now();
        bound.position_anchor = Some((10_000, start));
        bound.state.speeds.track = 4.0;
        bound.audible_speed = Some(1.0);
        let boundary = start + Duration::from_millis(150);
        assert!(bound.on_audio_signal(AudioSignal::SpeedBoundary { speed: 4.0, revision: bound.audio_revision, at: boundary }));
        assert_eq!(bound.state.position_ms, 10_150);
        assert!(bound.tick_position_at(boundary + Duration::from_millis(100)));
        assert_eq!(bound.state.position_ms, 10_550);
        assert!(!bound.on_audio_signal(AudioSignal::SpeedBoundary { speed: 0.5, revision: bound.audio_revision - 1, at: boundary }));
        assert_eq!(bound.state.position_ms, 10_550);

        // Resuming discarded output starts the consumer clock at the paused decoder offset.
        let (mut resume, _) = test_engine();
        resume.state = edited_playback_state(100_000, Vec::new(), Some(loop_range(20_000, 40_000, 3)));
        resume.state.playing = false;
        resume.update_position(25_000);
        resume.loop_pass = 2;
        resume.current_load_produced_audio = true;
        resume.audio_revision = u64::MAX;
        resume.audio_start_position_ms = 0;
        let transition = resume.prepare_audio_resume().expect("decoder-owned transition");
        assert!((transition.commit)());
        assert_eq!((resume.state.position_ms, resume.state.playing, resume.loop_pass), (25_000, false, 2));
        assert_eq!((resume.source_position_after_audio(0.0), resume.source_position_after_audio(300.0)), (25_000, 25_300));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_natural_boundary_switches_to_the_next_items_speed_and_back() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state = two_track_state();
        let song = engine.state.queue[1].clone();
        engine.state.queue[1] = episode_ref("0123456789ABCDEFGHIJKE", 300_000);
        engine.state.queue.push(song);
        engine.state.playing = true;
        assert_eq!(engine.set_playback_speeds(PlaybackSpeeds { track: 1.0, episode: 1.5 }), Ok(true));
        assert_eq!(engine.state.playback_speed(), 1.0);

        note_audio(&mut engine);
        engine.update_position(engine.state.duration_ms);
        assert!(engine.on_player_event(track_ended(&engine, 7)));
        assert_eq!((engine.state.current_index, engine.state.playing, engine.state.playback_speed(), engine.audible_speed), (Some(1), true, 1.5, None));

        assert_eq!(engine.set_playback_speed(2.0), Ok(true));
        assert_eq!(engine.state.speeds, PlaybackSpeeds { track: 1.0, episode: 2.0 });

        let episode = SpotifyUri::from_uri(&engine.state.queue[1].uri).unwrap();
        engine.play_request_id = Some(8);
        note_audio(&mut engine);
        engine.update_position(engine.state.duration_ms);
        assert!(engine.on_player_event(PlayerEvent::EndOfTrack {
            play_request_id: 8, track_id: episode, decoder_revision: engine.audio_revision,
        }));
        assert_eq!((engine.state.current_index, engine.state.playback_speed()), (Some(2), 1.0));
        engine.shutdown();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn active_session_reconnect_preservation_eof_and_handover() {
        // Active reconnect preserves projection and blocks competing rebuilds until handover.
        let (mut engine, _) = test_engine();
        engine.state = playback_state(240_000);
        engine.state.playing = true;
        note_audio(&mut engine);
        engine.position_anchor = Some((10_000, Instant::now() - Duration::from_secs(2)));
        engine.play_request_id = Some(7);
        let session = librespot_core::Session::new(librespot_core::SessionConfig::default(), None);
        session.shutdown();
        engine.session = Some(session);
        let generation = engine.generation;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        assert!(engine.player_rebuild_is_current(generation, false));

        assert_eq!(engine.prepare_session_reconnect(), Some(true));
        assert!(engine.state.playing && engine.tick_position());
        assert!((11_900..12_500).contains(&engine.state.position_ms));
        assert!(engine.set_normalisation(true, &sender) && receiver.try_recv().is_err());

        let reconnect_generation = engine.begin_cached_authentication(true);
        assert_ne!(reconnect_generation, generation);
        assert!(engine.auth_running && engine.state.playing && engine.session.is_some());
        assert!(engine.set_normalisation(false, &sender) && receiver.try_recv().is_err());
        assert!(!engine.on_player_signal(PlayerSignal::Event {
            generation,
            event: PlayerEvent::Playing { play_request_id: 7, track_id: track_uri(), position_ms: 1 },
        }));
        let before_handover = engine.state.position_ms;
        engine.stop_playback_handles();
        assert!(engine.state.position_ms >= before_handover && engine.state.playing && engine.session.is_none());

        // A preserved player stops cleanly on EOF during transport retry backoff.
        let (mut eof_engine, _probe, _events) = engine_with_player();
        eof_engine.state = two_track_state();
        eof_engine.state.playing = true;
        let eof_gen = eof_engine.generation;
        eof_engine.player_generation = Some(eof_gen);
        note_audio(&mut eof_engine);
        eof_engine.update_position(240_000);
        eof_engine.begin_cached_authentication(true);
        eof_engine.auth_running = false;
        eof_engine.awaiting_transport_retry = true;
        let reconnect = Instant::now() + RECONNECT_BACKOFF_MAX;
        eof_engine.next_reconnect = Some(reconnect);
        assert!(eof_engine.player.is_some());
        assert!(eof_engine.on_player_signal(PlayerSignal::Event {
            generation: eof_gen,
            event: track_ended(&eof_engine, 7),
        }));
        assert_eq!((eof_engine.state.current_index, eof_engine.state.playing, eof_engine.current_needs_load), (Some(1), true, true));
        assert!(eof_engine.play_request_id.is_none() && eof_engine.next_work_deadline() == Some(reconnect));

        // Handover drops the old player/sink while preserving listening duration and resume intent.
        let (mut handover, _) = test_engine();
        handover.state = playback_state(240_000);
        handover.state.playing = true;
        handover.play_request_id = Some(7);
        let old_sink = SinkProbe::new();
        let (old_player, old_session) = probe_player(&old_sink);
        old_session.set_username("listener");
        handover.spotify_listening.set_session(old_session.clone());
        let uri = handover.state.current_uri().unwrap().to_owned();
        handover.spotify_listening.begin(&uri, "", false, false, false);
        let heard = handover.spotify_listening.counter().unwrap();
        heard.pending_packets.store(1, Ordering::Release);
        heard.record(24_000, 48_000, 1.0);
        let old_handle = Arc::downgrade(&old_player);
        handover.player = Some(old_player);
        handover.session = Some(old_session.clone());
        old_session.shutdown();

        assert_eq!(handover.prepare_session_reconnect(), Some(true));
        let generation = handover.begin_cached_authentication(true);
        assert!(old_handle.upgrade().is_some());
        let new_sink = SinkProbe::new();
        let (new_player, new_session) = probe_player(&new_sink);
        new_session.set_username("listener");
        let new_handle = Arc::downgrade(&new_player);
        let (player_sender, _player_receiver) = tokio::sync::mpsc::unbounded_channel();
        assert!(handover.on_auth_signal(AuthSignal::Complete { generation, result: Ok(connected_handles(new_player, new_session)) }, player_sender));
        heard.record(24_000, 48_000, 1.0);
        assert_eq!(heard.durations(), (Duration::from_secs(1), Duration::from_secs(1)));
        assert!(old_handle.upgrade().is_none() && !old_sink.is_alive());
        assert!(new_handle.upgrade().is_some_and(|new| Arc::ptr_eq(handover.player.as_ref().unwrap(), &new)));
        assert!(handover.state.playing && new_sink.is_alive());
        handover.shutdown();

        // Handover without resume intent still tears down the old player and shuts down the old session.
        let (mut paused_handover, _) = test_engine();
        paused_handover.state = playback_state(240_000);
        let old_sink = SinkProbe::new();
        let (old_player, old_session) = probe_player(&old_sink);
        let old_handle = Arc::downgrade(&old_player);
        paused_handover.player = Some(old_player);
        paused_handover.session = Some(old_session.clone());
        let generation = paused_handover.begin_cached_authentication(true);
        let new_sink = SinkProbe::new();
        let (new_player, new_session) = probe_player(&new_sink);
        let (player_sender, _player_receiver) = tokio::sync::mpsc::unbounded_channel();
        assert!(paused_handover.on_auth_signal(AuthSignal::Complete { generation, result: Ok(connected_handles(new_player, new_session)) }, player_sender));
        assert!(old_handle.upgrade().is_none() && !old_sink.is_alive() && old_session.is_invalid());
        assert!(!paused_handover.state.playing && paused_handover.player.is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cold_reconnect_backoff_and_healthy_session() {
        let (mut engine, _) = test_engine();
        engine.state = playback_state(240_000);
        let session = librespot_core::Session::new(librespot_core::SessionConfig::default(), None);
        session.shutdown();
        engine.session = Some(session);
        let generation = engine.generation;
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();

        assert_eq!(engine.prepare_session_reconnect(), Some(true));
        assert_eq!(engine.prepare_session_reconnect(), None);
        engine.next_reconnect = Some(Instant::now() - Duration::from_millis(1));
        assert_eq!(engine.prepare_session_reconnect(), Some(true));
        assert!(engine.reconnect_backoff > RECONNECT_BACKOFF_MIN && engine.reconnect_backoff <= RECONNECT_BACKOFF_MAX);
        engine.next_reconnect = Some(Instant::now() - Duration::from_millis(1));
        assert!(engine.tick_session_health(&sender));
        assert_ne!(engine.generation, generation);
        assert!(!engine.auth_running && !engine.state.playing && engine.state.current_index.is_none() && engine.session.is_none());
        assert_eq!(engine.state.auth_state, AuthState::NeedsLogin);

        // Pre-auth and live sessions schedule no reconnect and reset backoff.
        let (mut healthy, _) = test_engine();
        healthy.next_reconnect = Some(Instant::now());
        healthy.reconnect_backoff = RECONNECT_BACKOFF_MAX;
        assert!(!healthy.tick_session_health(&sender));
        assert!(healthy.next_reconnect.is_none() && healthy.reconnect_backoff == RECONNECT_BACKOFF_MIN);
        healthy.session = Some(librespot_core::Session::new(librespot_core::SessionConfig::default(), None));
        healthy.next_reconnect = Some(Instant::now());
        assert!(!healthy.tick_session_health(&sender) && healthy.next_reconnect.is_none());
    }

    #[test]
    fn unavailable_burst_classifier_and_cadence() {
        let mut engine = playing_engine();
        let start = Instant::now();
        // Observed dead-session cadence (8.9 s, then 6.5 s) stays clustered.
        assert!(!engine.record_unavailable(start).clustered);
        let second = start + Duration::from_millis(8_900);
        assert!(engine.record_unavailable(second).clustered);
        assert!(engine.record_unavailable(second + Duration::from_millis(6_500)).clustered);

        // Isolated failure stays eligible; close follow-up clusters; expiry restores eligibility; rapid track changes protect first failure.
        let mut burst = playing_engine();
        burst.note_track_change(start);
        assert!(!burst.record_unavailable(start + Duration::from_millis(10)).clustered);
        assert!(burst.record_unavailable(start + Duration::from_millis(20)).clustered);
        let quiet = start + TRACK_CHANGE_BURST_WINDOW.max(UNAVAILABLE_BURST_WINDOW) + Duration::from_millis(25);
        assert!(!burst.record_unavailable(quiet).clustered);
        burst.note_track_change(quiet);
        burst.note_track_change(quiet + Duration::from_millis(100));
        assert!(burst.record_unavailable(quiet + Duration::from_millis(200)).clustered);
    }

    #[test]
    fn state_arc_reuse_revisions_drift_heartbeat_and_player_echoes() {
        // Queue Arc reuse across unchanged emissions, bumped revision on move, and f64 precision safety.
        let (mut engine, buffer) = test_engine();
        engine.state = two_track_state();
        let seed = engine.rows_revision;
        engine.emit_state().unwrap();
        engine.emit_state().unwrap();
        assert!(engine.move_queue(1, 0).unwrap());
        engine.emit_state().unwrap();
        let values = captured_states(&buffer);
        assert_eq!(values.len(), 3);
        let rev = values[0].0.queue_revision;
        assert_eq!(rev, seed);
        assert!(Arc::ptr_eq(&values[0].0.queue, &values[1].0.queue) && values[1].0.queue_revision == rev);
        assert!(!Arc::ptr_eq(&values[1].0.queue, &values[2].0.queue) && values[2].0.queue[0].id == values[0].0.queue[1].id);
        assert_eq!(values[2].0.queue_revision as f64, (seed + 1) as f64);
        assert_ne!(rev as f64, values[2].0.queue_revision as f64);

        // Drift tick requires playing + audible anchor, clamps at track end, and emits scalar heartbeat.
        let (mut drift, hb_buf) = test_engine();
        drift.state = playback_state(240_000);
        drift.state.playing = false;
        assert!(!drift.tick_position());
        drift.state.playing = true;
        assert!(!drift.tick_position());
        note_audio(&mut drift);
        assert!(drift.tick_position() && drift.state.position_ms < 1_000);
        drift.update_position(15_000);
        assert!(drift.tick_position() && (15_000..16_000).contains(&drift.state.position_ms));
        drift.emit_position().unwrap();
        let events = drain_events(&hb_buf);
        assert_eq!(events.len(), 1);
        let EngineEvent::Position(hb) = &events[0] else { panic!("expected heartbeat") };
        assert_eq!(hb.duration_ms, 240_000);
        assert!((15_000..16_000).contains(&hb.position_ms));
        drift.state.duration_ms = 30_000;
        drift.update_position(29_950);
        let (_, anchor) = drift.position_anchor.unwrap();
        assert!(drift.tick_position_at(anchor + Duration::from_millis(120)));
        assert_eq!(drift.state.position_ms, 30_000);
        drift.state.playing = false;
        assert!(!drift.tick_position());

        // Stale generations and same-position player echoes do not emit; real position changes do.
        let mut echo = playing_engine();
        echo.state = two_track_state();
        echo.play_request_id = Some(7);
        echo.generation = 9;
        let uri = track_uri();
        assert!(!echo.on_player_signal(PlayerSignal::Event {
            generation: 8, event: PlayerEvent::Playing { play_request_id: 7, track_id: uri.clone(), position_ms: 5_000 },
        }));
        let pos = echo.state.position_ms;
        echo.state.playing = true;
        for event in [
            PlayerEvent::Playing { play_request_id: 7, track_id: uri.clone(), position_ms: pos },
            PlayerEvent::Seeked { play_request_id: 7, track_id: uri.clone(), position_ms: pos },
            PlayerEvent::PositionChanged { play_request_id: 7, track_id: uri.clone(), position_ms: pos },
            PlayerEvent::Paused { play_request_id: 7, track_id: uri.clone(), position_ms: pos },
        ] {
            assert!(!echo.on_player_event(event));
        }
        assert!(echo.state.playing);
        assert!(echo.on_player_event(PlayerEvent::Seeked { play_request_id: 7, track_id: uri.clone(), position_ms: pos + 500 }));
        assert!(echo.on_player_event(PlayerEvent::PositionChanged { play_request_id: 7, track_id: uri, position_ms: pos + 1_000 }));
        assert_eq!(echo.state.position_ms, pos + 1_000);
    }

    #[test]
    fn edited_timeline_serialization_drift_seeks_and_restore() {
        // Edited state & heartbeat serialize compiled scalars while queue metadata stays in source coordinates.
        let (mut engine, buffer) = test_engine();
        engine.state = edited_playback_state(100_000, vec![range(10_000, 60_000)], None);
        engine.update_position(65_000);
        engine.emit_state().unwrap();
        let state = captured_states(&buffer).pop().unwrap().0;
        assert_eq!((state.position_ms, state.duration_ms, state.queue[0].duration_ms), (15_000, 50_000, 100_000));
        engine.update_position(100_000);
        engine.emit_position().unwrap();
        let EngineEvent::Position(hb) = drain_events(&buffer).pop().unwrap() else { panic!("expected heartbeat") };
        assert_eq!((hb.position_ms, hb.duration_ms), (50_000, 50_000));

        // Unedited state preserves source scalars.
        let (mut unedited, u_buf) = test_engine();
        unedited.state = playback_state(100_000);
        unedited.update_position(65_000);
        unedited.emit_state().unwrap();
        let u_state = captured_states(&u_buf).pop().unwrap().0;
        assert_eq!((u_state.position_ms, u_state.duration_ms), (65_000, 100_000));

        // Edited drift crosses a long cut continuously at every speed.
        for (speed, expected_compiled_ms, expected_source_ms) in [
            (0.5, 10_500_u32, 60_500_u32),
            (1.0, 11_500_u32, 61_500_u32),
            (2.0, 13_500_u32, 63_500_u32),
        ] {
            let (mut tick, _) = test_engine();
            tick.state = edited_playback_state(100_000, vec![range(10_000, 60_000)], None);
            tick.state.playing = true;
            tick.state.speeds.track = speed;
            note_audio(&mut tick);
            let anchor = Instant::now();
            tick.position_anchor = Some((9_500, anchor));
            assert!(tick.tick_position_at(anchor + Duration::from_secs(2)));
            assert_eq!(tick.transport_position_and_duration(), (expected_compiled_ms, 50_000));
            assert_eq!(tick.state.position_ms, expected_source_ms);
        }

        // Compiled seeks canonicalize every cut seam to audible source; previous restarts at compiled 0.
        let (mut seek, _) = test_engine();
        seek.state = edited_playback_state(10_000, vec![range(0, 1_000), range(3_000, 6_000), range(9_000, 10_000)], None);
        seek.current_needs_load = true;
        seek.seek_transport(0).unwrap();
        assert_eq!(seek.state.position_ms, 1_000);
        seek.seek_transport(2_000).unwrap();
        assert_eq!(seek.state.position_ms, 6_000);
        seek.seek_transport(u32::MAX).unwrap();
        assert_eq!(seek.state.position_ms, 10_000);
        assert!(!seek.state.queue[0].effective_edit.as_ref().unwrap().cuts.iter().any(|c| c.start_ms <= seek.state.position_ms && seek.state.position_ms < c.end_ms));
        seek.state = edited_playback_state(10_000, vec![range(0, 1_000)], None);
        seek.state.position_ms = 5_000;
        seek.previous().unwrap();
        assert_eq!((seek.state.position_ms, seek.transport_position_and_duration().0), (1_000, 0));

        // Preview and internal loop seeks keep source coordinates.
        let (mut preview, _) = test_engine();
        let track = TrackRef {
            id: "0123456789ABCDEFGHIJKL".to_owned(),
            uri: "spotify:track:0123456789ABCDEFGHIJKL".to_owned(),
            duration_ms: 100_000,
            context: "playlist:playlist".to_owned(),
            ..TrackRef::default()
        };
        assert!(preview.preview_track_edit(track.clone(), vec![range(10_000, 60_000)], None, 40_000, 1).unwrap_err().contains("player"));
        assert_eq!(preview.state.position_ms, 40_000);

        let (mut looped, _) = test_engine();
        looped.state = edited_playback_state(100_000, vec![range(10_000, 60_000)], Some(loop_range(70_000, 80_000, 3)));
        looped.state.playing = true;
        looped.current_needs_load = true;
        for _ in 0..2 {
            assert!(looped.on_audio_signal(AudioSignal::LoopBoundary { position_ms: 70_000, revision: looped.audio_revision }));
        }
        assert_eq!((looped.loop_pass, looped.state.position_ms, looped.transport_position_and_duration()), (3, 70_000, (20_000, 50_000)));

        // Restore maps the compiled snapshot after resolving live track edits.
        let (mut restore, _) = test_engine();
        restore.track_edits = TrackEditStore::in_memory();
        restore.track_edits.save_definition(track.id.clone(), 100_000, vec![range(10_000, 60_000)], None).unwrap();
        restore.track_edits.set_enabled("playlist", &track.id, true).unwrap();
        restore.restore_queue(vec![track], 0, 10_000, String::new(), 0, false, false, false).unwrap();
        assert_eq!((restore.state.position_ms, restore.state.playing, restore.current_needs_load), (60_000, false, true));
        assert_eq!(restore.transport_position_and_duration(), (10_000, 50_000));
    }

    #[test]
    fn previous_navigation_empty_queue_and_move_remap() {
        let mut engine = playing_engine();
        engine.state.position_ms = 0;
        assert_eq!(engine.previous_index(), None);
        engine.state.position_ms = 5_000;
        assert_eq!(engine.previous_index(), None);
        engine.state.position_ms = 500;
        engine.state.current_index = Some(1);
        assert_eq!(engine.previous_index(), Some(0));

        // History pops with bounds guards and falls back cleanly on stale indices.
        engine.history.push_back(0);
        assert_eq!(engine.previous_index(), Some(0));
        engine.history.clear();
        engine.history.push_back(99);
        assert_eq!(engine.previous_index(), Some(0));
        engine.state.current_index = Some(0);
        engine.history.push_back(99);
        assert_eq!(engine.previous_index(), None);

        // Missing player and empty queue transport commands error without panicking.
        engine.state.position_ms = 0;
        assert!(engine.previous().is_err());
        engine.state.queue.clear();
        for index in [Some(0), None] {
            engine.state.current_index = index;
            assert!(engine.previous().is_err() && engine.advance(false).is_err() && engine.load_current(true).is_err());
        }
        engine.state.current_index = Some(0);
        assert!(!engine.on_player_signal(PlayerSignal::Event {
            generation: engine.generation,
            event: PlayerEvent::Playing { play_request_id: 7, track_id: track_uri(), position_ms: 0 },
        }));

        for (cur, from, to, expected) in [(2, 2, 0, 0), (2, 0, 3, 1), (2, 4, 1, 3), (2, 0, 1, 2), (2, 3, 4, 2)] {
            assert_eq!(remap_current_index_after_move(cur, from, to), expected);
        }
    }

    fn engine_with_credentials() -> (TempDir, PathBuf, Engine, EventLog) {
        let dir = TempDir::new("logout");
        let creds_dir = dir.0.join("credentials");
        let creds_file = creds_dir.join("credentials.json");
        std::fs::create_dir_all(&creds_dir).unwrap();
        std::fs::write(&creds_file, "{\"username\":\"test-user\"}").unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let cache = librespot_core::cache::Cache::new(
            Some(creds_dir), Some(dir.0.join("volume")), None::<PathBuf>, None,
        ).unwrap();
        let engine = Engine::new(
            tx, cache, PathBuf::new(), creds_file.clone(), dir.0.clone(),
            false, device_present(), device_always_present(), false,
        );
        (dir, creds_file, engine, Arc::new(std::sync::Mutex::new(rx)))
    }

    #[test]
    fn logout_cold_startup_and_auth_url_clearing() {
        let (_dir, creds_file, mut engine, buffer) = engine_with_credentials();
        engine.state = playback_state(240_000);
        engine.state.playing = true;

        assert!(engine.logout().unwrap());
        assert_eq!(engine.state.auth_state, AuthState::NeedsLogin);
        assert!(!engine.state.ready && !engine.state.playing && engine.state.current_index.is_none() && engine.state.queue.is_empty());
        let published_url = engine.state.auth_url.clone().unwrap();
        assert!(published_url.starts_with("https://accounts.spotify.com/authorize?"));
        assert!(!creds_file.exists());
        engine.emit_state().unwrap();
        let state = captured_states(&buffer).pop().unwrap().0;
        assert_eq!((state.auth_state.as_str(), state.ready, state.auth_url.as_str()), ("needs_login", false, published_url.as_str()));

        // Second logout is an idempotent no-op.
        assert!(engine.logout().unwrap());
        assert_eq!(engine.state.auth_state, AuthState::NeedsLogin);

        // Cold startup without cached credentials enters NeedsLogin without starting an implicit flow.
        let (mut cold, cold_buf) = test_engine();
        cold.state = playback_state(240_000);
        cold.state.playing = true;
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        cold.start_authentication(sender);
        assert!(!cold.auth_running && cold.state.auth_state == AuthState::NeedsLogin && cold.state.auth_url.is_some());
        assert!(!cold.state.playing && cold.state.current_index.is_none() && cold.state.queue.is_empty());
        cold.emit_state().unwrap();
        let cold_state = captured_states(&cold_buf).pop().unwrap().0;
        assert_eq!(cold_state.auth_state, "needs_login");
        assert!(cold_state.auth_url.starts_with("https://accounts.spotify.com/authorize?"));

        // Ready state clears auth_url on the wire.
        let (mut ready, ready_buf) = test_engine();
        ready.state = playback_state(240_000);
        ready.state.auth_url = None;
        ready.emit_state().unwrap();
        let ready_state = captured_states(&ready_buf).pop().unwrap().0;
        assert!(ready_state.auth_url.is_empty() && ready_state.auth_state == "ready");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn login_noop_normalisation_and_oauth_port_binding() {
        // Login is a no-op while ready or while a flow is already running.
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        let mut live = playing_engine();
        live.state.auth_state = AuthState::Ready;
        assert!(live.login(&sender).unwrap() && !live.auth_running && live.state.auth_state == AuthState::Ready);

        let mut running = test_engine().0;
        running.auth_running = true;
        running.state.auth_state = AuthState::Authenticating;
        running.state.auth_url = Some("https://accounts.spotify.com/authorize?running".to_owned());
        assert!(running.login(&sender).unwrap() && running.auth_running);
        assert_eq!(running.state.auth_url.as_deref(), Some("https://accounts.spotify.com/authorize?running"));

        // Normalisation changes during auth or NeedsLogin update the shared atomic without disturbing auth.
        let mut during_auth = test_engine().0;
        let stale_session = librespot_core::Session::new(librespot_core::SessionConfig::default(), None);
        stale_session.shutdown();
        during_auth.session = Some(stale_session);
        during_auth.state.ready = false;
        during_auth.auth_running = true;
        during_auth.state.auth_state = AuthState::Authenticating;
        let generation = during_auth.generation;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(during_auth.set_normalisation(true, &tx));
        assert!(during_auth.normalisation.load(Ordering::Acquire) && during_auth.auth_running);
        assert_eq!(during_auth.generation, generation);
        assert!(rx.try_recv().is_err() && !during_auth.tick_session_health(&tx));

        let mut logged_out = test_engine().0;
        logged_out.enter_needs_login();
        assert!(logged_out.set_normalisation(true, &tx) && logged_out.normalisation.load(Ordering::Acquire));
        assert!(rx.try_recv().is_err() && logged_out.state.auth_state == AuthState::NeedsLogin);

        // OAuth login flow consumes published attempts, prepares fresh ones, holds 127.0.0.1:5588 synchronously, and refuses taken ports.
        let _serialized = crate::auth::lock_oauth_port();
        let mut engine = test_engine().0;
        engine.enter_needs_login();
        let published = engine.state.auth_url.clone().unwrap();
        let (pending, listener, cancel) = engine.begin_login_flow().unwrap();
        assert_eq!((pending.auth_url.as_str(), engine.state.auth_state, engine.auth_running), (published.as_str(), AuthState::Authenticating, true));
        assert!(engine.pending_auth.is_none());
        assert_eq!(listener.address().to_string(), "127.0.0.1:5588");
        assert!(std::net::TcpListener::bind("127.0.0.1:5588").is_err());
        std::net::TcpStream::connect("127.0.0.1:5588").unwrap();
        assert!(!cancel.load(Ordering::Acquire));
        assert!(engine.logout().unwrap() && cancel.load(Ordering::Acquire));
        drop(listener);

        let mut fresh = test_engine().0;
        fresh.state.auth_state = AuthState::NeedsLogin;
        let (pending, listener, _cancel) = fresh.begin_login_flow().unwrap();
        assert!(pending.auth_url.starts_with("https://accounts.spotify.com/authorize?"));
        assert_eq!((fresh.state.auth_state, fresh.state.auth_url.as_deref()), (AuthState::Authenticating, Some(pending.auth_url.as_str())));
        drop(listener);

        let squatter = std::net::TcpListener::bind("127.0.0.1:5588").unwrap();
        let mut blocked = test_engine().0;
        blocked.enter_needs_login();
        let saved_url = blocked.state.auth_url.clone().unwrap();
        let error = blocked.login(&sender).unwrap_err();
        assert!(error.contains("5588"));
        assert_eq!((blocked.state.auth_state, blocked.auth_running, blocked.state.auth_url.as_deref()), (AuthState::NeedsLogin, false, Some(saved_url.as_str())));
        assert!(blocked.pending_auth.is_some());
        drop(squatter);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auth_failure_unreachable_stale_abandonment_and_retry_tick() {
        // Rejected auth returns to NeedsLogin with a regenerated URL and visible error.
        let mut rejected = test_engine().0;
        rejected.state.auth_state = AuthState::Authenticating;
        rejected.state.auth_url = Some("https://accounts.spotify.com/authorize?first".to_owned());
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        assert!(rejected.on_auth_signal(AuthSignal::Complete {
            generation: rejected.generation,
            result: Err(AuthFailure::Rejected("Spotify authentication failed: test".to_owned())),
        }, sender.clone()));
        assert_eq!((rejected.state.auth_state, rejected.state.ready, rejected.auth_running), (AuthState::NeedsLogin, false, false));
        assert_ne!(rejected.state.auth_url.as_deref(), Some("https://accounts.spotify.com/authorize?first"));
        assert_eq!(rejected.state.error.as_deref(), Some("Spotify authentication failed: test"));

        // Unreachable Spotify keeps queue/session intent and arms reconnect backoff.
        let mut unreachable = test_engine().0;
        unreachable.state = playback_state(180_000);
        unreachable.state.ready = false;
        unreachable.state.auth_state = AuthState::Authenticating;
        assert!(unreachable.on_auth_signal(AuthSignal::Complete {
            generation: unreachable.generation,
            result: Err(AuthFailure::Unreachable("could not reach Spotify: no such host is known".to_owned())),
        }, sender.clone()));
        assert_eq!((unreachable.state.auth_state, unreachable.state.ready, unreachable.state.current_index), (AuthState::Authenticating, false, Some(0)));
        assert!(unreachable.state.auth_url.is_none() && unreachable.next_reconnect.is_some() && unreachable.reconnect_backoff > RECONNECT_BACKOFF_MIN);

        // Audio stall during an in-flight reconnect clears stale auth_running so the retry can proceed.
        let (mut stalled, _probe, _events) = engine_with_player();
        stalled.state.playing = true;
        let dead = librespot_core::Session::new(librespot_core::SessionConfig::default(), None);
        dead.shutdown();
        stalled.session = Some(dead);
        stalled.state.ready = false;
        stalled.state.auth_state = AuthState::Authenticating;
        stalled.auth_running = true;
        stalled.next_reconnect = Some(Instant::now() - Duration::from_millis(1));
        let attempt = stalled.generation;
        let (auth_sender, _auth_rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(stalled.on_audio_signal(AudioSignal::OutputStalled { revision: stalled.audio_revision }));
        assert_ne!(stalled.generation, attempt);
        assert!(stalled.audio_unavailable.is_some());
        assert!(!stalled.on_auth_signal(AuthSignal::Complete {
            generation: attempt, result: Err(AuthFailure::Unreachable("no such host".to_owned())),
        }, sender.clone()));
        assert!(!stalled.auth_running);
        let before_retry = stalled.generation;
        assert!(stalled.tick_session_health(&auth_sender));
        assert_ne!(stalled.generation, before_retry);
        assert_eq!(stalled.state.auth_state, AuthState::NeedsLogin);
        assert!(stalled.state.auth_url.is_some());

        // A stale answer must not clear a newer live login flow's flag.
        let _serialized = crate::auth::lock_oauth_port();
        let mut flow = test_engine().0;
        flow.state = playback_state(240_000);
        flow.auth_running = true;
        flow.auth_generation = flow.generation;
        let old_attempt = flow.generation;
        assert!(flow.logout().unwrap() && !flow.auth_running);
        let (_pending, _listener, _cancel) = flow.begin_login_flow().unwrap();
        let live_gen = flow.auth_generation;
        assert!(flow.auth_running && live_gen != old_attempt);
        assert!(!flow.on_auth_signal(AuthSignal::Complete {
            generation: old_attempt, result: Err(AuthFailure::Unreachable("no such host".to_owned())),
        }, sender));
        assert!(flow.auth_running && flow.auth_generation == live_gen && flow.state.auth_state == AuthState::Authenticating);

        // Health tick fires a due retry even with no session attached.
        let mut retry_only = test_engine().0;
        retry_only.session = None;
        retry_only.next_reconnect = Some(Instant::now() - Duration::from_millis(1));
        retry_only.awaiting_transport_retry = true;
        let generation = retry_only.generation;
        assert!(retry_only.tick_session_health(&auth_sender));
        assert!(retry_only.generation != generation && retry_only.reconnect_backoff > RECONNECT_BACKOFF_MIN);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_fatal_rebuild_failure_does_not_leave_the_old_player_running() {
        let (mut engine, _probe, _events) = engine_with_player();
        engine.state.playing = true;
        engine.normalisation.store(true, Ordering::Release);
        let generation = engine.generation;

        assert!(engine.on_auth_signal(
            AuthSignal::PlayerRebuilt {
                generation,
                normalisation: true,
                result: Err(PlaybackError::Fatal("could not initialize software volume: test".to_owned())),
            },
            tokio::sync::mpsc::unbounded_channel().0,
        ));
        assert!(engine.player.is_none() && engine.state.error.is_some() && engine.audio_unavailable.is_some());

        let (auth_sender, _auth_receiver) = tokio::sync::mpsc::unbounded_channel();
        engine.process_command(Command::SetVolume { percent: 30 }, &auth_sender).await.unwrap();
        assert!(engine.state.error.is_some());
    }

    async fn receive_auth_signal(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<AuthSignal>,
    ) -> AuthSignal {
        tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await.expect("auth signal timeout").expect("sender alive")
    }

    async fn receive_load(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<PlayerSignal>) {
        let loaded = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(signal) = receiver.recv().await {
                if matches!(signal, PlayerSignal::Event { event: PlayerEvent::PlayRequestIdChanged { .. }, .. }) {
                    return true;
                }
            }
            false
        }).await;
        assert!(matches!(loaded, Ok(true)), "the engine's load must reach librespot");
    }

    async fn engine_without_output_device(
        engine: &mut Engine,
        device: &Arc<TestAudioDevice>,
    ) -> librespot_core::Session {
        let session = librespot_core::Session::new(librespot_core::SessionConfig::default(), None);
        let cache = librespot_core::cache::Cache::new(None::<PathBuf>, None::<PathBuf>, None::<PathBuf>, None).unwrap();
        let message = match create_playback(session.clone(), cache, false, device.opener()).await {
            Err(PlaybackError::NoOutputDevice(message)) => message,
            other => panic!("expected NoOutputDevice, got {:?}", other.err()),
        };
        let (player_sender, _player_receiver) = tokio::sync::mpsc::unbounded_channel();
        assert!(engine.on_auth_signal(AuthSignal::Complete {
            generation: engine.generation,
            result: Ok(ConnectedSession { session: session.clone(), playback: Err(message), is_premium: true }),
        }, player_sender));
        session
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_output_device_boot_recovery_and_logout_clearing() {
        // Booting without an output device preserves the live browsing session and reports why.
        let device = TestAudioDevice::absent();
        let (mut engine, _) = test_engine_with_audio(PathBuf::new(), device.opener(), device.presence());
        engine.state = playback_state(240_000);
        engine.state.playing = true;
        engine.update_position(42_000);
        let session = engine_without_output_device(&mut engine, &device).await;
        assert_eq!(device.opened(), 0);
        assert!(!session.is_invalid() && engine.state.ready && engine.state.auth_state == AuthState::Ready);
        assert!(engine.state.error.is_some() && engine.player.is_none() && engine.session.is_some());
        assert!(engine.browse_session_clone().is_ok() && engine.player().is_err());
        let (auth_sender, mut auth_receiver) = tokio::sync::mpsc::unbounded_channel();
        assert!(matches!(engine.process_command(Command::Status, &auth_sender).await, Ok(true)));

        // Plugging a device in rebuilds the player once, clears the error, and resumes at 42 s.
        device.plug_in();
        let (player_sender, mut player_receiver) = tokio::sync::mpsc::unbounded_channel();
        engine.audio_unavailable.as_mut().unwrap().retry_at = Some(Instant::now() - Duration::from_millis(1));
        let constructions = device.asked();
        assert!(!engine.tick_audio_device(&auth_sender));
        let signal = receive_auth_signal(&mut auth_receiver).await;
        assert!(engine.on_auth_signal(signal, player_sender));
        assert_eq!((device.asked(), device.opened()), (constructions + 1, 1));
        assert!(engine.player.is_some() && engine.audio_unavailable.is_none() && engine.state.error.is_none());
        assert!(engine.audio_probe_backoff > AUDIO_PROBE_BACKOFF_MIN);
        engine.on_audio_signal(AudioSignal::OutputReady { revision: engine.audio_revision });
        assert_eq!(engine.audio_probe_backoff, AUDIO_PROBE_BACKOFF_MIN);
        assert!(engine.state.playing && !engine.current_needs_load && engine.state.position_ms == 42_000 && !session.is_invalid());
        receive_load(&mut player_receiver).await;

        // Logout clears audio_unavailable so device failure never stands in for a missing session.
        let absent = TestAudioDevice::absent();
        let (mut logged_out, _) = test_engine_with_audio(PathBuf::new(), absent.opener(), absent.presence());
        let session = engine_without_output_device(&mut logged_out, &absent).await;
        assert!(logged_out.audio_unavailable.is_some());
        assert!(logged_out.logout().unwrap());
        assert_eq!(logged_out.state.auth_state, AuthState::NeedsLogin);
        assert!(logged_out.audio_unavailable.is_none() && session.is_invalid());
        assert!(logged_out.process_command(Command::SetVolume { percent: 30 }, &auth_sender).await.is_err());
        assert_eq!(logged_out.state.volume, 50);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn default_output_switch_playing_paused_and_idle_lazy() {
        // Active switch tears down the old player, ignores an obsolete first open, and reloads on the new default without escalating backoff.
        let device = TestAudioDevice::present();
        let (mut engine, _) = test_engine_with_audio(PathBuf::new(), device.opener(), device.presence());
        let probe = SinkProbe::new();
        let (player, session) = probe_player(&probe);
        let old_player = Arc::downgrade(&player);
        engine.state = playback_state(240_000);
        engine.state.playing = true;
        engine.player = Some(player);
        engine.session = Some(session.clone());
        engine.play_request_id = Some(7);
        engine.update_position(42_000);
        note_audio(&mut engine);
        let old_gen = engine.generation;

        let (auth_sender, mut auth_receiver) = tokio::sync::mpsc::unbounded_channel();
        let (player_sender, mut player_receiver) = tokio::sync::mpsc::unbounded_channel();
        assert!(engine.on_default_output_changed());
        assert!(old_player.upgrade().is_none() && !probe.is_alive() && engine.state.playing && engine.state.position_ms >= 42_000);
        assert!(!session.is_invalid() && engine.generation != old_gen);
        assert_eq!(engine.audio_probe_backoff, AUDIO_PROBE_BACKOFF_MIN);
        assert!(!engine.tick_audio_device(&auth_sender));
        let old_answer = receive_auth_signal(&mut auth_receiver).await;

        assert!(engine.on_default_output_changed());
        assert_eq!(engine.audio_probe_backoff, AUDIO_PROBE_BACKOFF_MIN);
        assert!(!engine.tick_audio_device(&auth_sender));
        let new_answer = receive_auth_signal(&mut auth_receiver).await;
        assert!(!engine.on_auth_signal(old_answer, player_sender.clone()) && engine.player.is_none());
        assert!(engine.on_auth_signal(new_answer, player_sender));
        assert_eq!(device.opened(), 2);
        assert!(engine.player.is_some() && engine.audio_unavailable.is_none() && engine.state.error.is_none());
        assert!(engine.state.playing && engine.state.position_ms >= 42_000 && !engine.current_needs_load && !session.is_invalid());
        receive_load(&mut player_receiver).await;

        // Idle lazy sink (paused + unloaded) skips default-output switch teardown altogether.
        let (mut idle, _idle_probe, _events) = engine_with_player();
        idle.state = playback_state(240_000);
        idle.state.playing = false;
        idle.current_needs_load = true;
        assert!(!idle.on_default_output_changed());
        assert!(idle.player.is_some() && idle.state.error.is_none());

        // Loaded paused player keeps transport paused across switch, stays lazy, and handles OutputFailed cleanly.
        let paused_dev = TestAudioDevice::present();
        let (mut paused, _) = test_engine_with_audio(PathBuf::new(), paused_dev.opener(), paused_dev.presence());
        let p_probe = SinkProbe::new();
        let (p_player, p_session) = probe_player(&p_probe);
        paused.state = playback_state(240_000);
        paused.state.playing = false;
        paused.player = Some(p_player);
        paused.session = Some(p_session);
        paused.update_position(32_000);
        let (p_auth_tx, mut p_auth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (p_player_tx, _p_player_rx) = tokio::sync::mpsc::unbounded_channel();

        assert!(paused.on_default_output_changed());
        let backoff = paused.audio_probe_backoff;
        assert!(!paused.tick_audio_device(&p_auth_tx));
        let answer = receive_auth_signal(&mut p_auth_rx).await;
        assert!(paused.on_auth_signal(answer, p_player_tx));
        assert!(paused.player.is_some() && !paused.state.playing && paused.state.position_ms == 32_000 && paused.current_needs_load);
        assert!(paused.audio_unavailable.is_none() && paused.state.error.is_none());
        assert_eq!((paused.audio_probe_backoff, paused.next_work_deadline()), (backoff, None));
        let attempts = paused_dev.asked();
        assert!(!paused.tick_audio_device(&p_auth_tx) && paused_dev.asked() == attempts);
        paused.seek_transport(45_000).unwrap();
        assert_eq!(paused.state.position_ms, 45_000);
        paused.play().unwrap();
        paused.pause().unwrap();
        assert!(!paused.state.playing && paused.audio_probe_backoff == backoff);
        let rev = paused.audio_revision;
        assert!(paused.on_audio_signal(AudioSignal::OutputFailed { revision: rev, blocked: false }));
        assert!(!paused.state.playing && paused.player.is_none() && paused.state.error.is_some() && paused.audio_probe_backoff > backoff);
        assert!(!paused.on_audio_signal(AudioSignal::OutputFailed { revision: rev, blocked: false }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn device_lost_mid_playback_and_probe_backoff_ladders() {
        // Unplugging mid-playback drops the dead player, ignores its trailing events, skips probing while absent, and resumes when replugged.
        let device = TestAudioDevice::present();
        let (mut engine, _) = test_engine_with_audio(PathBuf::new(), device.opener(), device.presence());
        let probe = SinkProbe::new();
        let (player, session) = probe_player(&probe);
        let handle = Arc::downgrade(&player);
        engine.state = playback_state(240_000);
        engine.state.playing = true;
        engine.player = Some(player);
        engine.session = Some(session);
        engine.play_request_id = Some(7);
        engine.update_position(42_000);
        note_audio(&mut engine);
        let generation = engine.generation;

        assert!(engine.on_audio_signal(AudioSignal::OutputStalled { revision: engine.audio_revision }));
        assert!(engine.player.is_none() && handle.upgrade().is_none() && !probe.is_alive());
        assert!(engine.session.is_some() && engine.state.ready && engine.state.auth_state == AuthState::Ready);
        assert!(engine.state.playing && engine.state.error.is_some() && engine.audio_unavailable.is_some() && engine.current_needs_load);
        assert_eq!(engine.state.position_ms, 42_000);
        assert!(!engine.tick_position());
        assert!(!engine.on_player_signal(PlayerSignal::Event {
            generation,
            event: PlayerEvent::Paused { play_request_id: 7, track_id: track_uri(), position_ms: 42_000 },
        }));
        assert!(!engine.on_player_signal(PlayerSignal::Closed { generation }));
        assert!(engine.session.is_some() && engine.state.playing);

        device.unplug();
        let (auth_tx, mut auth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (player_tx, mut player_rx) = tokio::sync::mpsc::unbounded_channel();
        engine.audio_unavailable.as_mut().unwrap().retry_at = Some(Instant::now() - Duration::from_millis(1));
        let asked = device.asked();
        assert!(!engine.tick_audio_device(&auth_tx));
        assert_eq!((device.asked(), device.opened()), (asked, 0));
        assert!(auth_rx.try_recv().is_err() && engine.state.error.is_some());
        assert!(engine.audio_unavailable.as_ref().unwrap().retry_at.is_some_and(|d| d > Instant::now()));

        device.plug_in();
        engine.audio_unavailable.as_mut().unwrap().retry_at = Some(Instant::now() - Duration::from_millis(1));
        assert!(!engine.tick_audio_device(&auth_tx));
        let signal = receive_auth_signal(&mut auth_rx).await;
        assert!(engine.on_auth_signal(signal, player_tx));
        assert!(engine.player.is_some() && engine.audio_unavailable.is_none() && engine.state.error.is_none());
        assert!(engine.state.playing && engine.state.position_ms == 42_000);
        receive_load(&mut player_rx).await;

        // Missing-device probes climb monotonically to AUDIO_PROBE_BACKOFF_MAX without constructing players.
        let absent = TestAudioDevice::absent();
        let (mut missing, _) = test_engine_with_audio(PathBuf::new(), absent.opener(), absent.presence());
        engine_without_output_device(&mut missing, &absent).await;
        let (m_tx, mut m_rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(!missing.tick_audio_device(&m_tx) && m_rx.try_recv().is_err());
        let mut waits = Vec::new();
        for _ in 0..5 {
            waits.push(missing.audio_unavailable.as_ref().unwrap().retry_at.unwrap().saturating_duration_since(Instant::now()));
            missing.audio_unavailable.as_mut().unwrap().retry_at = Some(Instant::now() - Duration::from_millis(1));
            let asked = absent.asked();
            assert!(!missing.tick_audio_device(&m_tx));
            assert_eq!((absent.asked(), absent.opened()), (asked, 0));
            assert!(m_rx.try_recv().is_err());
            let held = missing.audio_unavailable.as_ref().unwrap().retry_at;
            assert!(held.unwrap() > Instant::now());
            assert!(!missing.tick_audio_device(&m_tx) && missing.audio_unavailable.as_ref().unwrap().retry_at == held);
        }
        assert!(waits.windows(2).all(|p| p[0] <= p[1] + Duration::from_millis(1)));
        assert!(waits.iter().all(|w| *w <= AUDIO_PROBE_BACKOFF_MAX));
        assert_eq!(missing.audio_probe_backoff, AUDIO_PROBE_BACKOFF_MAX);
        assert!(AUDIO_PROBE_BACKOFF_MIN >= Duration::from_secs(1) && AUDIO_PROBE_BACKOFF_MAX <= Duration::from_secs(30));

        // Blocked device open climbs to AUDIO_BLOCKED_PROBE_BACKOFF_MAX and resets to ordinary ceiling on NoOutputDevice.
        let (mut blocked, _) = test_engine();
        blocked.state.ready = true;
        let (p_tx, _p_rx) = tokio::sync::mpsc::unbounded_channel();
        let blocked_answer = |e: &Engine| AuthSignal::PlayerRebuilt {
            generation: e.generation,
            normalisation: e.normalisation.load(Ordering::Acquire),
            result: Err(PlaybackError::DeviceOpenBlocked("no audio output device: opening one did not finish within 10 s".to_owned())),
        };
        assert!(blocked.on_auth_signal(blocked_answer(&blocked), p_tx.clone()));
        assert!(blocked.audio_unavailable.is_some() && blocked.state.error.is_some());
        let mut blocked_waits = Vec::new();
        for _ in 0..8 {
            blocked_waits.push(blocked.audio_unavailable.as_ref().unwrap().retry_at.unwrap().saturating_duration_since(Instant::now()));
            assert!(blocked.on_auth_signal(blocked_answer(&blocked), p_tx.clone()));
        }
        assert!(blocked_waits.windows(2).all(|p| p[0] <= p[1] + Duration::from_millis(1)));
        assert_eq!(blocked.audio_probe_backoff, AUDIO_BLOCKED_PROBE_BACKOFF_MAX);
        assert!(AUDIO_BLOCKED_PROBE_BACKOFF_MAX >= AUDIO_PROBE_BACKOFF_MAX * 10);

        assert!(blocked.on_auth_signal(AuthSignal::PlayerRebuilt {
            generation: blocked.generation,
            normalisation: blocked.normalisation.load(Ordering::Acquire),
            result: Err(PlaybackError::NoOutputDevice("no audio output device".to_owned())),
        }, p_tx));
        assert_eq!(blocked.audio_probe_backoff, AUDIO_PROBE_BACKOFF_MAX);
        let wait = blocked.audio_unavailable.as_ref().unwrap().retry_at.unwrap().saturating_duration_since(Instant::now());
        assert!(wait <= AUDIO_PROBE_BACKOFF_MAX);
    }

    fn artist_track(id: &str, artist_id: &str) -> TrackRef {
        TrackRef {
            id: id.to_owned(),
            uri: format!("spotify:track:{id}"),
            name: id.to_owned(),
            artist_names: vec![format!("Artist {artist_id}")],
            artist_ids: vec![artist_id.to_owned()],
            artist_id: artist_id.to_owned(),
            duration_ms: 180_000,
            ..TrackRef::default()
        }
    }

    #[test]
    fn freshness_shuffle_pushes_recent_tracks_back_while_remaining_random() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-freshness-test-{}-{}",
            std::process::id(),
            crate::history::now_millis()
        ));
        let (mut engine, _) = test_engine_in(dir.clone());
        engine.state.shuffle = true;
        engine.state.current_index = Some(0);
        // 1 current + 60 pool tracks (> FRESHNESS_PREFIX_MAX = 48):
        // indices 1..=15 played 1 hour ago, indices 16..=60 never played.
        let mut queue = vec![artist_track("cur", "a-cur")];
        for i in 1..=60 {
            queue.push(artist_track(&format!("t{i}"), &format!("a{i}")));
        }
        let now_ms = crate::history::now_millis();
        for track in &queue[1..=15] {
            engine.listening_history.insert_played_at(track, now_ms - 3_600_000);
        }
        engine.state.queue = queue;

        let trials = 60;
        let top_k = 10;
        let mut fresh_recent_hits = 0usize;
        let mut fresh_orders: std::collections::HashSet<Vec<usize>> = std::collections::HashSet::new();
        engine.freshness_shuffle = true;
        for seed in 1..=trials {
            engine.random_state = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xdead_beef;
            engine.rebuild_shuffle_pool();
            assert_eq!(engine.shuffle_pool.len(), 60);
            let mut sorted = engine.shuffle_pool.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (1..=60).collect::<Vec<_>>(), "exact permutation excluding current");
            let upcoming = engine.upcoming_indices();
            assert_eq!(upcoming.len(), 60);
            fresh_recent_hits += upcoming[..top_k].iter().filter(|&&idx| idx <= 15).count();
            fresh_orders.insert(upcoming[..top_k].to_vec());
        }

        let mut pure_recent_hits = 0usize;
        engine.freshness_shuffle = false;
        for seed in 1..=trials {
            engine.random_state = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xdead_beef;
            engine.rebuild_shuffle_pool();
            let upcoming = engine.upcoming_indices();
            pure_recent_hits += upcoming[..top_k].iter().filter(|&&idx| idx <= 15).count();
        }

        assert!(
            fresh_recent_hits * 2 < pure_recent_hits,
            "freshness shuffle should significantly reduce recent tracks in top {top_k} (fresh={fresh_recent_hits}, pure={pure_recent_hits})"
        );
        assert!(
            fresh_orders.len() > trials / 2,
            "freshness shuffle must stay randomized across runs (unique prefixes: {})",
            fresh_orders.len()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn freshness_shuffle_handles_empty_history_small_and_single_artist_queues() {
        let (mut engine, _) = test_engine();
        engine.state.shuffle = true;
        engine.freshness_shuffle = true;

        // Empty and single-item queues
        engine.state.queue.clear();
        engine.state.current_index = None;
        engine.rebuild_shuffle_pool();
        assert!(engine.shuffle_pool.is_empty());

        engine.state.queue = vec![artist_track("only", "a1")];
        engine.state.current_index = Some(0);
        engine.rebuild_shuffle_pool();
        assert!(engine.shuffle_pool.is_empty());

        // Small 2-item queue (1 in pool)
        engine.state.queue = vec![artist_track("t0", "a1"), artist_track("t1", "a2")];
        engine.rebuild_shuffle_pool();
        assert_eq!(engine.shuffle_pool, vec![1]);

        // Single-artist album: all candidates tie and must still produce varied orders
        engine.state.queue = (0..12).map(|i| artist_track(&format!("s{i}"), "same-artist")).collect();
        engine.state.current_index = Some(0);
        let mut distinct = std::collections::HashSet::new();
        for seed in 1..=20 {
            engine.random_state = (seed as u64).wrapping_mul(0x517c_c1b7_2722_0a95) ^ 0x1234;
            engine.rebuild_shuffle_pool();
            let upcoming = engine.upcoming_indices();
            let mut sorted = upcoming.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (1..12).collect::<Vec<_>>());
            distinct.insert(upcoming);
        }
        assert!(distinct.len() > 10, "single-artist tie-breaking must stay randomized");

        // Adjacent-artist spread with empty history: 2 artists x 6 tracks each
        engine.state.queue = std::iter::once(artist_track("cur", "other"))
            .chain((0..6).map(|i| artist_track(&format!("x{i}"), "artist-x")))
            .chain((0..6).map(|i| artist_track(&format!("y{i}"), "artist-y")))
            .collect();
        engine.state.current_index = Some(0);
        let mut fresh_clumps = 0usize;
        let mut pure_clumps = 0usize;
        for seed in 1..=40 {
            engine.random_state = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xbeef;
            engine.freshness_shuffle = true;
            engine.rebuild_shuffle_pool();
            let up = engine.upcoming_indices();
            fresh_clumps += up.windows(2).filter(|w| engine.state.queue[w[0]].artist_id == engine.state.queue[w[1]].artist_id).count();

            engine.random_state = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xbeef;
            engine.freshness_shuffle = false;
            engine.rebuild_shuffle_pool();
            let up = engine.upcoming_indices();
            pure_clumps += up.windows(2).filter(|w| engine.state.queue[w[0]].artist_id == engine.state.queue[w[1]].artist_id).count();
        }
        assert!(
            fresh_clumps < pure_clumps,
            "adjacent-artist penalty should reduce same-artist clumps (fresh={fresh_clumps}, pure={pure_clumps})"
        );
    }

    #[test]
    fn external_history_records_lifecycle_and_isolates_paused_cursor_syncs() {
        use super::ExternalHistoryEvent;

        let dir = std::env::temp_dir().join(format!(
            "renderer-ext-history-test-{}-{}",
            std::process::id(),
            crate::history::now_millis()
        ));
        let (mut engine, _) = test_engine_in(dir.clone());
        let t1 = artist_track("4uLU6hMCjMI75M1A2tKUQC", "a1");
        let t2 = artist_track("6rqhFgbbKwnb9MLmUQDhG6", "a2");
        let short = TrackRef { duration_ms: 100, ..artist_track("0VjIjW4GlUZAMYd2vXMi3b", "a3") };
        engine.state.queue = vec![t1.clone(), t2.clone(), short.clone()];
        engine.state.current_index = Some(0);

        // Start, pause, resume, then simulate a Soloist cursor sync (seek/pause) — must NOT drop/finalize active play!
        engine.record_external_history(ExternalHistoryEvent::StartOrResume(t1.clone()));
        engine.listening_history.pretend_listened();
        engine.record_external_history(ExternalHistoryEvent::Pause);
        engine.set_queue_cursor_mode(0, 12_000, true).unwrap();
        engine.record_external_history(ExternalHistoryEvent::StartOrResume(t1.clone()));
        engine.record_external_history(ExternalHistoryEvent::Finalize { completed: true });

        // Short play below qualifying threshold (non-completed) is discarded.
        engine.record_external_history(ExternalHistoryEvent::StartOrResume(t2.clone()));
        engine.record_external_history(ExternalHistoryEvent::Finalize { completed: false });

        // Active external play is flushed on clean engine shutdown.
        engine.record_external_history(ExternalHistoryEvent::StartOrResume(short.clone()));
        std::thread::sleep(Duration::from_millis(60));
        engine.shutdown();

        let page = engine.history_reader().page(&crate::types::HistoryQuery {
            offset: 0,
            limit: 10,
            query: String::new(),
            sort: crate::types::HistorySort::Recent,
        }).unwrap();
        assert_eq!(page.recorded, 2, "t1 (completed) and short (qualified >= half-track) recorded; t2 discarded");
        assert_eq!(page.entries[0].row.track_id, short.id);
        assert!(!page.entries[0].row.completed);
        assert_eq!(page.entries[1].row.track_id, t1.id);
        assert!(page.entries[1].row.completed);
        assert_eq!(page.entries[1].row.ms_played, u64::from(t1.duration_ms));

        // Presentation mode refuses all external history recording.
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut pres = Engine::new(
            tx,
            no_path_cache(),
            PathBuf::new(),
            PathBuf::new(),
            dir.join("pres"),
            false,
            device_present(),
            device_always_present(),
            true,
        );
        pres.record_external_history(ExternalHistoryEvent::StartOrResume(t1.clone()));
        pres.record_external_history(ExternalHistoryEvent::Finalize { completed: true });
        let pres_page = pres.history_reader().page(&crate::types::HistoryQuery {
            offset: 0,
            limit: 10,
            query: String::new(),
            sort: crate::types::HistorySort::Recent,
        }).unwrap();
        assert_eq!(pres_page.recorded, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn valid_track(tag: &str) -> TrackRef {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in tag.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let id = format!("0{:016x}abcde", h);
        TrackRef {
            id: id.clone(),
            uri: format!("spotify:track:{id}"),
            name: tag.to_owned(),
            duration_ms: 180_000,
            context: "playlist:mix".to_owned(),
            ..TrackRef::default()
        }
    }

    fn queue_names<'a>(e: &'a Engine, indices: &[usize]) -> Vec<&'a str> {
        indices.iter().map(|&i| e.state.queue[i].name.as_str()).collect()
    }

    #[test]
    fn two_tier_queue_play_next_add_queue_ordering_resumption_and_previous() {
        let (mut engine, _) = test_engine();
        engine.state.queue = vec![
            valid_track("bg0"),
            valid_track("bg1"),
            valid_track("bg2"),
            valid_track("bg3"),
        ];
        engine.state.current_index = Some(0);
        engine.queue_kind = QueueKind::Playlist(Arc::new(PlaylistOrigins {
            id: "mix".to_owned(),
            ranks: vec![Some(0), Some(1), Some(2), Some(3)],
        }));

        // add_queue pushes to back of priority tier (ahead of bg1..bg3).
        assert_eq!(engine.add_queue(valid_track("q0"), "search".into()), Ok(true));
        assert_eq!(
            engine.add_queue_batch(vec![valid_track("q1"), valid_track("q2")], "search".into(), false),
            Ok(true)
        );
        // play_next pushes to front (LIFO); play_next_batch preserves batch order at front.
        assert_eq!(engine.play_next(valid_track("pn0"), "album:a".into()), Ok(true));
        assert_eq!(
            engine.play_next_batch(vec![valid_track("pb0"), valid_track("pb1")], "album:b".into()),
            Ok(true)
        );

        let (up, p_count) = engine.upcoming_indices_with_priority();
        assert_eq!(p_count, 6);
        assert_eq!(
            queue_names(&engine, &up),
            vec!["pb0", "pb1", "pn0", "q0", "q1", "q2", "bg1", "bg2", "bg3"]
        );
        // PlaylistOrigins extended with None for ad-hoc priority rows.
        if let QueueKind::Playlist(origins) = &engine.queue_kind {
            assert_eq!(origins.ranks.len(), 10);
            assert_eq!(origins.ranks[..4], [Some(0), Some(1), Some(2), Some(3)]);
            assert!(origins.ranks[4..].iter().all(Option::is_none));
        } else {
            panic!("expected playlist origins");
        }

        // Advance into first priority track: context_anchor remembers bg1 (index 1).
        let first_p = engine.take_next_index_with_skip(true, false).unwrap();
        assert_eq!(engine.state.queue[first_p].name, "pb0");
        assert_eq!(engine.context_anchor, Some(1));
        engine.history.push_back(0);
        engine.state.current_index = Some(first_p);

        // Repeat::Track repeats current priority track on natural end, but manual skip takes pb1.
        engine.state.repeat = RepeatMode::Track;
        assert_eq!(engine.take_next_index_with_skip(true, false), Some(first_p));
        let second_p = engine.take_next_index_with_skip(false, false).unwrap();
        assert_eq!(engine.state.queue[second_p].name, "pb1");
        engine.history.push_back(first_p);
        engine.state.current_index = Some(second_p);

        // Previous returns departed priority track (pb1) to front of priority_queue.
        engine.state.position_ms = 0;
        assert!(engine.previous().is_err()); // no live player in unit test, state still updates
        assert_eq!(engine.state.current_index, Some(first_p));
        let (up_after_prev, p_after_prev) = engine.upcoming_indices_with_priority();
        assert_eq!(p_after_prev, 5);
        assert_eq!(queue_names(&engine, &up_after_prev)[0], "pb1");

        // Drain all remaining priority tracks, then verify sequential context resumes at bg1..bg3
        // and never replays priority rows at the tail of state.queue.
        engine.state.repeat = RepeatMode::Off;
        let mut played = Vec::new();
        while let Some(next) = engine.take_next_index_with_skip(true, false) {
            engine.state.current_index = Some(next);
            played.push(engine.state.queue[next].name.clone());
        }
        assert_eq!(played, vec!["pb1", "pn0", "q0", "q1", "q2", "bg1", "bg2", "bg3"]);
        assert_eq!(engine.context_anchor, None);

        // Repeat::Context wraps only background rows (bg0..bg3), skipping priority_rows.
        engine.state.repeat = RepeatMode::Context;
        let wrap = engine.take_next_index_with_skip(true, false).unwrap();
        assert_eq!(engine.state.queue[wrap].name, "bg0");

        // OnlyTrack transitions to Generic on play_next; empty queue appends cleanly.
        let (mut only, _) = test_engine();
        only.state.queue = vec![valid_track("solo")];
        only.state.current_index = Some(0);
        only.queue_kind = QueueKind::OnlyTrack;
        assert_eq!(only.play_next(valid_track("after"), "search".into()), Ok(true));
        assert!(matches!(only.queue_kind, QueueKind::Generic));
        assert_eq!(only.upcoming_indices_with_priority(), (vec![1], 1));

        let (mut empty, _) = test_engine();
        assert_eq!(empty.play_next(valid_track("e0"), "search".into()), Ok(true));
        assert_eq!(empty.add_queue(valid_track("e1"), "search".into()), Ok(true));
        assert_eq!(empty.state.current_index, None);
        assert_eq!(empty.upcoming_indices_with_priority(), (vec![0, 1], 2));
    }

    #[test]
    fn two_tier_queue_move_upcoming_sequential_shuffled_and_cross_boundary() {
        // 1. Sequential mode: within priority, within background, and across boundary both ways.
        let (mut seq, _) = test_engine();
        seq.state.queue = vec![
            valid_track("bg0"),
            valid_track("bg1"),
            valid_track("bg2"),
            valid_track("bg3"),
        ];
        seq.state.current_index = Some(0);
        seq.play_next_batch(vec![valid_track("p0"), valid_track("p1")], "s".into()).unwrap();
        // Initial upcoming: [p0, p1 | bg1, bg2, bg3], p_count = 2.
        assert_eq!(seq.move_upcoming(1, 0, Some(true)), Ok(true));
        let (up, pc) = seq.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&seq, &up)), (2, vec!["p1", "p0", "bg1", "bg2", "bg3"]));

        // Move within background: bg3 (pos 4) -> before bg1 (pos 2).
        assert_eq!(seq.move_upcoming(4, 2, Some(false)), Ok(true));
        let (up, pc) = seq.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&seq, &up)), (2, vec!["p1", "p0", "bg3", "bg1", "bg2"]));

        // Move background -> priority (bg2 at pos 4 -> pos 1 in priority).
        assert_eq!(seq.move_upcoming(4, 1, Some(true)), Ok(true));
        let (up, pc) = seq.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&seq, &up)), (3, vec!["p1", "bg2", "p0", "bg3", "bg1"]));

        // Move priority -> background (p1 at pos 0 -> after bg3, i.e. bg_slot 1 => to = (3-1)+1 = 3).
        assert_eq!(seq.move_upcoming(0, 3, Some(false)), Ok(true));
        let (up, pc) = seq.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&seq, &up)), (2, vec!["bg2", "p0", "bg3", "p1", "bg1"]));

        // Priority -> top of background while context_anchor is active and moved_row < anchor.
        let (mut anchored, _) = test_engine();
        anchored.state.queue = vec![
            valid_track("p_early"),
            valid_track("bg0"),
            valid_track("bg1"),
            valid_track("bg2"),
            valid_track("p_now"),
        ];
        anchored.state.current_index = Some(4);
        anchored.context_anchor = Some(2); // bg1, bg2
        anchored.priority_queue = VecDeque::from([0]);
        anchored.priority_rows = HashSet::from([0, 4]);
        // Upcoming: [p_early | bg1, bg2], p_count = 1. Drop p_early at top of bg (to=0, target_priority=false).
        assert_eq!(anchored.move_upcoming(0, 0, Some(false)), Ok(true));
        let (up, pc) = anchored.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&anchored, &up)), (0, vec!["p_early", "bg1", "bg2"]));

        // 2. Shuffled mode: reorder shuffle_pool + cross priority boundary both ways.
        let (mut shuf, _) = test_engine();
        shuf.state.queue = vec![
            valid_track("s0"),
            valid_track("s1"),
            valid_track("s2"),
            valid_track("s3"),
        ];
        shuf.state.current_index = Some(0);
        shuf.state.shuffle = true;
        // shuffle_pool pops from back, so upcoming bg is [s3, s1, s2].
        shuf.shuffle_pool = vec![2, 1, 3];
        shuf.play_next_batch(vec![valid_track("p0"), valid_track("p1")], "s".into()).unwrap();
        let (up, pc) = shuf.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&shuf, &up)), (2, vec!["p0", "p1", "s3", "s1", "s2"]));

        // Reorder within shuffled background: move s2 (pos 4) to front of background (pos 2).
        assert_eq!(shuf.move_upcoming(4, 2, Some(false)), Ok(true));
        let (up, pc) = shuf.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&shuf, &up)), (2, vec!["p0", "p1", "s2", "s3", "s1"]));
        assert_shuffle_pool_invariants(&shuf);

        // Drag shuffled track s1 (pos 4) into priority at pos 1.
        assert_eq!(shuf.move_upcoming(4, 1, Some(true)), Ok(true));
        let (up, pc) = shuf.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&shuf, &up)), (3, vec!["p0", "s1", "p1", "s2", "s3"]));
        assert_shuffle_pool_invariants(&shuf);

        // Drag priority track p0 (pos 0) to middle of shuffled bg (between s2 and s3 => bg_slot 1 => to = 2+1 = 3).
        assert_eq!(shuf.move_upcoming(0, 3, Some(false)), Ok(true));
        let (up, pc) = shuf.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&shuf, &up)), (2, vec!["s1", "p1", "s2", "p0", "s3"]));
        assert_shuffle_pool_invariants(&shuf);
    }

    #[test]
    fn two_tier_queue_remove_batch_and_clear_upcoming_preserve_invariants() {
        // Atomic remove_queue_batch remaps current, priority_queue, priority_rows, context_anchor, and PlaylistOrigins.
        let (mut engine, _) = test_engine();
        engine.state.queue = vec![
            valid_track("bg0"),
            valid_track("bg1"),
            valid_track("bg2"),
            valid_track("bg3"),
        ];
        engine.state.current_index = Some(0);
        engine.queue_kind = QueueKind::Playlist(Arc::new(PlaylistOrigins {
            id: "mix".to_owned(),
            ranks: vec![Some(0), Some(1), Some(2), Some(3)],
        }));
        engine.play_next_batch(vec![valid_track("p0"), valid_track("p1"), valid_track("p2")], "s".into()).unwrap();
        // Enter p0 (index 4); anchor = Some(1).
        let p0 = engine.take_next_index_with_skip(true, false).unwrap();
        engine.state.current_index = Some(p0);
        assert_eq!(engine.context_anchor, Some(1));

        // Remove bg0 (0, before anchor), bg2 (2, after anchor), and p1 (5, in priority_queue).
        assert_eq!(engine.remove_queue_batch(vec![5, 0, 2, 0]), Ok(true));
        assert_eq!(engine.state.current_index, Some(2)); // p0 shifted from 4 -> 2
        assert_eq!(engine.context_anchor, Some(0)); // anchor 1 - 1 removed before it = 0
        let (up, pc) = engine.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&engine, &up)), (1, vec!["p2", "bg1", "bg3"]));
        if let QueueKind::Playlist(origins) = &engine.queue_kind {
            assert_eq!(origins.ranks, vec![Some(1), Some(3), None, None]);
        } else {
            panic!("expected playlist origins");
        }

        // clear_upcoming(priority_only = true) drops only priority_queue items.
        assert_eq!(engine.clear_upcoming(true), Ok(true));
        let (up, pc) = engine.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&engine, &up)), (0, vec!["bg1", "bg3"]));
        assert_eq!(engine.clear_upcoming(true), Ok(false));

        // clear_upcoming(priority_only = false) clears remaining upcoming while keeping current playing.
        assert_eq!(engine.clear_upcoming(false), Ok(true));
        assert_eq!(engine.state.queue.len(), 1);
        assert_eq!(engine.state.current_index, Some(0));
        assert_eq!(engine.state.queue[0].name, "p0");
        assert!(engine.upcoming_indices().is_empty());

        // Shuffled clear_upcoming(true) vs (false).
        let (mut shuf, _) = test_engine();
        shuf.state.queue = vec![valid_track("a"), valid_track("b"), valid_track("c")];
        shuf.state.current_index = Some(0);
        shuf.state.shuffle = true;
        shuf.shuffle_pool = vec![2, 1];
        shuf.play_next(valid_track("p0"), "s".into()).unwrap();
        assert_eq!(shuf.clear_upcoming(true), Ok(true));
        assert_eq!(shuf.upcoming_indices_with_priority(), (vec![1, 2], 0));
        assert_shuffle_pool_invariants(&shuf);

        assert_eq!(shuf.clear_upcoming(false), Ok(true));
        assert_eq!(shuf.state.queue.len(), 1);
        assert_eq!(shuf.state.current_index, Some(0));
        assert!(shuf.shuffle_pool.is_empty());
        assert!(shuf.upcoming_indices().is_empty());
    }

    #[test]
    fn two_tier_queue_navigation_persistence_round_trip() {
        let (mut engine, _) = test_engine();
        engine.state.queue = vec![
            valid_track("bg0"),
            valid_track("bg1"),
            valid_track("bg2"),
        ];
        engine.state.current_index = Some(0);
        engine.play_next_batch(vec![valid_track("p0"), valid_track("p1")], "s".into()).unwrap();
        let p0 = engine.take_next_index_with_skip(true, false).unwrap();
        engine.history.push_back(0);
        engine.state.current_index = Some(p0);

        let nav = engine.shared_queue_navigation().expect("non-empty navigation");
        let json = serde_json::to_string(&*nav).unwrap();
        let restored_nav: QueueNavigation = serde_json::from_str(&json).unwrap();
        assert_eq!(restored_nav.priority_queue, vec![4]);
        assert_eq!(restored_nav.priority_rows, vec![3, 4]);
        assert_eq!(restored_nav.context_anchor, Some(1));

        let (mut restored, _) = test_engine();
        let saved_queue = engine.state.queue.clone();
        restored
            .restore_resolved_queue(Some(saved_queue), p0, 12_000, false, false, false, Some(Arc::new(restored_nav)))
            .unwrap();
        assert_eq!(restored.state.current_index, Some(p0));
        assert_eq!(restored.context_anchor, Some(1));
        assert_eq!(restored.priority_queue, VecDeque::from([4]));
        assert_eq!(restored.priority_rows, HashSet::from([3, 4]));
        assert_eq!(restored.upcoming_indices_with_priority(), (vec![4, 1, 2], 1));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn set_output_device_preserves_play_pause_intent_and_skips_idle_rebuild() {
        crate::audio::set_selected_output_device(None);

        // 1. Playing engine switches output -> rebuilds and stays playing (never auto-pauses).
        let device = TestAudioDevice::present();
        let (mut playing, _) = test_engine_with_audio(PathBuf::new(), device.opener(), device.presence());
        let probe = SinkProbe::new();
        let (player, session) = probe_player(&probe);
        playing.state = playback_state(240_000);
        playing.state.playing = true;
        playing.player = Some(player);
        playing.session = Some(session);
        playing.update_position(25_000);
        note_audio(&mut playing);
        let (auth_tx, mut auth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (player_tx, mut player_rx) = tokio::sync::mpsc::unbounded_channel();

        playing
            .process_command(Command::SetOutputDevice { device: Some("Headphones".into()) }, &auth_tx)
            .await
            .unwrap();
        assert!(playing.state.playing, "switching output must never auto-pause");
        assert_eq!(crate::audio::selected_output_device().as_deref(), Some("Headphones"));
        let rebuilt = receive_auth_signal(&mut auth_rx).await;
        assert!(playing.on_auth_signal(rebuilt, player_tx));
        assert!(playing.state.playing && playing.state.position_ms >= 25_000);
        assert!(playing.state.error.is_none());
        receive_load(&mut player_rx).await;

        // 2. Loaded paused engine switches output -> rebuilds lazily and stays paused (never auto-plays).
        let paused_dev = TestAudioDevice::present();
        let (mut paused, _) = test_engine_with_audio(PathBuf::new(), paused_dev.opener(), paused_dev.presence());
        let p_probe = SinkProbe::new();
        let (p_player, p_session) = probe_player(&p_probe);
        paused.state = playback_state(240_000);
        paused.state.playing = false;
        paused.player = Some(p_player);
        paused.session = Some(p_session);
        paused.update_position(18_000);
        let (p_auth_tx, mut p_auth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (p_player_tx, _p_player_rx) = tokio::sync::mpsc::unbounded_channel();

        paused
            .process_command(Command::SetOutputDevice { device: Some("Speakers".into()) }, &p_auth_tx)
            .await
            .unwrap();
        assert!(!paused.state.playing, "switching output while paused must never auto-play");
        let p_rebuilt = receive_auth_signal(&mut p_auth_rx).await;
        assert!(paused.on_auth_signal(p_rebuilt, p_player_tx));
        assert!(!paused.state.playing && paused.state.position_ms == 18_000 && paused.current_needs_load);

        // 3. Idle lazy engine (paused + unloaded) skips rebuild altogether.
        let (mut idle, _idle_probe, _events) = engine_with_player();
        idle.state = playback_state(240_000);
        idle.state.playing = false;
        idle.current_needs_load = true;
        let (i_auth_tx, mut i_auth_rx) = tokio::sync::mpsc::unbounded_channel();
        idle.process_command(Command::SetOutputDevice { device: None }, &i_auth_tx)
            .await
            .unwrap();
        assert!(i_auth_rx.try_recv().is_err(), "idle paused engine must not trigger a rebuild");
        assert!(!idle.state.playing);
        assert_eq!(crate::audio::selected_output_device(), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn two_tier_queue_audit_regressions_play_previous_remove_and_anchored_moves() {
        // 1. play() on an idle queue populated via add_queue/play_next promotes from priority_queue.
        let (mut idle_q, _probe, _events) = engine_with_player();
        idle_q.state.queue.clear();
        idle_q.state.current_index = None;
        idle_q.add_queue(valid_track("p0"), "search".into()).unwrap();
        idle_q.add_queue(valid_track("p1"), "search".into()).unwrap();
        assert_eq!(idle_q.state.current_index, None);
        assert_eq!(idle_q.play(), Ok(true));
        assert_eq!(idle_q.state.current_index, Some(0));
        assert_eq!(idle_q.state.queue[0].name, "p0");
        assert_eq!(idle_q.upcoming_indices_with_priority(), (vec![1], 1));

        // 2. Stepping Previous from a background track back to a priority track saves context_anchor.
        let (mut prev_eng, _) = test_engine();
        prev_eng.state.queue = vec![valid_track("bg0"), valid_track("bg1"), valid_track("bg2")];
        prev_eng.state.current_index = Some(0);
        prev_eng.play_next(valid_track("p0"), "s".into()).unwrap(); // row 3
        let p0 = prev_eng.take_next_index_with_skip(true, false).unwrap();
        prev_eng.history.push_back(0);
        prev_eng.state.current_index = Some(p0);
        let bg1 = prev_eng.take_next_index_with_skip(true, false).unwrap();
        assert_eq!(bg1, 1);
        prev_eng.history.push_back(p0);
        prev_eng.state.current_index = Some(bg1);
        assert_eq!(prev_eng.context_anchor, None);

        // Return from bg1 (1) back to p0 (3): anchor must become Some(1) so next resumes at bg1.
        prev_eng.return_departed_on_previous(bg1, p0);
        prev_eng.state.current_index = Some(p0);
        assert_eq!(prev_eng.context_anchor, Some(1));
        assert_eq!(prev_eng.upcoming_indices_with_priority(), (vec![1, 2], 0));

        // 3. Removing current context track while priority_queue is non-empty promotes priority AND anchors context.
        let (mut rem, _probe, _events) = engine_with_player();
        rem.state.queue = vec![valid_track("bg0"), valid_track("bg1"), valid_track("bg2")];
        rem.state.current_index = Some(0);
        rem.play_next(valid_track("p0"), "s".into()).unwrap(); // row 3
        assert_eq!(rem.remove_queue_batch(vec![0]), Ok(true));
        assert_eq!(rem.state.current_index.map(|i| rem.state.queue[i].name.as_str()), Some("p0"));
        assert_eq!(rem.context_anchor, Some(0));
        let (up, pc) = rem.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&rem, &up)), (0, vec!["bg1", "bg2"]));

        // 4. Shuffled Repeat::Context never repeats a priority row as the background context.
        let (mut shuf_rep, _) = test_engine();
        shuf_rep.state.queue = vec![valid_track("p0")];
        shuf_rep.state.current_index = Some(0);
        shuf_rep.priority_rows.insert(0);
        shuf_rep.state.shuffle = true;
        shuf_rep.state.repeat = RepeatMode::Context;
        assert_eq!(shuf_rep.shuffled_context_repeat_current(), None);

        // 5. Anchored sequential move_upcoming with Repeat::Context handles wrapped top/bottom moves
        //    and priority demotions where moved_row == dest.
        let (mut mov, _) = test_engine();
        mov.state.queue = vec![
            valid_track("A"),
            valid_track("B"),
            valid_track("C"),
            valid_track("D"),
            valid_track("P"),
        ];
        mov.state.current_index = Some(4);
        mov.priority_rows.insert(4);
        mov.context_anchor = Some(3);
        mov.state.repeat = RepeatMode::Context;
        let (up, pc) = mov.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&mov, &up)), (0, vec!["D", "A", "B", "C"]));

        // Move wrapped A (pos 1, row 0) to slot 0 (before D, row 3): moved_row != dest, anchor must track dest.
        assert_eq!(mov.move_upcoming(1, 0, Some(false)), Ok(true));
        let (up, pc) = mov.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&mov, &up)), (0, vec!["A", "D", "B", "C"]));

        // Move C (pos 3, wrapped right before A) to slot 0 (moved_row == dest case).
        assert_eq!(mov.move_upcoming(3, 0, Some(false)), Ok(true));
        let (up, pc) = mov.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&mov, &up)), (0, vec!["C", "A", "D", "B"]));

        // Move anchor row C (pos 0) to end (pos 3, after B): cyclic moved_row == dest case.
        assert_eq!(mov.move_upcoming(0, 3, Some(false)), Ok(true));
        let (up, pc) = mov.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&mov, &up)), (0, vec!["A", "D", "B", "C"]));

        // Demote a priority track right before context_anchor (moved_row == dest) to background slot 0.
        let (mut dem, _) = test_engine();
        dem.state.queue = vec![
            valid_track("Pcur"),
            valid_track("Pnext"),
            valid_track("B0"),
            valid_track("B1"),
        ];
        dem.state.current_index = Some(0);
        dem.priority_rows = HashSet::from([0, 1]);
        dem.priority_queue = VecDeque::from([1]);
        dem.context_anchor = Some(2);
        let (up, pc) = dem.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&dem, &up)), (1, vec!["Pnext", "B0", "B1"]));
        assert_eq!(dem.move_upcoming(0, 0, Some(false)), Ok(true));
        let (up, pc) = dem.upcoming_indices_with_priority();
        assert_eq!((pc, queue_names(&dem, &up)), (0, vec!["Pnext", "B0", "B1"]));
        assert_eq!(dem.context_anchor, Some(1));
    }
}
