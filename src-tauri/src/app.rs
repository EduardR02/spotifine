//! Application state and on-disk caches.
//!
//! Playlist and cache files live under the platform's app-owned data directory.
//! Covers are raw image bytes keyed by `sha1(url)`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::soloist_quality::SoloistQuality;
use crate::types::{
    align_artist_ids, cover_urls_from_tracks, sanitize_playlist_description, CacheStats, CacheUsage,
    LibraryNodeDetail, PlaybackState, Playlist, PlaylistDetail, Track,
};

/// Page size for the engine's complete, revision-consistent rootlist walk.
pub const LIBRARY_PAGE_SIZE: usize = 1000;

/// Most-recent-first cap for the playlist tracks cache.
const TRACKS_CACHE_MAX: usize = 25;

/// Default audio cache cap. Kept in MB because that is the user-facing unit
/// and the engine command line accepts the same value without rounding.
pub const DEFAULT_AUDIO_CACHE_LIMIT_MB: u64 = 1024;

/// Maximum number of per-device remembered Spotifine volume entries kept in settings.
pub const MAX_DEVICE_VOLUMES: usize = 64;

/// Persistent preferences that affect process startup rather than live
/// playback state. Zero means an unlimited audio cache.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct AppSettings {
    pub audio_cache_limit_mb: u64,
    pub launch_at_login: bool,
    pub start_minimized: bool,
    pub minimize_to_tray: bool,
    pub animated_canvas: bool,
    /// Volume normalisation, on both playback engines. Also handed to the live
    /// engine over the protocol on change, so only the *initial* value comes
    /// from here; Soloist's is stored with Spotify for its device.
    pub normalisation: bool,
    /// Spotify listening-history and personalization reports. Local history is
    /// independent; disabling this does not make Spotify requests anonymous.
    pub spotify_listening_enabled: bool,
    /// User-owned Spotify developer app ID, never an app secret.
    pub personal_client_id: String,
    /// Spotify Connect devices from the player bar. Off is local only: the
    /// grant is kept, so on again needs no new authorisation; while off no
    /// device work runs at all.
    pub devices_enabled: bool,
    /// Local playback backend: `"builtin"` (in-process librespot) or `"soloist"`
    /// (official Spotify Soloist daemon with lossless playback).
    pub playback_backend: String,
    /// Streaming quality for Soloist, stored with Spotify for its device.
    pub soloist_quality: SoloistQuality,
    /// Prefer songs not played recently near the front of a shuffled queue.
    pub freshness_shuffle: bool,
    /// Optional pinned local OS audio output device name (`None` = System default).
    pub audio_output_device: Option<String>,
    /// Opt-in: keep a separate Spotifine app volume per local audio output device.
    pub remember_device_volume: bool,
    /// Remembered Spotifine app volume (0..=100) per local audio output device key.
    pub device_volumes: BTreeMap<String, u8>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            audio_cache_limit_mb: DEFAULT_AUDIO_CACHE_LIMIT_MB,
            launch_at_login: false,
            start_minimized: false,
            minimize_to_tray: false,
            animated_canvas: true,
            normalisation: false,
            spotify_listening_enabled: true,
            personal_client_id: String::new(),
            devices_enabled: true,
            playback_backend: "builtin".to_owned(),
            soloist_quality: SoloistQuality::Auto,
            freshness_shuffle: false,
            audio_output_device: None,
            remember_device_volume: false,
            device_volumes: BTreeMap::new(),
        }
    }
}

pub fn normalize_output_device(device: Option<String>) -> Option<String> {
    device.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn bound_device_volumes(volumes: &mut BTreeMap<String, u8>, preserve: &[&str]) {
    while volumes.len() > MAX_DEVICE_VOLUMES {
        let victim = volumes
            .keys()
            .find(|key| !preserve.iter().any(|keep| keep == &key.as_str()))
            .cloned()
            .or_else(|| volumes.keys().next().cloned());
        let Some(victim) = victim else { break; };
        volumes.remove(&victim);
    }
}

fn sanitize_device_volumes(volumes: &mut BTreeMap<String, u8>) {
    let mut cleaned = BTreeMap::new();
    for (key, value) in std::mem::take(volumes) {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            cleaned.insert(trimmed.to_owned(), value.min(100));
        }
    }
    bound_device_volumes(&mut cleaned, &[]);
    *volumes = cleaned;
}

/// Records `percent` for `endpoint` when `remember` is enabled.
/// Returns `true` when `volumes` changed.
pub fn record_device_volume(
    remember: bool,
    volumes: &mut BTreeMap<String, u8>,
    endpoint: Option<&str>,
    percent: u8,
) -> bool {
    if !remember {
        return false;
    }
    let Some(key) = endpoint.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let clamped = percent.min(100);
    if volumes.get(key) == Some(&clamped) {
        return false;
    }
    volumes.insert(key.to_owned(), clamped);
    bound_device_volumes(volumes, &[key]);
    true
}

/// Handles a local output endpoint switch when `remember` is enabled:
/// 1. Saves `current_volume` for `outgoing` (if known).
/// 2. Restores the remembered volume for `incoming` (if present), or records
///    `current_volume` for an unseen `incoming` endpoint without changing volume.
///
/// Returns `(volumes_changed, target_volume_to_apply)`.
pub fn apply_device_volume_switch(
    remember: bool,
    volumes: &mut BTreeMap<String, u8>,
    outgoing: Option<&str>,
    incoming: Option<&str>,
    current_volume: u8,
) -> (bool, Option<u8>) {
    if !remember {
        return (false, None);
    }
    let outgoing = outgoing.map(str::trim).filter(|s| !s.is_empty());
    let incoming = incoming.map(str::trim).filter(|s| !s.is_empty());
    if outgoing == incoming {
        return (false, None);
    }
    let current = current_volume.min(100);
    let mut changed = false;
    if let Some(out_key) = outgoing {
        if volumes.get(out_key) != Some(&current) {
            volumes.insert(out_key.to_owned(), current);
            changed = true;
        }
    }
    let target = if let Some(in_key) = incoming {
        if let Some(&saved) = volumes.get(in_key) {
            let saved = saved.min(100);
            (saved != current).then_some(saved)
        } else {
            volumes.insert(in_key.to_owned(), current);
            changed = true;
            None
        }
    } else {
        None
    };
    let mut preserve: Vec<&str> = Vec::with_capacity(2);
    if let Some(out_key) = outgoing {
        preserve.push(out_key);
    }
    if let Some(in_key) = incoming {
        preserve.push(in_key);
    }
    bound_device_volumes(volumes, &preserve);
    (changed, target)
}

/// Version 4 remembers the speed apart for songs and podcast episodes.
pub const PLAYBACK_STATE_VERSION: u32 = 4;

/// Version of the transport sidecar (`playback_transport.json`).
/// Carries playhead (`current_index`, `position_ms`) and scalar transport
/// settings (`volume`, `shuffle`, `repeat`, `track_speed`, `episode_speed`)
/// stamped with the queue's identity so scalar edits, track changes, periodic
/// playhead ticks, and clean exits never rewrite the multi-MB queue file when
/// queue rows are unchanged.
pub const PLAYBACK_TRANSPORT_VERSION: u32 = 1;

/// Shared playhead and scalar transport settings flattened into both
/// `PlaybackSnapshot` (`playback_state.json`) and `TransportSnapshot` (`playback_transport.json`).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct TransportFields {
    pub current_index: Option<usize>,
    pub position_ms: u32,
    pub volume: u8,
    pub shuffle: bool,
    pub repeat: String,
    pub track_speed: f32,
    pub episode_speed: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_navigation: Option<Arc<renderer_engine::QueueNavigation>>,
}

impl TransportFields {
    pub fn from_playback(state: &PlaybackState) -> Self {
        Self {
            current_index: state.current_index,
            position_ms: state.position_ms,
            volume: state.volume,
            shuffle: state.shuffle,
            repeat: state.repeat.clone(),
            track_speed: state.track_speed,
            episode_speed: state.episode_speed,
            queue_navigation: state.queue_navigation.clone(),
        }
    }

    pub fn scalars_valid(&self) -> bool {
        self.volume <= 100
            && matches!(self.repeat.as_str(), "off" | "context" | "track")
            && [self.track_speed, self.episode_speed]
                .iter()
                .all(|speed| speed.is_finite() && (0.5..=4.0).contains(speed))
    }
}

/// App-owned durable playback state (restored paused on next launch).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct PlaybackSnapshot {
    pub version: u32,
    pub queue: Arc<[Track]>,
    #[serde(flatten)]
    pub transport: TransportFields,
}

impl PlaybackSnapshot {
    pub fn from_playback(state: &PlaybackState) -> Self {
        Self::from_parts(Arc::clone(&state.queue), TransportFields::from_playback(state))
    }

    pub(crate) fn from_parts(mut queue: Arc<[Track]>, transport: TransportFields) -> Self {
        unmark_cached_rows(&mut queue);
        Self { version: PLAYBACK_STATE_VERSION, queue, transport }
    }

    fn is_valid(&self) -> bool {
        self.version == PLAYBACK_STATE_VERSION
            && self.transport.scalars_valid()
            && self
                .transport
                .current_index
                .is_none_or(|index| index < self.queue.len())
            && (!self.queue.is_empty() || self.transport.current_index.is_none())
            && self.queue.iter().all(|track| {
                (track.uri.starts_with("spotify:track:")
                    || track.uri.starts_with("spotify:episode:"))
                    && (track.duration_ms > 0 || track.unavailable)
            })
            && match self.transport.current_index {
                Some(index) => self.transport.position_ms <= self.queue[index].duration_ms,
                None => self.transport.position_ms == 0,
            }
    }

    pub fn queue_identity(&self) -> u64 {
        queue_identity_of(&self.queue)
    }
}

/// Clears session-live download marks without copying unmarked rows.
pub(crate) fn unmark_cached_rows(rows: &mut Arc<[Track]>) {
    if rows.iter().any(|row| row.cached) {
        for row in Arc::make_mut(rows) {
            row.cached = false;
        }
    }
}

/// FNV-1a identity of a queue's ordered URIs.
pub fn queue_identity_of(queue: &[Track]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    fn fold(mut hash: u64, bytes: &[u8]) -> u64 {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
        hash
    }
    let mut hash = fold(OFFSET, &(queue.len() as u64).to_le_bytes());
    for track in queue {
        hash = fold(hash, track.uri.as_bytes());
        hash = fold(hash, &[0xff]);
    }
    hash
}

pub fn empty_queue_identity() -> u64 {
    queue_identity_of(&[])
}

/// Transport sidecar refining `playback_state.json` when queue rows are unchanged.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct TransportSnapshot {
    pub version: u32,
    pub queue_identity: u64,
    #[serde(flatten)]
    pub transport: TransportFields,
}

impl TransportSnapshot {
    pub fn from_playback(state: &PlaybackState, queue_identity: u64) -> Self {
        Self {
            version: PLAYBACK_TRANSPORT_VERSION,
            queue_identity,
            transport: TransportFields::from_playback(state),
        }
    }

    pub fn from_snapshot(snapshot: &PlaybackSnapshot, queue_identity: u64) -> Self {
        Self {
            version: PLAYBACK_TRANSPORT_VERSION,
            queue_identity,
            transport: snapshot.transport.clone(),
        }
    }

    pub fn scalars_valid(&self) -> bool {
        self.version == PLAYBACK_TRANSPORT_VERSION && self.transport.scalars_valid()
    }
}

/// Managed application state. Only the contract fields are serialized; the
/// cache bookkeeping and the data dir are internal.
#[derive(Debug, Serialize)]
pub struct AppState {
    pub playback: PlaybackState,
    pub playlists: Vec<Playlist>,
    pub playlist_tree: Vec<LibraryNodeDetail>,
    pub me_id: String,
    #[serde(skip)]
    pub playlists_fetched_at: Option<i64>,
    /// This process received an authenticated rootlist, not just disk cache.
    /// The initial get_state pull can race the `library` event.
    #[serde(skip)]
    pub library_fresh: bool,
    /// Library events must follow publication of their playback identity.
    #[serde(skip)]
    pub(crate) library_identity_published: bool,
    /// Most-recently-opened first LRU metadata index; limited to [`TRACKS_CACHE_MAX`] entries.
    #[serde(skip)]
    pub tracks_index: Vec<PlaylistTracksIndexEntry>,
    /// At most one recently opened/browsed playlist held in RAM (shared via
    /// `Arc<[Track]>`). All other cached playlists stay on disk under
    /// `tracks/<id>.json` and are read on demand.
    #[serde(skip)]
    pub active_tracks: Option<PlaylistTracksEntry>,
    /// Signals when the current account's asynchronous disk load
    /// (`playlist_membership.json` and `tracks/index.json`) has completed.
    #[serde(skip)]
    pub(crate) account_disk_load: Arc<tokio::sync::watch::Sender<bool>>,
    /// Coalesces rapid `hydrate_library_covers` writes to `playlist_list.json`.
    #[serde(skip)]
    pub(crate) cover_hydration_flush_scheduled: bool,
    #[serde(skip)]
    pub data_dir: PathBuf,
    /// Current-generation background detail owner per playlist. Obsolete
    /// tasks may finish, but cannot release or queue work for a newer owner.
    #[serde(skip)]
    playlist_refreshing: HashMap<String, PlaylistRefresh>,
    #[serde(skip)]
    playlist_refresh_sequence: u64,
    /// Serializes playlist state mutation with its rebuildable cache write.
    /// Async fetches may finish out of order; holding this outside the
    /// AppState lock lets off-thread disk I/O proceed without blocking state
    /// readers or Tokio workers while keeping memory and disk in one order.
    #[serde(skip)]
    pub(crate) playlist_persistence: Arc<tokio::sync::Mutex<()>>,
    /// True while a background library refresh (with retries) is running.
    #[serde(skip)]
    pub library_fetching: bool,
    /// Set when a trigger arrives mid-chain; the running chain re-runs once
    /// more instead of the trigger being dropped.
    #[serde(skip)]
    pub library_refresh_queued: bool,

    /// Monotonic process-local fence for in-flight library, detail, and
    /// membership requests. Successful deletes advance it; disk caches do not
    /// carry this ephemeral generation across launches.
    #[serde(skip)]
    pub library_generation: u64,
    /// Successful mutations must not install into a different login session.
    #[serde(skip)]
    pub(crate) account_generation: u64,
    /// Confirmed track edits fence every detail and membership read, including
    /// uncached foreground browses that bypass background refresh coalescing.
    #[serde(skip)]
    playlist_generations: HashMap<String, u64>,
    /// Fences full Liked Songs walks against confirmed personal-API writes.
    #[serde(skip)]
    pub liked_generation: u64,
    /// Account-independent disk-cache measurement ownership.
    #[serde(skip)]
    pub(crate) cache_stats: CacheStatsMemo,
    /// Reverse lookup index answering "which of my containers hold this
    /// track": owned playlists plus the Liked Songs collection. Backs the
    /// player bar's saved mark without any network round trip at play time.
    #[serde(skip)]
    pub memberships: Vec<MembershipEntry>,
    /// True while a background membership reconciliation chain is running.
    #[serde(skip)]
    pub membership_fetching: bool,
    /// Set when a trigger arrives mid-chain, mirroring
    /// [`library_refresh_queued`](AppState::library_refresh_queued).
    #[serde(skip)]
    pub membership_refresh_queued: bool,
    /// A session came up and asked for a full Liked Songs walk that has not
    /// landed yet. Library edits never ask: they cannot change likes.
    #[serde(skip)]
    pub(crate) liked_walk_wanted: bool,
    /// When this account's last full Liked Songs walk landed.
    #[serde(skip)]
    liked_walked_at: Option<Instant>,
    /// The native window is minimized, so playhead heartbeats are not sent to
    /// a webview nobody can see.
    #[serde(skip)]
    pub(crate) window_minimized: bool,
    /// When the newest heartbeat withheld from the minimized window arrived;
    /// `None` once a full state has given the window the exact playhead.
    /// Restoring the window projects that heartbeat to now and sends it once.
    #[serde(skip)]
    pub(crate) withheld_heartbeat_at: Option<Instant>,
    /// Most recently resolved local OS audio output endpoint key for per-device volume memory.
    #[serde(skip)]
    pub(crate) active_audio_endpoint: Option<String>,
    /// Coalesces live volume slider updates into a single debounced `settings.json` write.
    #[serde(skip)]
    pub(crate) device_volume_flush_scheduled: bool,
}

/// Minimum interval between full Liked Songs walks for one account.
pub const LIKED_WALK_MIN_INTERVAL: Duration = Duration::from_secs(10 * 60);

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            playback: PlaybackState::default(),
            playlists: Vec::new(),
            playlist_tree: Vec::new(),
            me_id: String::new(),
            playlists_fetched_at: None,
            library_fresh: false,
            library_identity_published: false,
            tracks_index: Vec::new(),
            active_tracks: None,
            account_disk_load: Arc::new(tokio::sync::watch::channel(true).0),
            cover_hydration_flush_scheduled: false,
            data_dir,
            playlist_refreshing: HashMap::new(),
            playlist_persistence: Arc::new(tokio::sync::Mutex::new(())),
            playlist_refresh_sequence: 0,
            library_fetching: false,
            library_refresh_queued: false,
            library_generation: 0,
            account_generation: 0,
            playlist_generations: HashMap::new(),
            liked_generation: 0,
            cache_stats: CacheStatsMemo::default(),
            memberships: Vec::new(),
            membership_fetching: false,
            membership_refresh_queued: false,
            liked_walk_wanted: false,
            liked_walked_at: None,
            window_minimized: false,
            withheld_heartbeat_at: None,
            active_audio_endpoint: None,
            device_volume_flush_scheduled: false,
        }
    }

    /// Selects the last signed-in account before auth completes. Cold-start
    /// fast path: loads ONLY `playlist_list.json` synchronously for
    /// first paint and returns the account/gate needed to load
    /// `playlist_membership.json` and `tracks/index.json` asynchronously via
    /// `spawn_blocking` in parallel with engine boot + WebView load.
    pub(crate) fn select_last_account_list_only(
        &mut self,
    ) -> Option<(String, u64, PathBuf, Arc<tokio::sync::watch::Sender<bool>>)> {
        if crate::presentation::active() {
            return None;
        }
        let account = load_last_account(&self.data_dir)?;
        let loaded = load_account_list_only(&self.data_dir, &account);
        self.install_library_account(&account, Some(loaded));
        let gate = Arc::new(tokio::sync::watch::channel(false).0);
        let previous = std::mem::replace(&mut self.account_disk_load, gate.clone());
        previous.send_replace(true);
        self.playback.auth_state = "authenticating".to_owned();
        self.playback.username = account.clone();
        Some((account, self.account_generation, self.library_dir(), gate))
    }

    /// Completes a cold start with the rest of the account's library, unless
    /// another account was selected while it loaded.
    pub(crate) fn finish_last_account(
        &mut self,
        account: &str,
        generation: u64,
        memberships: Vec<MembershipEntry>,
        tracks_index: Vec<PlaylistTracksIndexEntry>,
    ) {
        if self.account_generation == generation && self.me_id == account {
            self.memberships = memberships;
            self.tracks_index = tracks_index;
        }
    }

    /// Names the selected account on a state that has no username of its own:
    /// one from an engine still (re)authenticating. A logged-out state never
    /// borrows it, and an authenticated one always carries its own.
    pub(crate) fn present_account(&self, state: &mut PlaybackState) {
        if state.username.is_empty()
            && !matches!(state.auth_state.as_str(), "ready" | "logged_out" | "needs_login")
        {
            state.username.clone_from(&self.me_id);
        }
    }

    /// Whether the selected library may be shown: it belongs to the identity
    /// the window currently holds. A namespace selected while another
    /// account's transport is still published stays hidden until its own is.
    pub(crate) fn library_visible(&self) -> bool {
        !self.me_id.is_empty()
            && self.playback.username == self.me_id
            && !matches!(self.playback.auth_state.as_str(), "logged_out" | "needs_login")
    }

    /// Asks for a full Liked Songs walk unless one landed within
    /// [`LIKED_WALK_MIN_INTERVAL`].
    pub(crate) fn request_liked_walk(&mut self, now: Instant) -> bool {
        if self.liked_walked_at.is_some_and(|at| now.saturating_duration_since(at) < LIKED_WALK_MIN_INTERVAL) {
            return false;
        }
        self.liked_walk_wanted = true;
        true
    }

    pub(crate) fn library_dir(&self) -> PathBuf {
        library_dir_for(&self.data_dir, &self.me_id)
    }

    /// Account namespaces retain offline data across disconnects without ever
    /// borrowing another account's library or listening history.
    #[cfg(test)]
    pub(crate) fn select_library_account(&mut self, account: &str) -> bool {
        if self.me_id == account { return false; }
        let loaded = (!account.is_empty() && !crate::presentation::active())
            .then(|| load_account_library_from_disk(&self.data_dir, account));
        self.install_library_account(account, loaded)
    }

    /// Installs an account namespace using disk data already loaded off-thread.
    pub(crate) fn install_library_account(
        &mut self,
        account: &str,
        loaded: Option<LoadedAccountLibrary>,
    ) -> bool {
        if self.me_id == account { return false; }
        self.account_generation = self.account_generation.wrapping_add(1);
        self.library_generation = self.library_generation.wrapping_add(1);
        self.liked_generation = self.liked_generation.wrapping_add(1);
        self.me_id = account.to_owned();
        self.library_fresh = false;
        self.library_identity_published = false;
        self.playlists_fetched_at = None;
        self.playlists.clear();
        self.playlist_tree.clear();
        self.tracks_index.clear();
        self.active_tracks = None;
        self.memberships.clear();
        self.playlist_generations.clear();
        self.liked_walk_wanted = false;
        self.liked_walked_at = None;
        self.cover_hydration_flush_scheduled = false;
        let ready = Arc::new(tokio::sync::watch::channel(true).0);
        let previous = std::mem::replace(&mut self.account_disk_load, ready);
        previous.send_replace(true);
        if account.is_empty() || crate::presentation::active() { return true; }
        if let Some(loaded) = loaded {
            if let Some(cache) = loaded.list {
                self.playlists = cache.playlists;
                self.playlist_tree = cache.playlist_tree;
                self.playlists_fetched_at = cache.fetched_at;
            }
            self.tracks_index = loaded.tracks_index;
            self.memberships = loaded.memberships;
        }
        true
    }

    pub(crate) fn fence_library_reads(&mut self) {
        self.account_generation = self.account_generation.wrapping_add(1);
        self.library_generation = self.library_generation.wrapping_add(1);
        self.library_fresh = false;
    }

    pub(crate) fn check_account_generation(&self, generation: u64) -> Result<(), String> {
        if self.account_generation == generation {
            Ok(())
        } else {
            Err("the account changed before the library operation completed".to_owned())
        }
    }

    pub(crate) fn playlist_generation(&self, id: &str) -> u64 {
        self.playlist_generations.get(id).copied().unwrap_or(0)
    }

    pub(crate) fn record_playlist_edit(&mut self, id: &str) -> bool {
        let generation = self.playlist_generations.entry(id.to_owned()).or_default();
        *generation = generation.wrapping_add(1);
        let cleared_active = self.active_tracks.as_ref().is_some_and(|entry| entry.id == id);
        if cleared_active {
            self.active_tracks = None;
        }
        remove_from_tracks_index(&mut self.tracks_index, id) || cleared_active
    }

    pub(crate) fn record_playlist_rename(&mut self, id: &str, name: &str) {
        let generation = self.playlist_generations.entry(id.to_owned()).or_default();
        *generation = generation.wrapping_add(1);
        if let Some(playlist) = self.playlists.iter_mut().find(|playlist| playlist.id == id) {
            playlist.name = name.trim().to_owned();
        }
    }

    pub(crate) fn playlist_read_is_current(&self, id: &str, generation: u64) -> bool {
        self.playlist_generation(id) == generation
    }

    pub(crate) fn record_liked_write(&mut self, uris: &[String], saved: bool) -> bool {
        if !uris.iter().any(|uri| uri.starts_with("spotify:track:")) {
            return false;
        }
        self.liked_generation = self.liked_generation.wrapping_add(1);
        apply_liked_write(&mut self.memberships, uris, saved)
    }

    /// Returns no result for a read overtaken by a landed like/unlike, and
    /// coalesces a fresh walk into the running reconciliation chain: the walk
    /// stays wanted until one lands.
    pub(crate) fn commit_liked_read(&mut self, generation: u64, uris: HashSet<String>, now: Instant) -> Option<bool> {
        if self.liked_generation != generation {
            self.membership_refresh_queued = true;
            return None;
        }
        self.liked_walk_wanted = false;
        self.liked_walked_at = Some(now);
        Some(upsert_membership(&mut self.memberships, MembershipEntry {
            id: LIKED_MEMBERSHIP_ID.to_owned(),
            revision: String::new(),
            uris: Arc::new(uris),
        }))
    }

    pub(crate) fn start_playlist_refresh(&mut self, id: &str, cause: RefreshCause) -> Option<PlaylistRefreshOwner> {
        if let Some(refresh) = self.playlist_refreshing.get_mut(id) {
            if refresh.owner.account_generation == self.account_generation
                && refresh.owner.library_generation == self.library_generation
            {
                refresh.queued |= cause == RefreshCause::Edit;
                return None;
            }
        }
        self.playlist_refresh_sequence = self.playlist_refresh_sequence.wrapping_add(1);
        let owner = PlaylistRefreshOwner {
            account_generation: self.account_generation,
            library_generation: self.library_generation,
            task: self.playlist_refresh_sequence,
        };
        self.playlist_refreshing.insert(id.to_owned(), PlaylistRefresh { owner, queued: false });
        Some(owner)
    }

    /// A queued edit retains the same owner for another pass, without a gap
    /// in which another trigger could launch a duplicate request.
    pub(crate) fn finish_playlist_refresh(&mut self, id: &str, owner: PlaylistRefreshOwner) -> Option<bool> {
        let refresh = self.playlist_refreshing.get_mut(id)?;
        if refresh.owner != owner { return None; }
        if owner.account_generation == self.account_generation
            && owner.library_generation == self.library_generation
            && std::mem::take(&mut refresh.queued)
        {
            return Some(true);
        }
        self.playlist_refreshing.remove(id);
        Some(false)
    }
}

/// Why a playlist refresh was triggered. An edit committed while a fetch is
/// out must not be spoken over by that older read, so it queues one more
/// pass; a plain re-open of the same playlist is already answered by the
/// fetch in flight, which is about to emit exactly the payload the second
/// pass would have fetched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshCause {
    Reopen,
    Edit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlaylistRefreshOwner {
    account_generation: u64,
    pub(crate) library_generation: u64,
    task: u64,
}

#[derive(Debug)]
struct PlaylistRefresh {
    owner: PlaylistRefreshOwner,
    queued: bool,
}

/// Serializes cache stats scans and cache clears so concurrent `get_cache_stats`
/// never reads stale/partial sizes during a clear.
#[derive(Debug, Default)]
pub(crate) struct CacheStatsMemo {
    inner: Arc<tokio::sync::Mutex<Option<(i64, CacheStats)>>>,
}

impl CacheStatsMemo {
    pub(crate) fn lock(&self) -> Arc<tokio::sync::Mutex<Option<(i64, CacheStats)>>> {
        Arc::clone(&self.inner)
    }
}

/// Tiny LRU metadata entry stored in `library/<hash>/tracks/index.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaylistTracksIndexEntry {
    pub id: String,
    #[serde(default)]
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracks_key: Option<String>,
    #[serde(default)]
    pub rows_complete: bool,
}

/// One cached playlist tracks payload, stored in its own per-playlist file
/// `library/<hash>/tracks/<playlist_id>.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaylistTracksEntry {
    pub id: String,
    pub fetched_at: Option<i64>,
    /// Playlist4 revision hex; the Web API snapshot id.
    pub revision: String,
    /// Stored without their session-live fields; see [`StoredTrack`].
    /// Shared via `Arc` so returning cached details and serializing off-lock
    /// never deep-clone track rows under `AppState`'s mutex.
    #[serde(serialize_with = "store_tracks")]
    pub tracks: Arc<[Track]>,
    /// Proof belongs to these exact rows, not the library's song count.
    #[serde(default)]
    pub rows_complete: bool,
    /// Playlist-local tracks skipped by automatic playback.
    #[serde(default)]
    pub excluded_track_ids: Vec<String>,
    /// The engine's name for exactly these rows (`PlaylistBrowse::tracks_key`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracks_key: Option<String>,
}

impl PlaylistTracksEntry {
    pub fn index_entry(&self) -> PlaylistTracksIndexEntry {
        PlaylistTracksIndexEntry {
            id: self.id.clone(),
            revision: self.revision.clone(),
            tracks_key: self.tracks_key.clone(),
            rows_complete: self.rows_complete,
        }
    }

    /// Compares the durable fields written to disk (ignoring `fetched_at` and
    /// session-live track fields such as `cached`).
    pub fn content_eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.revision == other.revision
            && self.rows_complete == other.rows_complete
            && self.excluded_track_ids == other.excluded_track_ids
            && self.tracks_key == other.tracks_key
            && self
                .tracks
                .iter()
                .map(StoredTrack::from)
                .eq(other.tracks.iter().map(StoredTrack::from))
    }
}

// ---------------------------------------------------------------------------
// Data directory
// ---------------------------------------------------------------------------

/// `%LOCALAPPDATA%\Spotifine` on Windows; macOS uses the user's Application
/// Support directory so the library and playback state survive restarts
/// instead of landing in the temporary-directory fallback.
pub fn data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        return PathBuf::from(std::env::var_os("HOME").expect("macOS home directory unavailable"))
            .join("Library/Application Support/Spotifine");
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("Spotifine");
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Local")
                .join("Spotifine");
        }
        std::env::temp_dir().join("Spotifine")
    }
}


fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

static SETTINGS_GEN: AtomicU64 = AtomicU64::new(0);
static SETTINGS_PERSISTED_GEN: AtomicU64 = AtomicU64::new(0);
static SETTINGS_DISK_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

static SETTINGS: LazyLock<Mutex<AppSettings>> = LazyLock::new(|| {
    let mut settings: AppSettings = std::fs::read(settings_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if !matches!(settings.audio_cache_limit_mb, 0 | 1024 | 2048 | 4096 | 8192) {
        settings.audio_cache_limit_mb = DEFAULT_AUDIO_CACHE_LIMIT_MB;
    }
    settings.audio_output_device = normalize_output_device(settings.audio_output_device);
    sanitize_device_volumes(&mut settings.device_volumes);
    Mutex::new(settings)
});

/// Returns the preferences that apply to this run without changing saved settings.
fn effective(mut settings: AppSettings) -> AppSettings {
    let presenting = crate::presentation::active();
    if presenting {
        settings.spotify_listening_enabled = false;
        settings.devices_enabled = false;
    }
    if settings.playback_backend == "soloist" && (presenting || crate::soloist::platform_build().is_none()) {
        settings.playback_backend = "builtin".to_owned();
    }
    settings
}

pub fn load_app_settings() -> AppSettings {
    effective(SETTINGS.lock().clone())
}

pub(crate) fn library_dir_for(data_dir: &Path, account: &str) -> PathBuf {
    use sha1::{Digest, Sha1};
    data_dir.join("library").join(format!("{:x}", Sha1::digest(account.as_bytes())))
}

pub(crate) struct LoadedAccountLibrary {
    pub(crate) list: Option<PlaylistListCache>,
    pub(crate) tracks_index: Vec<PlaylistTracksIndexEntry>,
    pub(crate) memberships: Vec<MembershipEntry>,
}

/// Loads ONLY `playlist_list.json` synchronously for cold-start first paint.
/// `playlist_membership.json` and `tracks/index.json` load off-thread in parallel.
pub(crate) fn load_account_list_only(data_dir: &Path, account: &str) -> LoadedAccountLibrary {
    let dir = library_dir_for(data_dir, account);
    let list = load_playlist_list(&dir)
        .filter(|cache| cache.me_id == account)
        .map(|mut cache| {
            order_by_last_activity(&mut cache.playlists);
            cache
        });
    LoadedAccountLibrary {
        list,
        tracks_index: Vec::new(),
        memberships: Vec::new(),
    }
}

pub(crate) fn load_account_library_from_disk(data_dir: &Path, account: &str) -> LoadedAccountLibrary {
    let mut loaded = load_account_list_only(data_dir, account);
    let dir = library_dir_for(data_dir, account);
    loaded.tracks_index = load_tracks_index(&dir);
    loaded.memberships = load_membership(&dir);
    loaded
}

fn write_settings_file(settings: &AppSettings) -> Result<(), String> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create settings directory: {error}"))?;
    }
    write_json_atomic(path, settings, true)
}

pub fn update_app_settings(change: impl FnOnce(&mut AppSettings)) -> Result<AppSettings, String> {
    let _disk = SETTINGS_DISK_LOCK.lock();
    let mut guard = SETTINGS.lock();
    let mut next = guard.clone();
    change(&mut next);
    let current_gen = SETTINGS_GEN.load(Ordering::Acquire);
    let persisted_gen = SETTINGS_PERSISTED_GEN.load(Ordering::Acquire);
    if next == *guard && current_gen == persisted_gen {
        return Ok(effective(next));
    }
    write_settings_file(&next)?;
    let next_gen = current_gen.wrapping_add(1);
    *guard = next.clone();
    SETTINGS_GEN.store(next_gen, Ordering::Release);
    SETTINGS_PERSISTED_GEN.store(next_gen, Ordering::Release);
    Ok(effective(next))
}

/// Updates settings in memory and advances the generation for a coalesced background flush
/// (used for live volume slider ticks so dragging never spams `fsync` or blocks on disk I/O).
pub fn update_app_settings_deferred(change: impl FnOnce(&mut AppSettings) -> bool) -> bool {
    let mut guard = SETTINGS.lock();
    if change(&mut guard) {
        SETTINGS_GEN.fetch_add(1, Ordering::AcqRel);
        true
    } else {
        false
    }
}

/// Persists any deferred in-memory settings changes once cleanly, serialized with
/// `update_app_settings` so stale snapshots can never overwrite newer settings on disk.
pub fn flush_app_settings() -> Result<(), String> {
    if SETTINGS_GEN.load(Ordering::Acquire) == SETTINGS_PERSISTED_GEN.load(Ordering::Acquire) {
        return Ok(());
    }
    let _disk = SETTINGS_DISK_LOCK.lock();
    let (snapshot, generation) = {
        let guard = SETTINGS.lock();
        let generation = SETTINGS_GEN.load(Ordering::Acquire);
        if generation == SETTINGS_PERSISTED_GEN.load(Ordering::Acquire) {
            return Ok(());
        }
        (guard.clone(), generation)
    };
    write_settings_file(&snapshot)?;
    SETTINGS_PERSISTED_GEN.store(generation, Ordering::Release);
    Ok(())
}

/// Offloads settings persistence (`std::fs` + `sync_all`) onto the blocking pool.
pub async fn update_app_settings_async(
    change: impl FnOnce(&mut AppSettings) + Send + 'static,
) -> Result<AppSettings, String> {
    tokio::task::spawn_blocking(move || update_app_settings(change))
        .await
        .map_err(|error| format!("could not update settings: {error}"))?
}

fn playback_state_path(dir: &Path) -> PathBuf {
    dir.join("playback_state.json")
}

fn playback_transport_path(dir: &Path) -> PathBuf {
    dir.join("playback_transport.json")
}

/// Loads `playback_state.json` and applies the fresher `playback_transport.json`
/// sidecar when it names the same queue.
fn load_playback_snapshot_from(dir: &Path) -> Option<PlaybackSnapshot> {
    let state_path = playback_state_path(dir);
    match std::fs::read(&state_path) {
        Ok(bytes) => {
            let mut snapshot: PlaybackSnapshot = serde_json::from_slice(&bytes).ok()?;
            if !snapshot.is_valid() {
                return None;
            }
            if let Some(transport) = load_transport(dir, &snapshot) {
                snapshot.transport = transport.transport;
            }
            Some(snapshot)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let transport: TransportSnapshot =
                serde_json::from_slice(&std::fs::read(playback_transport_path(dir)).ok()?).ok()?;
            (transport.scalars_valid()
                && transport.queue_identity == empty_queue_identity()
                && transport.transport.current_index.is_none()
                && transport.transport.position_ms == 0)
            .then_some(PlaybackSnapshot {
                version: PLAYBACK_STATE_VERSION,
                queue: Arc::from([]),
                transport: transport.transport,
            })
        }
        Err(_) => None,
    }
}

fn load_transport(dir: &Path, snapshot: &PlaybackSnapshot) -> Option<TransportSnapshot> {
    let path = playback_transport_path(dir);
    let written = std::fs::metadata(&path).ok()?.modified().ok()?;
    let snapshot_written = std::fs::metadata(playback_state_path(dir))
        .ok()?
        .modified()
        .ok()?;
    if written < snapshot_written {
        return None;
    }
    let transport: TransportSnapshot = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    (transport.scalars_valid()
        && transport.queue_identity == snapshot.queue_identity()
        && transport_resolves(&transport, snapshot))
    .then_some(transport)
}

fn transport_resolves(transport: &TransportSnapshot, snapshot: &PlaybackSnapshot) -> bool {
    match transport.transport.current_index {
        Some(index) => snapshot
            .queue
            .get(index)
            .is_some_and(|track| transport.transport.position_ms <= track.duration_ms),
        None => transport.transport.position_ms == 0,
    }
}

pub fn load_playback_snapshot() -> Option<PlaybackSnapshot> {
    if crate::presentation::active() { return None; }
    load_playback_snapshot_from(&data_dir())
}

fn save_playback_snapshot_to(dir: &Path, snapshot: &PlaybackSnapshot) -> Result<(), String> {
    if !snapshot.is_valid() {
        return Err("refusing to persist an invalid playback snapshot".to_owned());
    }
    write_json_atomic(playback_state_path(dir), snapshot, true)
}

pub fn save_playback_snapshot(snapshot: &PlaybackSnapshot) -> Result<(), String> {
    save_playback_snapshot_to(&data_dir(), snapshot)
}

fn save_transport_snapshot_to(
    dir: &Path,
    transport: &TransportSnapshot,
    durable: bool,
) -> Result<(), String> {
    if !transport.scalars_valid() {
        return Err("refusing to persist an invalid playback transport snapshot".to_owned());
    }
    write_json_atomic(playback_transport_path(dir), transport, durable)
}

/// Persists the playhead, transport settings, and remaining occurrence order.
pub fn save_playback_transport(transport: &TransportSnapshot, durable: bool) -> Result<(), String> {
    save_transport_snapshot_to(&data_dir(), transport, durable)
}

pub fn clear_playback_snapshot() -> Result<(), String> {
    if !persistent() { return Ok(()); }
    let dir = data_dir();
    for path in [playback_state_path(&dir), playback_transport_path(&dir)] {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not clear playback state: {error}")),
        }
    }
    Ok(())
}

/// Diagnostic logs under the app data directory: `spotifine.log` and the
/// engine's `playback_engine.log`.
pub fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

/// Engine `--state-dir`: the app data directory's `engine` child, overridable
/// via `SPOTIFY_STATE_DIR`.
pub fn engine_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SPOTIFY_STATE_DIR") {
        return PathBuf::from(dir);
    }
    data_dir().join("engine")
}

// ---------------------------------------------------------------------------
// playlist_list.json
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub struct PlaylistListCache {
    pub version: u32,
    pub fetched_at: Option<i64>,
    pub me_id: String,
    pub playlists: Vec<Playlist>,
    #[serde(default)]
    pub playlist_tree: Vec<LibraryNodeDetail>,
}

pub fn load_playlist_list(dir: &Path) -> Option<PlaylistListCache> {
    let bytes = std::fs::read(dir.join("playlist_list.json")).ok()?;
    let mut cache: PlaylistListCache = serde_json::from_slice(&bytes).ok()?;
    for playlist in &mut cache.playlists {
        playlist.description = sanitize_playlist_description(&playlist.description);
    }
    Some(cache)
}

pub fn save_playlist_list(dir: &Path, cache: &PlaylistListCache) {
    if let Err(error) = write_json_atomic(dir.join("playlist_list.json"), cache, false) {
        eprintln!("Spotifine: could not persist library: {error}");
    }
}

pub fn save_playlist_list_fast(dir: &Path, cache: &PlaylistListCache) {
    if let Err(error) = write_json_atomic(dir.join("playlist_list.json"), cache, false) {
        eprintln!("Spotifine: could not persist hydrated library covers: {error}");
    }
}

// ---------------------------------------------------------------------------
// library/account.json
// ---------------------------------------------------------------------------

/// The account that last signed in here, so the next launch can open its
/// library namespace before the session is up. Cleared when the engine has no
/// account any more (logout, or credentials it can no longer use).
#[derive(Serialize, Deserialize)]
struct LastAccount {
    account: String,
}

fn last_account_path(data_dir: &Path) -> PathBuf {
    data_dir.join("library").join("account.json")
}

fn load_last_account(data_dir: &Path) -> Option<String> {
    let bytes = std::fs::read(last_account_path(data_dir)).ok()?;
    serde_json::from_slice::<LastAccount>(&bytes)
        .ok()
        .map(|last| last.account)
        .filter(|account| !account.is_empty())
}

pub fn remember_last_account(data_dir: &Path, account: &str) -> Result<(), String> {
    if !persistent() { return Ok(()); }
    let path = last_account_path(data_dir);
    if !account.is_empty() {
        return write_json_atomic(path, &LastAccount { account: account.to_owned() }, true);
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not forget the last account: {error}")),
    }
}

// ---------------------------------------------------------------------------
// tracks/<playlist_id>.json + tracks/index.json
// ---------------------------------------------------------------------------

/// Validates that `id` is strictly alphanumeric plus `_`/`-` before joining it
/// as a filename under `tracks/`.
pub fn is_valid_playlist_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn tracks_dir(dir: &Path) -> PathBuf {
    dir.join("tracks")
}

fn tracks_index_path(dir: &Path) -> PathBuf {
    tracks_dir(dir).join("index.json")
}

fn playlist_tracks_path(dir: &Path, id: &str) -> Option<PathBuf> {
    is_valid_playlist_id(id).then(|| tracks_dir(dir).join(format!("{id}.json")))
}

/// A track as `tracks/<playlist_id>.json` stores it: its durable fields only.
/// The download mark is about the audio cache, which this file knows nothing
/// about and which may be pruned or cleared at any time; queue contexts and
/// edit snapshots belong to one queue. Read back, they take their defaults.
#[derive(PartialEq, Serialize)]
struct StoredTrack<'a> {
    id: &'a str,
    uri: &'a str,
    name: &'a str,
    artist_names: &'a [String],
    artist_ids: &'a [String],
    artist_id: &'a str,
    album_id: &'a str,
    album_name: &'a str,
    cover_url: &'a str,
    duration_ms: u32,
    play_count: Option<u64>,
    added_at: Option<i64>,
    unavailable: bool,
    unavailable_reason: Option<&'a str>,
}

impl<'a> From<&'a Track> for StoredTrack<'a> {
    fn from(track: &'a Track) -> Self {
        // Exhaustive, so that a new field has to choose a side.
        let Track { id, uri, name, artist_names, artist_ids, artist_id, album_id, album_name, cover_url, duration_ms,
            play_count, added_at, unavailable, unavailable_reason, cached: _, context: _, effective_edit: _ } = track;
        Self { id, uri, name, artist_names, artist_ids, artist_id, album_id, album_name, cover_url, duration_ms: *duration_ms,
            play_count: *play_count, added_at: *added_at, unavailable: *unavailable, unavailable_reason: unavailable_reason.as_deref() }
    }
}

fn store_tracks<S: serde::Serializer>(tracks: &[Track], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(tracks.iter().map(StoredTrack::from))
}

pub fn load_tracks_index(dir: &Path) -> Vec<PlaylistTracksIndexEntry> {
    let bytes = match std::fs::read(tracks_index_path(dir)) {
        Ok(bytes) => bytes,
        Err(_) => return Vec::new(),
    };
    let mut entries: Vec<PlaylistTracksIndexEntry> = match serde_json::from_slice(&bytes) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    entries.retain(|entry| is_valid_playlist_id(&entry.id));
    entries.truncate(TRACKS_CACHE_MAX);
    entries
}

pub fn load_playlist_tracks_entry(dir: &Path, id: &str) -> Option<PlaylistTracksEntry> {
    let path = playlist_tracks_path(dir, id)?;
    let bytes = std::fs::read(path).ok()?;
    let mut entry: PlaylistTracksEntry = serde_json::from_slice(&bytes).ok()?;
    if entry.id != id {
        return None;
    }
    if entry.tracks.iter().any(|t| t.artist_ids.len() != t.artist_names.len()) {
        for track in Arc::make_mut(&mut entry.tracks) {
            align_artist_ids(track);
        }
    }
    Some(entry)
}

/// Inserts or promotes one entry at the front of the LRU index, returning any
/// playlist IDs evicted past [`TRACKS_CACHE_MAX`].
pub fn upsert_tracks_index(
    index: &mut Vec<PlaylistTracksIndexEntry>,
    entry: PlaylistTracksIndexEntry,
) -> Vec<String> {
    index.retain(|existing| existing.id != entry.id);
    index.insert(0, entry);
    if index.len() > TRACKS_CACHE_MAX {
        index.drain(TRACKS_CACHE_MAX..).map(|evicted| evicted.id).collect()
    } else {
        Vec::new()
    }
}

pub fn remove_from_tracks_index(index: &mut Vec<PlaylistTracksIndexEntry>, id: &str) -> bool {
    let before = index.len();
    index.retain(|existing| existing.id != id);
    index.len() != before
}

pub fn save_playlist_tracks_entry(
    dir: &Path,
    entry: &PlaylistTracksEntry,
    index: &[PlaylistTracksIndexEntry],
    evicted: &[String],
) {
    if !persistent() {
        return;
    }
    let Some(path) = playlist_tracks_path(dir, &entry.id) else {
        return;
    };
    if let Err(error) = write_json_atomic(path, entry, false) {
        eprintln!("Spotifine: could not write playlist tracks cache {}: {error}", entry.id);
    }
    if let Err(error) = write_json_atomic(tracks_index_path(dir), index, false) {
        eprintln!("Spotifine: could not write playlist tracks index: {error}");
    }
    for id in evicted {
        if let Some(evicted_path) = playlist_tracks_path(dir, id) {
            let _ = std::fs::remove_file(evicted_path);
        }
    }
}

pub fn remove_playlist_tracks_files(
    dir: &Path,
    ids: &[String],
    index: &[PlaylistTracksIndexEntry],
) {
    if !persistent() {
        return;
    }
    for id in ids {
        if let Some(path) = playlist_tracks_path(dir, id) {
            let _ = std::fs::remove_file(path);
        }
    }
    if let Err(error) = write_json_atomic(tracks_index_path(dir), index, false) {
        eprintln!("Spotifine: could not write playlist tracks index: {error}");
    }
}

// ---------------------------------------------------------------------------
// playlist_membership.json
// ---------------------------------------------------------------------------

/// Membership sentinel for the user's Liked Songs collection: not a rootlist
/// playlist, but it must light the same saved mark the playlists do.
pub const LIKED_MEMBERSHIP_ID: &str = "liked";

/// One indexed container's track URIs. Playlists also carry their Playlist4
/// revision so reconciliation can skip an unchanged fetch; Liked Songs has no
/// revision and permanently carries an empty one.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MembershipEntry {
    pub id: String,
    pub revision: String,
    /// Track URIs (`spotify:track:<id>`), deduplicated and shared via `Arc`
    /// so heart-clicks and off-lock persistence never clone 20k+ strings under
    /// `AppState`'s mutex.
    pub uris: Arc<HashSet<String>>,
}

impl MembershipEntry {
    pub fn contains(&self, uri: &str) -> bool {
        self.uris.contains(uri)
    }

}

/// On-disk shape of `playlist_membership.json`. The URI sets serialize as
/// plain arrays, so the file stays diffable and hand-editable.
#[derive(Serialize, Deserialize)]
struct MembershipCache {
    version: u32,
    saved_at: Option<i64>,
    entries: Vec<MembershipEntry>,
}

pub fn load_membership(dir: &Path) -> Vec<MembershipEntry> {
    let bytes = match std::fs::read(dir.join("playlist_membership.json")) {
        Ok(bytes) => bytes,
        Err(_) => return Vec::new(),
    };
    serde_json::from_slice::<MembershipCache>(&bytes)
        .map(|cache| cache.entries)
        .unwrap_or_default()
}

pub fn save_membership(dir: &Path, entries: &[MembershipEntry]) {
    #[derive(Serialize)]
    struct MembershipCacheRef<'a> {
        version: u32,
        saved_at: Option<i64>,
        entries: &'a [MembershipEntry],
    }
    let cache = MembershipCacheRef { version: 1, saved_at: Some(now_secs()), entries };
    write_json_cache(dir.join("playlist_membership.json"), &cache);
}

/// Inserts or replaces one container's membership. Returns whether anything
/// changed, so callers can skip pointless persistence and UI events when a
/// browse confirmed what the index already knew.
pub fn upsert_membership(entries: &mut Vec<MembershipEntry>, entry: MembershipEntry) -> bool {
    match entries.iter_mut().find(|existing| existing.id == entry.id) {
        Some(existing) => {
            let changed = existing.revision != entry.revision || existing.uris != entry.uris;
            if changed {
                *existing = entry;
            }
            changed
        }
        None => {
            entries.push(entry);
            true
        }
    }
}

/// A confirmed Liked Songs write, applied to the index at once. The index is
/// what answers "is this in Liked Songs" everywhere — the player bar's mark,
/// the track menu — so a like made here must not wait for the next reconcile
/// pass to show. Only track URIs belong to the collection. An index that has
/// never walked Liked Songs gains the entry on a like (absent already means
/// "not liked", so an unlike there changes nothing). Returns whether anything
/// changed.
pub fn apply_liked_write(entries: &mut Vec<MembershipEntry>, uris: &[String], saved: bool) -> bool {
    let has_tracks = uris.iter().any(|uri| uri.starts_with("spotify:track:"));
    if !has_tracks {
        return false;
    }
    let liked = match entries.iter_mut().position(|entry| entry.id == LIKED_MEMBERSHIP_ID) {
        Some(index) => &mut entries[index],
        None if saved => {
            entries.push(MembershipEntry {
                id: LIKED_MEMBERSHIP_ID.to_owned(),
                revision: String::new(),
                uris: Arc::new(HashSet::new()),
            });
            entries.last_mut().expect("just pushed")
        }
        None => return false,
    };
    let needs_change = uris
        .iter()
        .filter(|uri| uri.starts_with("spotify:track:"))
        .any(|uri| saved != liked.uris.contains(uri.as_str()));
    if !needs_change {
        return false;
    }
    let set = Arc::make_mut(&mut liked.uris);
    let mut changed = false;
    for uri in uris.iter().filter(|uri| uri.starts_with("spotify:track:")) {
        changed |= if saved { set.insert(uri.clone()) } else { set.remove(uri) };
    }
    changed
}

pub fn remove_membership(entries: &mut Vec<MembershipEntry>, id: &str) -> bool {
    let before = entries.len();
    entries.retain(|existing| existing.id != id);
    entries.len() != before
}

/// Whether a library playlist counts for the saved mark. Deliberately strict:
/// only containers the user created themselves qualify — followed playlists
/// are someone else's curation, and editorial (Made For You, The DJ) rows are
/// Spotify's, so none of them belong in either the index or the hover list.
pub fn playlist_qualifies(playlist: &Playlist, me_id: &str) -> bool {
    !me_id.is_empty() && playlist.owner_id == me_id
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Combines cached tracks with the library playlist metadata into the full
/// detail payload the UI renders.
pub fn playlist_detail_from_cache(state: &AppState, entry: PlaylistTracksEntry) -> PlaylistDetail {
    let meta = state
        .playlists
        .iter()
        .find(|playlist| playlist.id == entry.id);
    let mut playlist = meta.cloned().unwrap_or_else(|| Playlist {
        id: entry.id.clone(),
        uri: format!("spotify:playlist:{}", entry.id),
        ..Playlist::default()
    });
    playlist.description = sanitize_playlist_description(&playlist.description);
    playlist.tracks_total = entry.tracks.len() as u32;
    playlist.snapshot_id = entry.revision;
    playlist.cover_urls = cover_urls_from_tracks(&entry.tracks);
    PlaylistDetail {
        playlist,
        tracks: entry.tracks,
        rows_complete: entry.rows_complete,
        excluded_track_ids: entry.excluded_track_ids,
        tracks_key: entry.tracks_key,
    }
}

/// Upserts a playlist into the library list without overwriting local timestamps or metadata with empty incoming values.
pub fn upsert_playlist(playlists: &mut Vec<Playlist>, mut playlist: Playlist) -> bool {
    playlist.description = sanitize_playlist_description(&playlist.description);
    if let Some(existing) = playlists.iter_mut().find(|entry| entry.id == playlist.id) {
        playlist.last_played = playlist.last_played.or(existing.last_played);
        playlist.last_activity = playlist.last_activity.or(existing.last_activity);
        if playlist.description.is_empty() {
            playlist.description = sanitize_playlist_description(&existing.description);
        }
        if playlist.cover_url.is_empty() {
            playlist.cover_url = existing.cover_url.clone();
        }
        if *existing == playlist { return false; }
        *existing = playlist;
    } else {
        playlists.push(playlist);
    }
    true
}

/// Reports whether a playlist belongs to the rootlist-backed library.
pub fn is_followed_playlist(playlists: &[Playlist], id: &str) -> bool {
    playlists.iter().any(|playlist| playlist.id == id)
}

/// Preserves sparse display metadata and local activity timestamps across rootlist refreshes.
pub fn carry_local_fields(previous: &[Playlist], fresh: &mut [Playlist]) {
    let by_id: std::collections::HashMap<&str, &Playlist> =
        previous.iter().map(|playlist| (playlist.id.as_str(), playlist)).collect();
    for playlist in fresh.iter_mut() {
        playlist.description = sanitize_playlist_description(&playlist.description);
        if let Some(old) = by_id.get(playlist.id.as_str()) {
            if playlist.name.is_empty() {
                playlist.name = old.name.clone();
            }
            if playlist.cover_url.is_empty() {
                playlist.cover_url = old.cover_url.clone();
            }
            if playlist.cover_urls.is_empty() { playlist.cover_urls = old.cover_urls.clone(); }
            playlist.last_played = old.last_played;
            playlist.last_activity = old.last_activity;
            if playlist.description.is_empty() {
                playlist.description = sanitize_playlist_description(&old.description);
            }
        }
    }
}

/// Sorts the library most-recently-used first.
///
/// Playlists with no local activity keep their rootlist order behind the
/// active ones: the sort is stable and their key is the minimum. This is the
/// order consumed by both the sidebar and Home's remaining-library grid.
pub fn order_by_last_activity(playlists: &mut [Playlist]) {
    playlists.sort_by_key(|playlist| std::cmp::Reverse(playlist.last_activity.unwrap_or(i64::MIN)));
}

/// Inserts a newly created playlist with `last_activity = at` via [`upsert_playlist`] and re-orders.
pub fn insert_created_playlist(
    playlists: &mut Vec<Playlist>,
    mut playlist: Playlist,
    at: i64,
) -> Playlist {
    // Stamped before the upsert, not after: `upsert_playlist` folds the
    // incoming activity with `.or(existing)`, so ours is already the winner
    // and the created row does not inherit a staler stamp.
    playlist.last_activity = Some(at);
    let id = playlist.id.clone();
    upsert_playlist(playlists, playlist);
    order_by_last_activity(playlists);
    playlists
        .iter()
        .find(|entry| entry.id == id)
        .cloned()
        .unwrap_or_default()
}

/// Stamps `id` as used in the library at `at` and re-sorts the list.
///
/// This is used for a successful add-to-playlist. It deliberately does not
/// touch `last_played`, so a library edit cannot create a fake listening-
/// history entry on Home.
pub fn touch_playlist_activity(playlists: &mut Vec<Playlist>, id: &str, at: i64) -> bool {
    let Some(playlist) = playlists.iter_mut().find(|entry| entry.id == id) else {
        return false;
    };
    playlist.last_activity = Some(at);
    order_by_last_activity(playlists);
    true
}

/// Stamps `id` as played from at `at`, updating both local recency fields.
///
/// Deliberately not driven by opening a playlist: browsing one is not using
/// it. Which playlist a play came from is also not derivable from a track URI —
/// the same track sits in many playlists — which is why the caller passes the
/// id explicitly.
pub fn touch_playlist_played(playlists: &mut Vec<Playlist>, id: &str, at: i64) -> bool {
    let Some(playlist) = playlists.iter_mut().find(|entry| entry.id == id) else {
        return false;
    };
    playlist.last_played = Some(at);
    playlist.last_activity = Some(at);
    order_by_last_activity(playlists);
    true
}

// ---------------------------------------------------------------------------
// Cache sizes
// ---------------------------------------------------------------------------

/// How long a computed [`CacheStats`] stays fresh. Reopening Settings inside
/// this window reuses the numbers instead of re-walking the caches; a minute
/// is far shorter than it takes a user to notice a size change, and the walk
/// only ever runs off the UI thread anyway.
pub const CACHE_STATS_TTL_SECS: i64 = 60;

/// Bookkeeping entries that sit in a cache directory without being cached
/// content. `cache-version` is the audio cache's layout marker (written by
/// the engine's `version_audio_cache`); counting it would report one song too
/// many for an empty cache. `keys` holds a 16-byte audio key per song file
/// librespot-audio has seen; counting those would roughly double the figure.
const CACHE_NON_CONTENT: &[&str] = &["cache-version", "keys"];

/// Walks one cache directory and totals the files it holds.
///
/// Recursive because librespot shards its audio cache by the first byte of the
/// file id (`audio/ab/cdef…`), while the cover cache is flat. Unreadable
/// entries are skipped rather than failing the whole figure — a stat is not
/// worth an error dialog — and directory symlinks are never followed, so a
/// junction inside the cache cannot send this into a loop.
pub fn directory_usage(root: &Path) -> CacheUsage {
    let mut usage = CacheUsage::default();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            if CACHE_NON_CONTENT
                .iter()
                .any(|skipped| name.eq_ignore_ascii_case(skipped))
            {
                continue;
            }
            if kind.is_dir() {
                pending.push(entry.path());
                continue;
            }
            if let Ok(metadata) = entry.metadata() {
                usage.files += 1;
                usage.bytes += metadata.len();
            }
        }
    }
    usage
}

/// App-owned directory holding the managed Spotify Soloist binary, session data, and cache.
pub fn soloist_dir() -> PathBuf {
    data_dir().join("soloist")
}

/// Sizes of both on-disk caches. Blocking filesystem work: call it from a
/// blocking task, never on the UI thread (see `commands::get_cache_stats`).
pub fn compute_cache_stats() -> CacheStats {
    let builtin_audio = directory_usage(&engine_state_dir().join("audio"));
    let soloist_cache = directory_usage(&soloist_dir().join("cache"));
    let soloist_storage = directory_usage(&soloist_dir().join("data").join("cache").join("Storage"));
    CacheStats {
        audio: CacheUsage {
            files: builtin_audio
                .files
                .saturating_add(soloist_cache.files)
                .saturating_add(soloist_storage.files),
            bytes: builtin_audio
                .bytes
                .saturating_add(soloist_cache.bytes)
                .saturating_add(soloist_storage.bytes),
        },
        covers: directory_usage(&data_dir().join("covers")),
    }
}

/// Removes cached content below one exact app-owned directory while retaining
/// named bookkeeping files such as the audio cache's layout marker.
///
/// Callers resolve the root (`engine/audio` or `covers`) before entering this
/// helper; no user input becomes a path. A partial clear is reported instead
/// of pretending success when Windows still has a file open.
pub fn clear_cache_directory(root: &Path, keep: &[&str]) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|error| {
        format!(
            "could not create cache directory {}: {error}",
            root.display()
        )
    })?;
    let entries = std::fs::read_dir(root)
        .map_err(|error| format!("could not read cache directory {}: {error}", root.display()))?;
    let mut failures = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if keep.iter().any(|kept| name.eq_ignore_ascii_case(kept)) {
            continue;
        }
        let path = entry.path();
        let result = match entry.file_type() {
            Ok(kind) if kind.is_dir() && !kind.is_symlink() => std::fs::remove_dir_all(&path),
            _ => std::fs::remove_file(&path),
        };
        if let Err(error) = result {
            failures.push(format!("{}: {error}", path.display()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "could not remove {} cache item(s): {}",
            failures.len(),
            failures.join("; ")
        ))
    }
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn persistent() -> bool {
    !crate::presentation::active()
}

fn write_json_cache<T: Serialize + ?Sized>(path: PathBuf, value: &T) {
    if let Err(error) = write_json_atomic(path.clone(), value, false) {
        eprintln!("Spotifine: could not write cache {}: {error}", path.display());
    }
}

static NEXT_JSON_TEMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn write_json_atomic<T: Serialize + ?Sized>(
    path: PathBuf,
    value: &T,
    durable: bool,
) -> Result<(), String> {
    if !persistent() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
        }
    }
    let seq = NEXT_JSON_TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp = path.with_file_name(format!("{name}.{}.{seq}.tmp", std::process::id()));
    let result = (|| {
        let file = std::fs::File::create(&temp)
            .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
        let mut writer = std::io::BufWriter::with_capacity(64 * 1024, file);
        serde_json::to_writer(&mut writer, value)
            .map_err(|error| format!("could not serialize {}: {error}", path.display()))?;
        let file = writer
            .into_inner()
            .map_err(|error| format!("could not replace {}: {}", path.display(), error.error()))?;
        if durable {
            file.sync_all()
                .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
        }
        drop(file);
        renderer_engine::atomic::replace_file_atomically(&temp, &path, durable)
            .map_err(|error| format!("could not replace {}: {error}", path.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn test_transport() -> TransportFields {
        TransportFields {
            current_index: Some(0),
            position_ms: 30_000,
            volume: 50,
            shuffle: false,
            repeat: "off".to_owned(),
            track_speed: 1.0,
            episode_speed: 1.0,
            queue_navigation: None,
        }
    }

    #[test]
    fn authenticated_library_namespaces_preserve_offline_history_without_cross_account_data() {
        let root = std::env::temp_dir().join(format!("renderer-account-cache-{}-{}", std::process::id(), now_secs()));
        let mut first = AppState::new(root.clone());
        assert!(first.select_library_account("account-a"));
        let a_dir = first.library_dir();
        let mut shared = playlist("shared");
        shared.last_played = Some(123);
        shared.last_activity = Some(456);
        first.playlists.push(shared);
        first.playlist_tree.push(LibraryNodeDetail::Playlist { id: "shared".into() });
        let cache = PlaylistListCache { version: 1, fetched_at: Some(100), me_id: first.me_id.clone(),
            playlists: first.playlists.clone(), playlist_tree: first.playlist_tree.clone() };
        save_playlist_list(&a_dir, &cache);
        let entry = PlaylistTracksEntry { id: "shared".into(), fetched_at: Some(100),
            revision: "r".into(), tracks: vec![track("a")].into(), rows_complete: false, excluded_track_ids: Vec::new(), tracks_key: None };
        save_playlist_tracks_entry(&a_dir, &entry, &[entry.index_entry()], &[]);
        save_membership(&a_dir, &[membership(LIKED_MEMBERSHIP_ID, "", &["spotify:track:a"])]);

        let mut restarted = AppState::new(root.clone());
        assert!(restarted.playlists.is_empty(), "identity must be known before cache exposure");
        restarted.select_library_account("account-a");
        assert_eq!(restarted.playlists[0].last_played, Some(123));
        assert_eq!(restarted.tracks_index[0].id, "shared");
        assert_eq!(load_playlist_tracks_entry(&restarted.library_dir(), "shared").unwrap().tracks[0].id, "a");
        assert!(restarted.memberships[0].contains("spotify:track:a"));
        let generation = restarted.account_generation;
        restarted.fence_library_reads();
        assert!(restarted.check_account_generation(generation).is_err());
        assert_eq!(restarted.playlists[0].last_played, Some(123), "temporary disconnect retains offline data");
        assert!(!restarted.select_library_account("account-a"));

        restarted.select_library_account("account-b");
        assert_ne!(a_dir, restarted.library_dir());
        assert!(restarted.playlists.is_empty() && restarted.playlist_tree.is_empty());
        assert!(restarted.tracks_index.is_empty() && restarted.memberships.is_empty());
        let mut fresh_shared = vec![playlist("shared")];
        carry_local_fields(&restarted.playlists, &mut fresh_shared);
        assert_eq!(fresh_shared[0].last_played, None);
        restarted.select_library_account("");
        assert!(restarted.me_id.is_empty() && restarted.playlists.is_empty());
        restarted.select_library_account("account-a");
        assert_eq!(restarted.playlists[0].last_activity, Some(456));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unchanged_sparse_detail_preserves_local_fields_without_a_durable_change() {
        let mut initial = playlist("p");
        initial.description = "description".into();
        initial.cover_url = "cover".into();
        initial.last_played = Some(123);
        initial.last_activity = Some(456);
        let mut rows = vec![initial.clone()];
        assert!(!upsert_playlist(&mut rows, playlist("p")));
        assert_eq!(rows[0], initial);
        let mut renamed = playlist("p");
        renamed.name = "new name".into();
        assert!(upsert_playlist(&mut rows, renamed));
        assert_eq!(rows[0].last_played, Some(123));
        assert_eq!(rows[0].name, "new name");
    }

    #[test]
    fn sparse_rootlist_keeps_display_metadata_without_claiming_old_revision_is_current() {
        let old = Playlist { snapshot_id: "before".into(), cover_urls: vec!["old-cover".into()],
            ..playlist("p") };
        let mut fresh = vec![Playlist { snapshot_id: "after".into(), ..playlist("p") }];
        carry_local_fields(&[old.clone()], &mut fresh);
        assert_eq!(fresh[0].snapshot_id, "after");
        let mut sparse = vec![playlist("p")];
        carry_local_fields(&[old], &mut sparse);
        assert!(sparse[0].snapshot_id.is_empty());
        assert_eq!(sparse[0].cover_urls, ["old-cover"]);
    }

    #[test]
    fn landed_likes_and_unlikes_fence_older_full_collection_reads() {
        let mut state = AppState::new(PathBuf::new());
        let a = "spotify:track:a".to_owned();
        let b = "spotify:track:b".to_owned();
        let now = Instant::now();
        state.commit_liked_read(0, HashSet::from([a.clone()]), now);
        let read_generation = state.liked_generation;
        assert!(state.record_liked_write(&[a.clone()], false));
        assert!(state.record_liked_write(&[b.clone()], true));
        state.liked_walk_wanted = true;
        assert_eq!(state.commit_liked_read(read_generation, HashSet::from([a]), now), None);
        assert!(state.membership_refresh_queued);
        assert!(state.liked_walk_wanted, "an overtaken walk is still owed");
        assert_eq!(*state.memberships[0].uris, HashSet::from([b.clone()]));
        assert_eq!(state.commit_liked_read(state.liked_generation, HashSet::from([b.clone()]), now), Some(false));
        assert!(!state.liked_walk_wanted);
        assert_eq!(*state.memberships[0].uris, HashSet::from([b]));
    }

    #[test]
    fn sessions_coming_up_in_a_cluster_share_one_liked_walk_per_account() {
        let root = std::env::temp_dir().join(format!("spotifine-liked-walk-{}-{}", std::process::id(), now_secs()));
        let mut state = AppState::new(root.clone());
        let start = Instant::now();
        assert!(!state.liked_walk_wanted, "nothing asks for a walk but a session");
        assert!(state.request_liked_walk(start), "the first session walks");
        assert_eq!(state.commit_liked_read(state.liked_generation, HashSet::new(), start), Some(true));
        assert!(!state.liked_walk_wanted);
        // A reconnect, a respawn, a resume: all inside the interval.
        assert!(!state.request_liked_walk(start + Duration::from_secs(5)));
        assert!(!state.request_liked_walk(start + LIKED_WALK_MIN_INTERVAL - Duration::from_secs(1)));
        assert!(!state.liked_walk_wanted);
        assert!(state.request_liked_walk(start + LIKED_WALK_MIN_INTERVAL));
        // A failed or overtaken walk never counts as one that landed.
        let mut failed = AppState::new(PathBuf::new());
        assert!(failed.request_liked_walk(start));
        assert!(failed.request_liked_walk(start + Duration::from_secs(5)));
        // Another account has its own collection and its own interval.
        state.liked_walk_wanted = false;
        state.commit_liked_read(state.liked_generation, HashSet::new(), start + LIKED_WALK_MIN_INTERVAL);
        state.select_library_account("someone-else");
        assert!(state.request_liked_walk(start + LIKED_WALK_MIN_INTERVAL + Duration::from_secs(1)));
        let _ = std::fs::remove_dir_all(root);
    }

    fn library_fixture(root: &Path, account: &str, playlist_id: &str) {
        let mut state = AppState::new(root.to_path_buf());
        state.me_id = account.into();
        let dir = state.library_dir();
        save_playlist_list(&dir, &PlaylistListCache { version: 1, fetched_at: Some(10), me_id: account.into(),
            playlists: vec![playlist(playlist_id)], playlist_tree: vec![LibraryNodeDetail::Playlist { id: playlist_id.into() }] });
        let entry = PlaylistTracksEntry { id: playlist_id.into(), fetched_at: Some(10),
            revision: "r".into(), tracks: vec![track(playlist_id)].into(), rows_complete: false, excluded_track_ids: Vec::new(), tracks_key: None };
        save_playlist_tracks_entry(&dir, &entry, &[entry.index_entry()], &[]);
        save_membership(&dir, &[membership(LIKED_MEMBERSHIP_ID, "", &["spotify:track:liked"])]);
    }

    fn state_line(auth_state: &str, username: &str) -> PlaybackState {
        PlaybackState { auth_state: auth_state.into(), username: username.into(), ..PlaybackState::default() }
    }

    /// Every file under `root` with its bytes, to compare before and after.
    fn stored_files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() { pending.push(path); } else { files.push((path.clone(), std::fs::read(&path).unwrap())); }
            }
        }
        files.sort();
        files
    }

    /// Starts the app the way `run` does, with the later disk load finished.
    fn cold_start(state: &mut AppState) -> bool {
        let Some((account, generation, dir, _)) = state.select_last_account_list_only() else { return false };
        state.finish_last_account(&account, generation, load_membership(&dir), load_tracks_index(&dir));
        true
    }

    #[test]
    fn a_presentation_run_neither_shows_nor_changes_the_accounts_stored_state() {
        use crate::presentation::{tests::Installed, Item};
        let root = std::env::temp_dir().join(format!("spotifine-presentation-{}-{}", std::process::id(), now_secs()));
        library_fixture(&root, "owner", "owners-mix");
        remember_last_account(&root, "owner").unwrap();
        let queue = |id: &str| PlaybackSnapshot {
            version: PLAYBACK_STATE_VERSION,
            queue: Arc::from([Track { duration_ms: 240_000, ..track(id) }]),
            transport: TransportFields { position_ms: 0, ..test_transport() },
        };
        save_playback_snapshot_to(&root, &queue("last-listened")).unwrap();
        let before = stored_files(&root);

        let presenting = Installed::new("Alex Rivera", vec![Item::Playlist("configured".into())]);
        let mut state = AppState::new(root.clone());
        assert!(!cold_start(&mut state), "no stored library is shown, not even at first paint");
        assert!(state.playlists.is_empty() && state.me_id.is_empty());
        assert!(load_playback_snapshot_from(&root).is_some(), "the queue is still on disk");
        assert!(state.select_library_account("owner"));
        assert!(state.playlists.is_empty(), "the account's library is not loaded");
        assert!(state.playlist_tree.is_empty() && state.tracks_index.is_empty() && state.memberships.is_empty());

        // Everything an ordinary run would write as the configured library is
        // opened, played and refreshed.
        let configured = playlist("configured");
        state.playlists = vec![configured.clone()];
        let dir = state.library_dir();
        save_playlist_list(&dir, &PlaylistListCache { version: 1, fetched_at: Some(20), me_id: "owner".into(),
            playlists: vec![configured], playlist_tree: vec![LibraryNodeDetail::Playlist { id: "configured".into() }] });
        let entry = PlaylistTracksEntry { id: "configured".into(), fetched_at: Some(20), revision: "r".into(),
            tracks: vec![track("configured")].into(), rows_complete: true, excluded_track_ids: Vec::new(), tracks_key: None };
        save_playlist_tracks_entry(&dir, &entry, &[entry.index_entry()], &[]);
        remove_playlist_tracks_files(&dir, &["owners-mix".into()], &[]);
        save_membership(&dir, &[membership("configured", "r", &["spotify:track:configured"])]);
        remember_last_account(&root, "someone-else").unwrap();
        remember_last_account(&root, "").unwrap();
        save_playback_snapshot_to(&root, &queue("presented")).unwrap();
        save_transport_snapshot_to(
            &root,
            &TransportSnapshot::from_snapshot(&queue("presented"), 7),
            true,
        )
        .unwrap();
        let saved = AppSettings { playback_backend: "soloist".into(), ..AppSettings::default() };
        let held = effective(saved.clone());
        assert!(!held.spotify_listening_enabled && !held.devices_enabled, "listening reports and devices are held off");
        assert_eq!(held.playback_backend, "builtin");
        assert_eq!(stored_files(&root), before, "not one stored byte changed");

        // The same write in an ordinary run does land: the comparison above
        // could have seen one.
        drop(presenting);
        let restored = effective(saved);
        assert!(restored.spotify_listening_enabled);
        if crate::soloist::platform_build().is_some() {
            assert_eq!(restored.playback_backend, "soloist");
        }
        remember_last_account(&root, "someone-else").unwrap();
        assert_ne!(stored_files(&root), before);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_cold_start_shows_the_last_signed_in_library_at_once_and_offline_it_stays() {
        let root = std::env::temp_dir().join(format!("spotifine-cold-start-{}-{}", std::process::id(), now_secs()));
        library_fixture(&root, "account-a", "a-mix");
        assert!(!cold_start(&mut AppState::new(root.clone())), "nobody has signed in here yet");
        remember_last_account(&root, "account-a").unwrap();

        let mut state = AppState::new(root.clone());
        assert!(cold_start(&mut state));
        assert_eq!(state.me_id, "account-a");
        assert!(state.library_visible(), "shown before the engine says a word");
        assert!(!state.library_fresh, "a disk snapshot is never the fresh rootlist");
        assert_eq!(state.playlists[0].id, "a-mix");
        assert_eq!(state.tracks_index[0].id, "a-mix");
        assert_eq!(load_playlist_tracks_entry(&state.library_dir(), "a-mix").unwrap().tracks[0].id, "a-mix");
        assert!(state.memberships[0].contains("spotify:track:liked"), "saved marks work offline too");
        assert_eq!((state.playback.auth_state.as_str(), state.playback.username.as_str()), ("authenticating", "account-a"));

        // Offline: the engine authenticates for ever, with no username and an error.
        let mut offline = PlaybackState { error: "Spotify is unreachable".into(), ..state_line("authenticating", "") };
        state.present_account(&mut offline);
        state.playback = offline;
        assert_eq!(state.playback.username, "account-a");
        assert!(state.library_visible());
        assert_eq!(state.playlists.len(), 1);

        // The same account comes up: the selection is kept, nothing reloads.
        let mut ready = state_line("ready", "account-a");
        state.present_account(&mut ready);
        assert!(!state.select_library_account(&ready.username));
        state.playback = ready;
        assert!(state.library_visible());
        assert_eq!(state.playlists[0].id, "a-mix");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_different_account_at_ready_switches_namespaces_and_never_shows_the_previous_one() {
        let root = std::env::temp_dir().join(format!("spotifine-account-switch-{}-{}", std::process::id(), now_secs()));
        library_fixture(&root, "account-a", "a-mix");
        library_fixture(&root, "account-b", "b-mix");
        remember_last_account(&root, "account-a").unwrap();
        let mut state = AppState::new(root.clone());
        // A library that finishes loading after the account changed is dropped.
        let (account, generation, dir, _) = state.select_last_account_list_only().unwrap();
        assert_eq!(state.playlists[0].id, "a-mix");

        // B is signed in. The namespace switches before B's state is published,
        // and while A's identity is still the published one nothing is shown.
        assert!(state.select_library_account("account-b"));
        assert_eq!(state.playlists[0].id, "b-mix");
        state.finish_last_account(&account, generation, load_membership(&dir), load_tracks_index(&dir));
        assert_eq!(state.tracks_index[0].id, "b-mix");
        assert_eq!(load_playlist_tracks_entry(&state.library_dir(), "b-mix").unwrap().tracks[0].id, "b-mix");
        assert!(!state.library_visible(), "B's rows never pair with A's identity");
        let mut ready = state_line("ready", "account-b");
        state.present_account(&mut ready);
        state.playback = ready;
        assert!(state.library_visible());
        assert!(state.playlists.iter().all(|playlist| playlist.id != "a-mix"));
        remember_last_account(&root, "account-b").unwrap();
        // B reconnecting is presented as B, never as the account before it.
        let mut reconnecting = state_line("authenticating", "");
        state.present_account(&mut reconnecting);
        assert_eq!(reconnecting.username, "account-b");

        let mut restarted = AppState::new(root.clone());
        cold_start(&mut restarted);
        assert_eq!(restarted.me_id, "account-b", "the next cold start opens the last account");
        assert_eq!(restarted.playlists[0].id, "b-mix");

        // Signing out forgets the account: the next start shows no library.
        let mut logged_out = state_line("needs_login", "");
        restarted.present_account(&mut logged_out);
        assert!(logged_out.username.is_empty(), "a logged-out state never borrows an identity");
        restarted.select_library_account("");
        remember_last_account(&root, "").unwrap();
        remember_last_account(&root, "").unwrap();
        let mut after_logout = AppState::new(root.clone());
        assert!(!cold_start(&mut after_logout));
        assert!(!after_logout.library_visible() && after_logout.playlists.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn folder_tree_survives_cache_replacement_and_deleted_playlists_stay_deleted() {
        let dir = std::env::temp_dir().join(format!("renderer-tree-{}-{}", std::process::id(), now_secs()));
        std::fs::create_dir_all(&dir).unwrap();
        let folder = |children| LibraryNodeDetail::Folder { id: "folder".into(), name: "Music".into(), children, last_activity: None };
        let node = |id: &str| LibraryNodeDetail::Playlist { id: id.into() };
        let first = PlaylistListCache { version: 1, fetched_at: Some(1), me_id: "me".into(),
            playlists: vec![playlist("a"), playlist("b")], playlist_tree: vec![folder(vec![node("a"), node("b")])] };
        save_playlist_list(&dir, &first);
        assert_eq!(load_playlist_list(&dir).unwrap().playlist_tree, first.playlist_tree);
        let refreshed = PlaylistListCache { version: 1, fetched_at: Some(2), me_id: "me".into(),
            playlists: vec![playlist("b")], playlist_tree: vec![folder(vec![node("b")])] };
        save_playlist_list(&dir, &refreshed);
        let loaded = load_playlist_list(&dir).unwrap();
        assert_eq!(loaded.playlists, refreshed.playlists);
        assert_eq!(loaded.playlist_tree, refreshed.playlist_tree);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn app_settings_missing_startup_fields_use_safe_defaults() {
        let settings: AppSettings =
            serde_json::from_str(r#"{"audio_cache_limit_mb":2048}"#).unwrap();
        assert_eq!(settings.audio_cache_limit_mb, 2048);
        assert!(!settings.launch_at_login);
        assert!(!settings.start_minimized);
        assert!(!settings.minimize_to_tray);
    }

    fn membership(id: &str, revision: &str, uris: &[&str]) -> MembershipEntry {
        MembershipEntry {
            id: id.to_owned(),
            revision: revision.to_owned(),
            uris: Arc::new(uris.iter().map(|uri| uri.to_string()).collect()),
        }
    }

    #[test]
    fn membership_upsert_reports_changes_and_skips_identical_writes() {
        let mut entries = Vec::new();
        assert!(upsert_membership(
            &mut entries,
            membership(
                "p1",
                "rev1",
                &["spotify:track:a", "spotify:track:a", "spotify:track:b"]
            ),
        ));
        // Same id, same content: no change to report.
        assert!(!upsert_membership(
            &mut entries,
            membership("p1", "rev1", &["spotify:track:b", "spotify:track:a"]),
        ));
        assert!(upsert_membership(
            &mut entries,
            membership("p1", "rev2", &["spotify:track:b"]),
        ));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].revision, "rev2");
        assert!(entries[0].contains("spotify:track:b"));
        assert!(!entries[0].contains("spotify:track:a"));
    }

    #[test]
    fn liked_writes_update_the_index_and_ignore_non_tracks() {
        let mut entries = vec![membership("p1", "rev1", &["spotify:track:a"])];
        // Unliking with no Liked Songs entry: nothing to change.
        assert!(!apply_liked_write(&mut entries, &["spotify:track:a".into()], false));
        assert!(apply_liked_write(&mut entries, &["spotify:track:b".into(), "spotify:artist:x".into()], true));
        let liked = entries.iter().find(|entry| entry.id == LIKED_MEMBERSHIP_ID).unwrap();
        assert!(liked.contains("spotify:track:b"));
        assert!(!liked.contains("spotify:artist:x"));
        // The same like again is not a change; an unlike is.
        assert!(!apply_liked_write(&mut entries, &["spotify:track:b".into()], true));
        assert!(apply_liked_write(&mut entries, &["spotify:track:b".into()], false));
        let liked = entries.iter().find(|entry| entry.id == LIKED_MEMBERSHIP_ID).unwrap();
        assert!(!liked.contains("spotify:track:b"));
        // Playlist entries are never touched.
        assert!(entries.iter().find(|entry| entry.id == "p1").unwrap().contains("spotify:track:a"));
    }

    #[test]
    fn membership_round_trips_through_the_disk_format() {
        let dir = std::env::temp_dir().join(format!("renderer-membership-{}", now_secs()));
        std::fs::create_dir_all(&dir).unwrap();
        let entries = vec![
            membership("p1", "rev1", &["spotify:track:a", "spotify:track:b"]),
            membership(LIKED_MEMBERSHIP_ID, "", &["spotify:track:c"]),
        ];
        save_membership(&dir, &entries);
        let loaded = load_membership(&dir);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, "p1");
        assert_eq!(loaded[0].revision, "rev1");
        assert_eq!(loaded[0].uris.len(), 2);
        assert!(loaded[1].contains("spotify:track:c"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_owned_playlists_qualify_for_the_saved_mark() {
        let mut mine = Playlist::default();
        mine.owner_id = "user-1".into();
        assert!(playlist_qualifies(&mine, "user-1"));
        assert!(
            !playlist_qualifies(&mine, ""),
            "no identity yet means nothing qualifies"
        );

        let mut followed = Playlist::default();
        followed.owner_id = "someone-else".into();
        assert!(!playlist_qualifies(&followed, "user-1"));
    }

    fn track(id: &str) -> Track {
        Track {
            id: id.to_owned(),
            uri: format!("spotify:track:{id}"),
            ..Track::default()
        }
    }

    #[test]
    fn playback_snapshot_round_trips_and_replaces_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-playback-state-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let mut snapshot = PlaybackSnapshot {
            version: PLAYBACK_STATE_VERSION,
            queue: Arc::from([Track {
                id: "0123456789ABCDEFGHIJKL".to_owned(),
                uri: "spotify:track:0123456789ABCDEFGHIJKL".to_owned(),
                duration_ms: 240_000,
                ..Track::default()
            }]),
            transport: TransportFields {
                current_index: Some(0),
                position_ms: 42_000,
                volume: 37,
                shuffle: true,
                repeat: "context".to_owned(),
                track_speed: 1.25,
                episode_speed: 1.5,
                queue_navigation: None,
            },
        };
        save_playback_snapshot_to(&dir, &snapshot).unwrap();
        assert_eq!(load_playback_snapshot_from(&dir), Some(snapshot.clone()));

        snapshot.transport.position_ms = 84_000;
        save_playback_snapshot_to(&dir, &snapshot).unwrap();
        assert_eq!(load_playback_snapshot_from(&dir), Some(snapshot));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mixed_episode_queue_restores_each_kinds_speed() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-episode-playback-state-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let mut snapshot = PlaybackSnapshot {
            version: PLAYBACK_STATE_VERSION,
            queue: Arc::from([
                Track { duration_ms: 240_000, ..track("music") },
                Track {
                    id: "episode".to_owned(),
                    uri: "spotify:episode:episode".to_owned(),
                    duration_ms: 1_800_000,
                    ..Track::default()
                },
            ]),
            transport: TransportFields {
                current_index: Some(1),
                position_ms: 42_000,
                volume: 37,
                shuffle: false,
                repeat: "off".to_owned(),
                track_speed: 1.0,
                episode_speed: 4.0,
                queue_navigation: None,
            },
        };
        save_playback_snapshot_to(&dir, &snapshot).unwrap();
        let loaded = load_playback_snapshot_from(&dir).expect("the snapshot restores");
        assert_eq!((loaded.transport.track_speed, loaded.transport.episode_speed), (1.0, 4.0));
        assert_eq!(loaded, snapshot);
        for speed in [0.5, 1.0, 3.0, 4.0] {
            snapshot.transport.track_speed = speed;
            snapshot.transport.episode_speed = speed;
            assert!(snapshot.is_valid(), "valid speed {speed} must restore");
        }
        for speed in [0.49, 4.01, f32::NAN, f32::INFINITY] {
            snapshot.transport.track_speed = speed;
            snapshot.transport.episode_speed = 1.0;
            assert!(!snapshot.is_valid(), "invalid song speed {speed} must be rejected");
            snapshot.transport.track_speed = 1.0;
            snapshot.transport.episode_speed = speed;
            assert!(!snapshot.is_valid(), "invalid episode speed {speed} must be rejected");
        }
        snapshot.transport.episode_speed = 1.0;
        Arc::make_mut(&mut snapshot.queue)[1].uri = "spotify:show:show".to_owned();
        assert!(!snapshot.is_valid(), "a show is not a playable queue item");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn stamp_modified(path: &Path, when: SystemTime) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    #[test]
    fn transport_sidecar_refines_playhead_and_scalars_when_not_older_and_matching_queue() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-transport-state-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let snapshot = PlaybackSnapshot {
            version: PLAYBACK_STATE_VERSION,
            queue: Arc::from([
                Track { duration_ms: 240_000, ..track("a") },
                Track { duration_ms: 180_000, ..track("b") },
            ]),
            transport: test_transport(),
        };
        save_playback_snapshot_to(&dir, &snapshot).unwrap();
        assert_eq!(load_playback_snapshot_from(&dir), Some(snapshot.clone()));

        let updated_fields = TransportFields {
            current_index: Some(1),
            position_ms: 12_000,
            volume: 37,
            shuffle: true,
            repeat: "context".to_owned(),
            track_speed: 1.25,
            episode_speed: 1.5,
            queue_navigation: Some(serde_json::from_value(serde_json::json!({
                "kind": "generic", "shuffle_pool": [0], "history": []
            })).unwrap()),
        };
        let updated = TransportSnapshot {
            version: PLAYBACK_TRANSPORT_VERSION,
            queue_identity: snapshot.queue_identity(),
            transport: updated_fields.clone(),
        };
        save_transport_snapshot_to(&dir, &updated, false).unwrap();
        let expected_updated = PlaybackSnapshot {
            transport: updated_fields.clone(),
            ..snapshot.clone()
        };
        assert_eq!(load_playback_snapshot_from(&dir), Some(expected_updated.clone()));

        let older = std::fs::metadata(playback_state_path(&dir))
            .unwrap()
            .modified()
            .unwrap()
            - std::time::Duration::from_secs(60);
        stamp_modified(&playback_transport_path(&dir), older);
        assert_eq!(load_playback_snapshot_from(&dir), Some(snapshot.clone()));

        let together = std::fs::metadata(playback_state_path(&dir))
            .unwrap()
            .modified()
            .unwrap();
        stamp_modified(&playback_transport_path(&dir), together);
        assert_eq!(load_playback_snapshot_from(&dir), Some(expected_updated));

        save_transport_snapshot_to(
            &dir,
            &TransportSnapshot {
                transport: TransportFields { current_index: Some(7), position_ms: 1_000, ..updated_fields.clone() },
                ..updated.clone()
            },
            true,
        )
        .unwrap();
        assert_eq!(load_playback_snapshot_from(&dir), Some(snapshot.clone()));
        save_transport_snapshot_to(
            &dir,
            &TransportSnapshot {
                transport: TransportFields { current_index: Some(0), position_ms: 240_001, ..updated_fields },
                ..updated
            },
            true,
        )
        .unwrap();
        assert_eq!(load_playback_snapshot_from(&dir), Some(snapshot.clone()));

        let empty_dir = std::env::temp_dir().join(format!(
            "renderer-transport-empty-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let empty_transport = TransportSnapshot {
            version: PLAYBACK_TRANSPORT_VERSION,
            queue_identity: empty_queue_identity(),
            transport: TransportFields {
                current_index: None,
                position_ms: 0,
                volume: 28,
                shuffle: true,
                repeat: "track".to_owned(),
                track_speed: 1.1,
                episode_speed: 1.75,
                queue_navigation: None,
            },
        };
        save_transport_snapshot_to(&empty_dir, &empty_transport, true).unwrap();
        let restored_empty = load_playback_snapshot_from(&empty_dir).expect("empty-queue scalars restore");
        assert!(restored_empty.queue.is_empty());
        assert_eq!(restored_empty.transport, empty_transport.transport);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty_dir);
    }

    #[test]
    fn a_sidecar_from_another_queue_never_moves_this_snapshots_playhead() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-playhead-identity-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let first = PlaybackSnapshot {
            version: PLAYBACK_STATE_VERSION,
            queue: Arc::from([
                Track { duration_ms: 240_000, ..track("a") },
                Track { duration_ms: 180_000, ..track("b") },
            ]),
            transport: test_transport(),
        };
        save_playback_snapshot_to(&dir, &first).unwrap();
        let sidecar = TransportSnapshot {
            version: PLAYBACK_TRANSPORT_VERSION,
            queue_identity: first.queue_identity(),
            transport: TransportFields { current_index: Some(1), position_ms: 12_000, ..test_transport() },
        };
        save_transport_snapshot_to(&dir, &sidecar, true).unwrap();

        let second = PlaybackSnapshot {
            queue: Arc::from([
                Track { duration_ms: 200_000, ..track("c") },
                Track { duration_ms: 210_000, ..track("d") },
            ]),
            ..first.clone()
        };
        save_playback_snapshot_to(&dir, &second).unwrap();

        let together = std::fs::metadata(playback_state_path(&dir))
            .unwrap()
            .modified()
            .unwrap();
        stamp_modified(&playback_transport_path(&dir), together);
        assert_eq!(load_playback_snapshot_from(&dir), Some(second));

        save_playback_snapshot_to(&dir, &first).unwrap();
        let together = std::fs::metadata(playback_state_path(&dir))
            .unwrap()
            .modified()
            .unwrap();
        stamp_modified(&playback_transport_path(&dir), together);
        assert_eq!(
            load_playback_snapshot_from(&dir),
            Some(PlaybackSnapshot {
                transport: sidecar.transport,
                ..first.clone()
            })
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_queue_identity_survives_a_round_trip_and_ignores_the_playhead() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-playhead-token-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let snapshot = PlaybackSnapshot {
            version: PLAYBACK_STATE_VERSION,
            queue: Arc::from([
                Track { duration_ms: 240_000, ..track("a") },
                Track { duration_ms: 180_000, ..track("b") },
            ]),
            transport: test_transport(),
        };
        save_playback_snapshot_to(&dir, &snapshot).unwrap();
        let loaded = load_playback_snapshot_from(&dir).expect("snapshot reads back");
        assert_eq!(loaded.queue_identity(), snapshot.queue_identity());

        let mut moved = snapshot.clone();
        moved.transport.current_index = Some(1);
        moved.transport.position_ms = 90_000;
        assert_eq!(moved.queue_identity(), snapshot.queue_identity());

        let mut reordered = snapshot.clone();
        Arc::make_mut(&mut reordered.queue).swap(0, 1);
        assert_ne!(reordered.queue_identity(), snapshot.queue_identity());
        let mut shorter = snapshot.clone();
        shorter.queue = Arc::from(&snapshot.queue[..1]);
        shorter.transport.current_index = Some(0);
        assert_ne!(shorter.queue_identity(), snapshot.queue_identity());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_or_unknown_playback_snapshots_are_ignored() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-bad-playback-state-{}-{}",
            std::process::id(),
            now_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(playback_state_path(&dir), b"{not-json").unwrap();
        assert!(load_playback_snapshot_from(&dir).is_none());
        std::fs::write(
            playback_state_path(&dir),
            br#"{"version":99,"queue":[],"current_index":null,"position_ms":0,"volume":50,"shuffle":false,"repeat":"off"}"#,
        )
        .unwrap();
        assert!(load_playback_snapshot_from(&dir).is_none());
        std::fs::write(
            playback_state_path(&dir),
            br#"{"version":2,"queue":[{"id":"0123456789ABCDEFGHIJKL","uri":"spotify:track:0123456789ABCDEFGHIJKL","duration_ms":240000}],"current_index":0,"position_ms":42000,"volume":50,"shuffle":false,"repeat":"off","playback_speed":1.0}"#,
        )
        .unwrap();
        assert!(
            load_playback_snapshot_from(&dir).is_none(),
            "source-coordinate snapshots must not be restored as compiled positions"
        );
        std::fs::write(
            playback_state_path(&dir),
            br#"{"version":3,"queue":[{"id":"0123456789ABCDEFGHIJKL","uri":"spotify:track:0123456789ABCDEFGHIJKL","duration_ms":240000}],"current_index":0,"position_ms":42000,"volume":50,"shuffle":false,"repeat":"off","playback_speed":1.5}"#,
        )
        .unwrap();
        assert!(
            load_playback_snapshot_from(&dir).is_none(),
            "a single speed cannot say which kind of item it was for"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn track_with_cover(id: &str, cover_url: &str) -> Track {
        Track {
            cover_url: cover_url.to_owned(),
            ..track(id)
        }
    }

    fn playlist(id: &str) -> Playlist {
        Playlist {
            id: id.to_owned(),
            uri: format!("spotify:playlist:{id}"),
            ..Playlist::default()
        }
    }

    #[test]
    fn playlist_refresh_state_coalesces_same_id_but_allows_other_ids() {
        let mut state = AppState::new(PathBuf::new());
        let p1 = state.start_playlist_refresh("p1", RefreshCause::Reopen).unwrap();
        assert!(state.start_playlist_refresh("p1", RefreshCause::Edit).is_none());
        assert!(state.start_playlist_refresh("p1", RefreshCause::Edit).is_none());
        assert!(state.start_playlist_refresh("p1", RefreshCause::Reopen).is_none());
        let p2 = state.start_playlist_refresh("p2", RefreshCause::Reopen).unwrap();

        assert_eq!(state.finish_playlist_refresh("p1", p1), Some(true));
        assert!(state.start_playlist_refresh("p1", RefreshCause::Reopen).is_none(),
            "the queued pass retains ownership without launching another request");
        assert_eq!(state.finish_playlist_refresh("p1", p1), Some(false));
        let reopened = state.start_playlist_refresh("p1", RefreshCause::Reopen).unwrap();
        assert!(state.start_playlist_refresh("p1", RefreshCause::Reopen).is_none());
        assert_eq!(state.finish_playlist_refresh("p1", reopened), Some(false));
        assert_eq!(state.finish_playlist_refresh("p2", p2), Some(false));
    }

    #[test]
    fn obsolete_account_refresh_cannot_release_or_consume_the_new_accounts_pass() {
        let root = std::env::temp_dir().join(format!("renderer-refresh-account-{}", std::process::id()));
        let mut state = AppState::new(root.clone());
        state.select_library_account("account-a");
        let old = state.start_playlist_refresh("shared", RefreshCause::Reopen).unwrap();
        assert!(state.start_playlist_refresh("shared", RefreshCause::Edit).is_none());
        state.select_library_account("account-b");
        let current = state.start_playlist_refresh("shared", RefreshCause::Reopen).unwrap();
        assert!(state.start_playlist_refresh("shared", RefreshCause::Edit).is_none());
        assert_eq!(state.finish_playlist_refresh("shared", old), None);
        assert!(state.start_playlist_refresh("shared", RefreshCause::Reopen).is_none());
        assert_eq!(state.finish_playlist_refresh("shared", current), Some(true));
        assert_eq!(state.finish_playlist_refresh("shared", old), None);
        assert_eq!(state.finish_playlist_refresh("shared", current), Some(false));
        assert!(state.start_playlist_refresh("shared", RefreshCause::Reopen).is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_library_fence_reopens_without_inheriting_an_obsolete_edit_trigger() {
        let mut state = AppState::new(PathBuf::new());
        let old = state.start_playlist_refresh("p", RefreshCause::Reopen).unwrap();
        assert!(state.start_playlist_refresh("p", RefreshCause::Edit).is_none());
        state.library_generation = state.library_generation.wrapping_add(1);
        let current = state.start_playlist_refresh("p", RefreshCause::Reopen).unwrap();
        assert_eq!(state.finish_playlist_refresh("p", old), None);
        assert_eq!(state.finish_playlist_refresh("p", current), Some(false));
        assert!(state.start_playlist_refresh("p", RefreshCause::Reopen).is_some());
    }


    #[test]
    fn tracks_index_evicts_oldest_entries_and_prunes_per_playlist_files() {
        let dir = std::env::temp_dir().join(format!("renderer-tracks-lru-{}-{}", std::process::id(), now_secs()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut index = Vec::new();
        for id in 0..TRACKS_CACHE_MAX + 5 {
            let entry = PlaylistTracksEntry {
                id: format!("p{id}"),
                fetched_at: Some(id as i64),
                revision: String::new(),
                tracks: vec![track("t")].into(),
                rows_complete: false,
                excluded_track_ids: Vec::new(),
                tracks_key: None,
            };
            let evicted = upsert_tracks_index(&mut index, entry.index_entry());
            save_playlist_tracks_entry(&dir, &entry, &index, &evicted);
        }
        assert_eq!(index.len(), TRACKS_CACHE_MAX);
        assert_eq!(index[0].id, format!("p{}", TRACKS_CACHE_MAX + 4));
        assert_eq!(index.last().unwrap().id, "p5");
        assert!(!dir.join("tracks").join("p0.json").exists(), "evicted file is pruned");
        assert!(dir.join("tracks").join("p5.json").exists(), "retained file stays on disk");
        assert_eq!(load_tracks_index(&dir), index);
        assert!(!is_valid_playlist_id("../escape"));
        assert!(!is_valid_playlist_id("a/b"));
        assert!(!is_valid_playlist_id(""));
        assert!(is_valid_playlist_id("abc_123-XYZ"));
        assert!(load_playlist_tracks_entry(&dir, "../escape").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tracks_entry_content_eq_ignores_fetched_at_and_session_marks() {
        let entry = |revision: &str, track_id: &str, cached: bool| PlaylistTracksEntry {
            id: "p1".into(),
            fetched_at: Some(1),
            revision: revision.into(),
            tracks: vec![Track { cached, context: "playlist:p1".into(), ..track(track_id) }].into(),
            rows_complete: false,
            excluded_track_ids: Vec::new(),
            tracks_key: None,
        };
        let mut a = entry("rev1", "a", true);
        let mut b = entry("rev1", "a", false);
        b.fetched_at = Some(99);
        assert!(a.content_eq(&b));
        assert!(!a.content_eq(&entry("rev2", "a", false)));
        assert!(!a.content_eq(&entry("rev1", "b", false)));
        a.excluded_track_ids = vec!["a".into()];
        assert!(!a.content_eq(&b));
    }

    #[test]
    fn playlist_cache_completeness_is_explicit_and_replaced_with_the_rows() {
        let state = AppState::new(PathBuf::from("unused"));
        let legacy = serde_json::json!({
            "id": "p1", "fetched_at": 1, "revision": "rev",
            "tracks": [track("a"), track("a")], "tracks_key": "old-key"
        });
        let entry: PlaylistTracksEntry = serde_json::from_value(legacy).unwrap();
        assert!(!entry.rows_complete, "neither row count nor an old key proves completeness");
        assert!(!playlist_detail_from_cache(&state, entry.clone()).rows_complete);
        let mut complete = entry.clone();
        complete.rows_complete = true;
        assert!(!entry.content_eq(&complete));
        let stored = serde_json::to_vec(&complete).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&stored).unwrap();
        assert_eq!(json["rows_complete"], true);
        assert!(playlist_detail_from_cache(&state, complete).rows_complete);
    }

    #[test]
    fn detail_from_cache_falls_back_to_blank_metadata() {
        let state = AppState::new(PathBuf::from("unused"));
        let entry = PlaylistTracksEntry {
            id: "p1".into(),
            fetched_at: Some(1),
            revision: "rev".into(),
            tracks: vec![track("t")].into(),
            rows_complete: false,
            excluded_track_ids: vec!["t".into()], tracks_key: None,
        };
        let detail = playlist_detail_from_cache(&state, entry);
        assert_eq!(detail.playlist.id, "p1");
        assert_eq!(detail.playlist.uri, "spotify:playlist:p1");
        assert_eq!(detail.playlist.snapshot_id, "rev");
        assert_eq!(detail.playlist.tracks_total, 1);
        assert_eq!(detail.excluded_track_ids, vec!["t"]);
        assert_eq!(detail.tracks[0].id, "t");
    }

    #[test]
    fn detail_from_cache_derives_candidates_from_the_cached_tracks() {
        let state = AppState::new(PathBuf::from("unused"));
        let entry = PlaylistTracksEntry {
            id: "p1".into(),
            fetched_at: Some(1),
            revision: "rev".into(),
            tracks: vec![
                track_with_cover("a", "cover-a"),
                track_with_cover("b", "cover-a"),
                track_with_cover("c", "cover-b"),
            ].into(),
            rows_complete: false,
            excluded_track_ids: Vec::new(), tracks_key: None,
        };
        let detail = playlist_detail_from_cache(&state, entry);
        assert_eq!(detail.playlist.cover_urls, vec!["cover-a", "cover-b"]);
    }

    #[test]
    fn a_library_refresh_carries_local_fields_forward() {
        // The rootlist supplies none of them, and losing the candidates would
        // drop every browsed playlist's mosaic back to a monogram tile until
        // it is browsed again. Both timestamps are local-only as well.
        let previous = vec![Playlist {
            description: "<p>Road&nbsp;music</p>".into(),
            cover_urls: vec!["cover-a".into(), "cover-b".into()],
            last_played: Some(1_000),
            last_activity: Some(2_000),
            ..playlist("p1")
        }];
        let mut fresh = vec![playlist("p1"), playlist("p2")];
        carry_local_fields(&previous, &mut fresh);
        assert_eq!(fresh[0].description, "Road music");
        assert_eq!(fresh[0].cover_urls, vec!["cover-a", "cover-b"]);
        assert_eq!(fresh[0].last_played, Some(1_000));
        assert_eq!(fresh[0].last_activity, Some(2_000));
        // A playlist the previous snapshot never had stays empty — it has
        // never been browsed or used — and keeps its rootlist place.
        assert!(fresh[1].cover_urls.is_empty());
        assert_eq!(fresh[1].last_played, None);
        assert_eq!(fresh[1].last_activity, None);
    }

    #[test]
    fn a_sparse_rootlist_row_does_not_erase_a_browsed_cover() {
        let previous = vec![Playlist {
            cover_url: "https://i.scdn.co/image/full".into(),
            ..playlist("p1")
        }];
        let mut fresh = vec![
            playlist("p1"),
            Playlist {
                cover_url: "https://i.scdn.co/image/new".into(),
                ..playlist("p1")
            },
        ];
        carry_local_fields(&previous, &mut fresh);
        assert_eq!(fresh[0].cover_url, "https://i.scdn.co/image/full");
        assert_eq!(fresh[1].cover_url, "https://i.scdn.co/image/new");
    }

    /// The rootlist lists a brand-new playlist before its attributes are
    /// readable, so the refresh that follows a creation can carry `name: ""`.
    /// Letting that land is what blanked the row the user had just named.
    #[test]
    fn a_rootlist_row_with_no_name_yet_keeps_the_name_we_already_know() {
        let previous = vec![Playlist {
            name: "Road Trip".into(),
            ..playlist("p1")
        }];
        let mut fresh = vec![
            playlist("p1"),
            Playlist {
                name: "Renamed".into(),
                ..playlist("p1")
            },
        ];
        carry_local_fields(&previous, &mut fresh);
        assert_eq!(fresh[0].name, "Road Trip");
        // A name the rootlist DOES supply still wins: this is a fallback for
        // missing data, not a local override of the server's answer.
        assert_eq!(fresh[1].name, "Renamed");
    }

    #[test]
    fn a_created_playlist_takes_the_top_of_the_library() {
        let mut playlists = vec![
            Playlist {
                last_activity: Some(500),
                ..playlist("busy")
            },
            playlist("never-used"),
        ];
        let created = insert_created_playlist(
            &mut playlists,
            Playlist {
                name: "Road Trip".into(),
                ..playlist("new")
            },
            900,
        );
        // The returned row is what the frontend inserts optimistically, so it
        // must carry the same stamp the library was sorted by.
        assert_eq!(created.id, "new");
        assert_eq!(created.name, "Road Trip");
        assert_eq!(created.last_activity, Some(900));
        // Creating is library activity, not listening history.
        assert_eq!(created.last_played, None);
        let ids: Vec<&str> = playlists.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, vec!["new", "busy", "never-used"]);
        assert_eq!(playlists[0].last_activity, Some(900));
    }

    #[test]
    fn re_inserting_a_known_id_updates_that_row_instead_of_duplicating_it() {
        // A library refresh can land between the engine's answer and this
        // insert, so the id may already be present.
        let mut playlists = vec![
            Playlist {
                last_played: Some(50),
                last_activity: Some(100),
                ..playlist("new")
            },
            Playlist {
                last_activity: Some(700),
                ..playlist("busy")
            },
        ];
        let created = insert_created_playlist(
            &mut playlists,
            Playlist {
                name: "Road Trip".into(),
                ..playlist("new")
            },
            900,
        );
        assert_eq!(playlists.len(), 2);
        assert_eq!(playlists[0].id, "new");
        assert_eq!(playlists[0].name, "Road Trip");
        assert_eq!(playlists[0].last_activity, Some(900));
        // An existing listening-history stamp is not erased by the re-insert.
        assert_eq!(playlists[0].last_played, Some(50));
        assert_eq!(created.last_played, Some(50));
    }

    #[test]
    fn the_library_is_ordered_most_recently_active_first() {
        let mut playlists = vec![
            playlist("never-a"),
            Playlist {
                last_played: Some(900),
                last_activity: Some(100),
                ..playlist("old")
            },
            playlist("never-b"),
            Playlist {
                last_played: Some(100),
                last_activity: Some(300),
                ..playlist("newest")
            },
            Playlist {
                last_played: Some(500),
                last_activity: Some(200),
                ..playlist("middle")
            },
        ];
        order_by_last_activity(&mut playlists);
        let ids: Vec<&str> = playlists.iter().map(|entry| entry.id.as_str()).collect();
        // Library activity, not listening history, controls this order.
        assert_eq!(ids, vec!["newest", "middle", "old", "never-a", "never-b"]);
    }

    #[test]
    fn playing_from_a_playlist_stamps_played_and_activity_and_moves_it_to_the_front() {
        let mut playlists = vec![playlist("p1"), playlist("p2"), playlist("p3")];
        assert!(touch_playlist_played(&mut playlists, "p3", 500));
        assert_eq!(playlists[0].id, "p3");
        assert_eq!(playlists[0].last_played, Some(500));
        assert_eq!(playlists[0].last_activity, Some(500));
        // The untouched ones keep rootlist order behind it.
        assert_eq!(playlists[1].id, "p1");
        assert_eq!(playlists[2].id, "p2");

        // A later play from a different playlist takes the lead in turn.
        assert!(touch_playlist_played(&mut playlists, "p1", 600));
        let ids: Vec<&str> = playlists.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, vec!["p1", "p3", "p2"]);

        // Playback from outside the library (an album, an artist page) is a no-op.
        assert!(!touch_playlist_played(&mut playlists, "not-followed", 700));
        let ids: Vec<&str> = playlists.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, vec!["p1", "p3", "p2"]);
    }

    #[test]
    fn adding_to_a_playlist_stamps_activity_without_creating_listening_history() {
        let mut playlists = vec![
            Playlist {
                last_played: Some(100),
                last_activity: Some(100),
                ..playlist("played")
            },
            playlist("added"),
        ];
        assert!(touch_playlist_activity(&mut playlists, "added", 200));
        assert_eq!(playlists[0].id, "added");
        assert_eq!(playlists[0].last_activity, Some(200));
        assert_eq!(playlists[0].last_played, None);
        assert_eq!(playlists[1].last_played, Some(100));
        assert_eq!(playlists[1].last_activity, Some(100));

        // A missing playlist cannot create either kind of stamp.
        assert!(!touch_playlist_activity(
            &mut playlists,
            "not-followed",
            300
        ));
    }

    #[test]
    fn a_background_refresh_cannot_erase_activity_stamps() {
        // fetch_playlist upserts the browsed playlist, which carries no
        // timestamp; without the guard in upsert_playlist that would undo the
        // stamps written moments earlier by touch commands.
        let mut playlists = vec![Playlist {
            description: "<p>Saved before browse</p>".into(),
            last_played: Some(900),
            last_activity: Some(950),
            ..playlist("p1")
        }];
        upsert_playlist(
            &mut playlists,
            Playlist {
                snapshot_id: "rev-b".into(),
                ..playlist("p1")
            },
        );
        assert_eq!(playlists[0].last_played, Some(900));
        assert_eq!(playlists[0].last_activity, Some(950));
        assert_eq!(playlists[0].snapshot_id, "rev-b");
        assert_eq!(playlists[0].description, "Saved before browse");

        // Explicit newer timestamps still win independently.
        upsert_playlist(
            &mut playlists,
            Playlist {
                last_played: Some(1_000),
                last_activity: Some(1_100),
                ..playlist("p1")
            },
        );
        assert_eq!(playlists[0].last_played, Some(1_000));
        assert_eq!(playlists[0].last_activity, Some(1_100));
    }

    #[test]
    fn a_library_cache_written_before_cover_urls_existed_still_loads() {
        let dir = std::env::temp_dir().join(format!("renderer-old-cache-{}", now_secs()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("playlist_list.json"),
            r#"{"version":1,"fetched_at":42,"me_id":"me","playlists":[
                {"id":"p1","uri":"spotify:playlist:p1","name":"Mixtape","owner":"me",
                 "owner_id":"me","cover_url":"","collaborative":false,"tracks_total":7,
                 "snapshot_id":"rev-a"}]}"#,
        )
        .unwrap();
        let cache = load_playlist_list(&dir).expect("an old cache file must still deserialize");
        assert_eq!(cache.playlists.len(), 1);
        assert_eq!(cache.playlists[0].snapshot_id, "rev-a");
        assert!(cache.playlists[0].cover_urls.is_empty());
        // Written before either local timestamp existed: it reads as never
        // used, so the playlist keeps its rootlist position and does not
        // invent a Home listening-history entry.
        assert_eq!(cache.playlists[0].last_played, None);
        assert_eq!(cache.playlists[0].last_activity, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_usage_totals_files_recursively_and_skips_bookkeeping() {
        let dir = std::env::temp_dir().join(format!("renderer-usage-{}", now_secs()));
        let shard = dir.join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        // The audio cache shape: a layout marker and the kept audio keys
        // beside sharded song files.
        std::fs::write(dir.join("cache-version"), "2\n").unwrap();
        std::fs::write(shard.join("song-one"), vec![0u8; 1_000]).unwrap();
        std::fs::write(shard.join("song-two"), vec![0u8; 2_500]).unwrap();
        std::fs::create_dir_all(dir.join("keys")).unwrap();
        std::fs::write(dir.join("keys").join("song-one"), [0u8; 16]).unwrap();

        let usage = directory_usage(&dir);
        assert_eq!(usage.files, 2, "neither the version marker nor a key is a cached song");
        assert_eq!(usage.bytes, 3_500);

        // A directory that was never created reads as empty, not as an error.
        assert_eq!(directory_usage(&dir.join("missing")), CacheUsage::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_a_cache_keeps_only_explicit_bookkeeping() {
        let dir = std::env::temp_dir().join(format!(
            "renderer-clear-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let shard = dir.join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::write(dir.join("cache-version"), "2\n").unwrap();
        std::fs::write(dir.join("loose-cover"), b"cover").unwrap();
        std::fs::write(shard.join("song"), b"audio").unwrap();

        clear_cache_directory(&dir, &["cache-version"]).unwrap();
        assert!(dir.join("cache-version").exists());
        assert!(!dir.join("loose-cover").exists());
        assert!(!shard.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tracks_cache_written_before_artist_ids_loads_with_aligned_lists() {
        let dir = std::env::temp_dir().join(format!("renderer-old-tracks-{}", now_secs()));
        let tracks_dir = dir.join("tracks");
        std::fs::create_dir_all(&tracks_dir).unwrap();
        std::fs::write(
            tracks_dir.join("p1.json"),
            r#"{"id":"p1","fetched_at":1,"revision":"rev",
                "tracks":[{"id":"t1","uri":"spotify:track:t1","name":"Track",
                           "artist_names":["A","B","C"],"artist_id":"a1",
                           "album_id":"al","album_name":"Album","cover_url":"","duration_ms":1000}]}"#,
        )
        .unwrap();
        let loaded = load_playlist_tracks_entry(&dir, "p1").unwrap();
        let track = &loaded.tracks[0];
        assert_eq!(track.artist_names.len(), 3);
        assert_eq!(
            track.artist_ids.len(),
            3,
            "an upgraded cache must still zip index-for-index"
        );
        assert!(track.artist_ids.iter().all(|id| id.is_empty()));
        assert_eq!(track.artist_id, "a1");
        assert!(
            loaded.excluded_track_ids.is_empty(),
            "legacy detail caches default to no exclusions"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tracks_cache_never_stores_a_download_mark() {
        let dir = std::env::temp_dir().join(format!("renderer-cached-{}", now_secs()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = |cached| PlaylistTracksEntry {
            id: "p1".into(),
            fetched_at: Some(42),
            revision: "rev".into(),
            tracks: vec![Track { cached, context: "playlist:p1".into(), ..track("t") }].into(),
            rows_complete: false,
            excluded_track_ids: Vec::new(), tracks_key: None,
        };
        let marked = entry(true);
        save_playlist_tracks_entry(&dir, &marked, &[marked.index_entry()], &[]);
        let bytes = std::fs::read(dir.join("tracks").join("p1.json")).unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let track = &stored["tracks"][0];
        assert_eq!(track["id"], "t");
        assert!(track.get("cached").is_none() && track.get("context").is_none(), "{track}");
        assert!(!load_playlist_tracks_entry(&dir, "p1").unwrap().tracks[0].cached, "only a live browse may claim a track is on disk");
        assert!(marked.content_eq(&entry(false)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tracks_cache_round_trips_through_the_disk_format() {
        let dir = std::env::temp_dir().join(format!("renderer-test-{}", now_secs()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = PlaylistTracksEntry {
            id: "p1".into(),
            fetched_at: Some(42),
            revision: "rev".into(),
            tracks: vec![track("t")].into(),
            rows_complete: false,
            excluded_track_ids: vec!["t".into()], tracks_key: None,
        };
        save_playlist_tracks_entry(&dir, &entry, &[entry.index_entry()], &[]);
        let loaded = load_playlist_tracks_entry(&dir, "p1").unwrap();
        assert_eq!(loaded.id, "p1");
        assert_eq!(loaded.revision, "rev");
        assert_eq!(loaded.excluded_track_ids, vec!["t"]);
        assert_eq!(loaded.tracks[0].id, "t");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn freshness_shuffle_defaults_false_and_round_trips() {
        assert!(!AppSettings::default().freshness_shuffle);
        let legacy: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(!legacy.freshness_shuffle);
        let enabled = AppSettings { freshness_shuffle: true, ..AppSettings::default() };
        let json = serde_json::to_string(&enabled).unwrap();
        let decoded: AppSettings = serde_json::from_str(&json).unwrap();
        assert!(decoded.freshness_shuffle);
    }

    #[test]
    fn audio_output_and_device_volume_settings_default_and_round_trip() {
        let defaults = AppSettings::default();
        assert_eq!(defaults.audio_output_device, None);
        assert!(!defaults.remember_device_volume);
        assert!(defaults.device_volumes.is_empty());

        let legacy: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.audio_output_device, None);
        assert!(!legacy.remember_device_volume);
        assert!(legacy.device_volumes.is_empty());

        let mut custom = AppSettings {
            audio_output_device: Some("Headphones (USB)".to_owned()),
            remember_device_volume: true,
            ..AppSettings::default()
        };
        custom.device_volumes.insert("Headphones (USB)".to_owned(), 42);
        custom.device_volumes.insert("Speakers".to_owned(), 80);

        let json = serde_json::to_string(&custom).unwrap();
        let decoded: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.audio_output_device.as_deref(), Some("Headphones (USB)"));
        assert!(decoded.remember_device_volume);
        assert_eq!(decoded.device_volumes.get("Headphones (USB)"), Some(&42));
        assert_eq!(decoded.device_volumes.get("Speakers"), Some(&80));
    }

    #[test]
    fn device_volume_memory_saves_outgoing_restores_incoming_and_respects_opt_in() {
        let mut volumes = BTreeMap::new();

        // Opt-in disabled: switches and manual volume writes are completely ignored.
        assert_eq!(
            apply_device_volume_switch(false, &mut volumes, Some("Speakers"), Some("Headphones"), 60),
            (false, None)
        );
        assert!(!record_device_volume(false, &mut volumes, Some("Speakers"), 60));
        assert!(volumes.is_empty());

        // Enabled: switch Speakers (65%) -> unseen Headphones keeps 65% and records both.
        assert_eq!(
            apply_device_volume_switch(true, &mut volumes, Some("Speakers"), Some("Headphones"), 65),
            (true, None)
        );
        assert_eq!(volumes.get("Speakers"), Some(&65));
        assert_eq!(volumes.get("Headphones"), Some(&65));

        // User lowers Headphones volume to 30%.
        assert!(record_device_volume(true, &mut volumes, Some("Headphones"), 30));
        assert!(!record_device_volume(true, &mut volumes, Some("Headphones"), 30));
        assert_eq!(volumes.get("Headphones"), Some(&30));

        // Switch Headphones (30%) -> Speakers restores Speakers' saved 65%.
        assert_eq!(
            apply_device_volume_switch(true, &mut volumes, Some("Headphones"), Some("Speakers"), 30),
            (false, Some(65))
        );

        // Switch Speakers (72%, changed by user) -> Headphones saves 72% and restores 30%.
        assert_eq!(
            apply_device_volume_switch(true, &mut volumes, Some("Speakers"), Some("Headphones"), 72),
            (true, Some(30))
        );
        assert_eq!(volumes.get("Speakers"), Some(&72));

        // Same-endpoint notification is a no-op.
        assert_eq!(
            apply_device_volume_switch(true, &mut volumes, Some("Headphones"), Some("Headphones"), 30),
            (false, None)
        );

        // Bounds to MAX_DEVICE_VOLUMES while preserving active endpoints.
        for i in 0..(MAX_DEVICE_VOLUMES + 10) {
            record_device_volume(true, &mut volumes, Some(&format!("Device {i:03}")), 50);
        }
        assert_eq!(volumes.len(), MAX_DEVICE_VOLUMES);
        assert!(record_device_volume(true, &mut volumes, Some("Active DAC"), 150));
        assert_eq!(volumes.get("Active DAC"), Some(&100));
        assert_eq!(volumes.len(), MAX_DEVICE_VOLUMES);
    }
}
