//! One output owner for UI commands and system media keys.
//!
//! While a Spotify device plays, the engine stays paused and remains the only
//! queue model: every edit goes to it. Spotify holds a window of the engine's
//! order as the `uris` of one play request, so the device can play through and
//! use its own Next button. Replacing a window can rebuffer: Spotify provides
//! no atomic queue replacement or ordering guarantee across Player endpoints.
//! The router keeps an occurrence cursor, never a second durable queue.
use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use renderer_engine::ExternalHistoryEvent;
use reqwest::Method;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::app::AppState;
use crate::engine_host::{EngineHost, PlayedPlaylistRow, PlaylistRowStart, StateLine};
use crate::media_keys;
use crate::personal_api::{self, player_path, Device, PersonalApi, PlayerState};
use crate::soloist::{SessionEvent, SoloistCommand, SoloistEvent, SoloistManager, SoloistStatus};
use crate::types::{
    ConnectDevice, LoopRange, PlaybackEvent, PlaybackState, PlaylistRows, TimeRange,
    Track,
};

/// Spotify starts at most 100 `uris` from one play request.
const WINDOW: usize = 100;
/// Cap sequential `POST /me/player/queue` calls on a foreign queue so a huge
/// batch cannot hammer Spotify's rate limits.
const MAX_SPOTIFY_QUEUE_BATCH: usize = 50;
/// A track change extends the window once fewer entries than this remain.
const LOW_WATER: usize = 10;
/// Spotify can keep reporting the previous item for a few seconds after a
/// command; until then a disagreeing reading is retried, not believed.
const GRACE: Duration = Duration::from_secs(8);
/// While the window is visible the device is read this often, playing or paused.
const VISIBLE_POLL: Duration = Duration::from_secs(4);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Activation is complete only once Spotify exposes the receiver to Player.
const CONNECT_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_VISIBILITY_POLL: Duration = Duration::from_millis(500);
/// A start Spotify has not accepted by then is dropped: the selection waits
/// for Play instead of starting long after it was made.
const START_DEADLINE: Duration = Duration::from_secs(90);
/// The last window entry counts as finished this close to its projected end.
const END_SLACK_MS: u32 = 1500;
/// A reading this close to the projected playhead is no news.
const DRIFT_MS: u32 = 1500;
/// Revisions cross the JavaScript bridge as exactly representable integers.
const MAX_REVISION: u64 = (1 << 53) - 1;
const LOCAL_ONLY: &str = "Playback speed and track-editor previews require This computer; Spotify devices play original audio";
const SOLOIST_BUILTIN_ONLY: &str = "Playback speed and song edits require the Built-in engine; switch playback engine in Settings to use them";
const SOLOIST_PREQUEUE_LEAD_MS: u32 = 20_000;
const SOLOIST_START_TIMEOUT: Duration = Duration::from_secs(20);
const SOLOIST_END_SLACK_MS: u32 = 6_000;
/// How long a command given while Spotify signs in waits for the saved queue.
const STARTUP_RESTORE_WAIT: Duration = Duration::from_secs(20);
const SOLOIST_HANDOFF_GRACE: Duration = Duration::from_millis(1_500);
/// How soon after going idle Soloist reports the parked track when another
/// controller skipped past the end of its queue.
const SOLOIST_SKIP_SETTLE: Duration = Duration::from_secs(1);
const FOREIGN_QUEUE: &str = "This queue belongs to the Spotify app on that device; edit it there, or play something from here";
const MOVED_AWAY: &str = "Spotify playback moved away from the selected device; reselect a device or This computer";
const SIGNING_IN: &str = "Spotify is still signing in. Try again in a moment.";
const RELEASED: &str = "The selected output was released";
const DEVICES_OFF: &str = "Spotify devices are turned off in Settings";

pub enum Action {
    Play, Pause, Toggle, Next, Previous, Seek(u32), Volume(u8), Shuffle(bool), Repeat(String), Speed(f32),
    /// Rows, start index, context, automatic start, start paused.
    Queue(Vec<Track>, usize, String, bool, bool), Index(usize), Add(Track, String), AddBatch(Vec<Track>, String, bool),
    PlayNext(Track, String), PlayNextBatch(Vec<Track>, String),
    Remove(usize), RemoveBatch(Vec<usize>), Move(usize, usize), MoveUpcoming(usize, usize, Option<bool>),
    ClearUpcoming(bool),
    Preview(Track, Vec<TimeRange>, Option<LoopRange>, u32, u64),
    RestorePreview(u64),
    ResumePlaylistQueue(String, Option<Vec<(String, Option<i64>)>>),
    PlayOnlyTrack(Track, String),
}

/// A queue command for the paused engine. None of these load audio, except
/// that removing the engine's own current row loads its replacement paused.
pub(crate) enum EngineOp<'a> {
    Restore { queue: &'a [Track], index: usize, position_ms: u32, context: &'a str, automatic: bool },
    Cursor { index: usize, position_ms: u32, preserve_playlist: bool },
    SelectPausedRow(usize),
    Add(&'a Track, &'a str),
    AddBatch(&'a [Track], &'a str, bool),
    PlayNext(&'a Track, &'a str),
    PlayNextBatch(&'a [Track], &'a str),
    Remove(usize),
    RemoveBatch(&'a [usize]),
    Move(usize, usize),
    MoveUpcoming(usize, usize, Option<bool>),
    ClearUpcoming(bool),
    Shuffle(bool),
    Repeat(&'a str),
    PlayOnlyTrack(&'a Track, &'a str),
    ResumePlaylistQueue(&'a str, Option<&'a [(String, Option<i64>)]>),
}

/// The engine after an operation, read consistently with its order.
pub(crate) struct EngineView {
    /// The state the operation produced; `None` when it changed nothing.
    state: Option<PlaybackState>,
    /// The engine's order after its own current row.
    upcoming: Vec<usize>,
    priority_count: usize,
    repeat_current_on_eof: bool,
}

/// Everything the router does outside itself, so the decisions can be driven
/// against a local HTTP mock and an in-memory engine in tests.
pub(crate) trait Host: Sync {
    /// One Spotify Web API request; `None` is an empty answer.
    fn spotify(&self, method: Method, path: String, body: Option<Value>) -> impl Future<Output = Result<Option<Value>, String>> + Send;
    fn cloud_devices(&self) -> impl Future<Output = Result<Vec<Device>, String>> + Send;
    fn discover_connect_devices(&self) -> impl Future<Output = Result<Vec<ConnectDevice>, String>> + Send;
    fn activate_connect_device(&self, device_id: &str) -> impl Future<Output = Result<(), String>> + Send;
    /// Applies `op` to the engine queue, then reads the engine back.
    fn engine(&self, op: Option<EngineOp<'_>>) -> impl Future<Output = Result<EngineView, String>> + Send;
    /// Resolves once the engine holds the queue shown since launch.
    fn startup_restored(&self) -> impl Future<Output = Result<(), String>> + Send;
    fn exclusions(&self, context: &str) -> impl Future<Output = Result<Vec<String>, String>> + Send;
    fn pause_engine(&self) -> impl Future<Output = Result<(), String>> + Send;
    fn save_soloist_cursor(&self, index: usize, position_ms: u32) -> impl Future<Output = Result<(), String>> + Send;
    fn local(&self, action: Action) -> impl Future<Output = Result<(), String>> + Send;
    fn playlist_row(&self, selection: PlaylistRows<Vec<Track>>, index: usize, context: &str, output: &str, start: PlaylistRowStart)
        -> impl Future<Output = Result<Option<PlayedPlaylistRow>, String>> + Send;
    fn local_state(&self) -> PlaybackState;
    /// Shows the engine's own state, rows included.
    fn publish_local(&self);
    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S);
    fn media(&self, state: &PlaybackState);
    fn media_position(&self, position_ms: u32);
    fn soloist_logged_in(&self) -> Result<(), String>;
    fn soloist_session_id(&self) -> u64;
    fn soloist_send(&self, session_id: u64, cmd: SoloistCommand) -> impl Future<Output = Result<(), String>> + Send;
    fn soloist_set_initial_volume(&self, percent: u8);
    fn set_engine_volume(&self, percent: u8) -> impl Future<Output = Result<(), String>> + Send;
    fn record_soloist_history(&self, event: ExternalHistoryEvent);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind { Prepared, Owned, Foreign }

enum Mode {
    /// The paused local queue waits for Play before Spotify hears anything.
    Prepared,
    /// Spotify plays a window of the engine's order.
    Owned(Window),
    /// Something else plays there (the phone started it): shown, not managed.
    Foreign,
}

/// The URIs Spotify holds from the router's last play request.
struct Window {
    /// The engine row behind each URI; `None` once that row was removed.
    rows: Vec<Option<usize>>,
    uris: Vec<String>,
    /// The entry Spotify plays.
    at: usize,
    /// A paused edit changed the order; the next Play sends it.
    stale: bool,
    /// A newer selection's start expired: entries that name no row are shown
    /// as staged from now on, never restarted.
    expired: bool,
}

/// What the router's own last command should make Spotify report.
struct Pending {
    since: Instant,
    uri: Option<String>,
    playing: Option<bool>,
    position_ms: Option<u32>,
    retries: u32,
}

/// Desired start, retained until Spotify accepts its window. It is never an
/// occurrence mapping for the previously applied window.
struct StartIntent {
    current: usize,
    position_ms: u32,
    /// When the selection was made; retries keep it, see [`START_DEADLINE`].
    since: Instant,
}

/// What the webview and the media session were last shown, so a reading that
/// only confirms it publishes nothing.
struct Shown {
    playing: bool,
    volume: u8,
    shuffle: bool,
    repeat: String,
    error: String,
    /// The playhead shown, and when.
    position_ms: u32,
    at: Instant,
    /// Index, URI, duration and device name; a transport-only publish leaves
    /// them as they were.
    row: Option<(Option<usize>, String, u32, String)>,
}

struct Remote {
    /// What the window shows. While the engine's order plays, `queue` is the
    /// engine's rows, `current_index` the device's row and `upcoming` the
    /// order from it.
    state: PlaybackState,
    mode: Mode,
    /// The engine's own current row. It stays put while the device advances.
    anchor: Option<usize>,
    /// The engine's order after `anchor`.
    engine_revision: u64,
    plan: Vec<usize>,
    /// Rows the device has played since `anchor`: shuffle's spent draws.
    consumed: HashSet<usize>,
    supports_volume: bool,
    anchored: Instant,
    published_queue: Option<u64>,
    published_order: Option<u64>,
    shown: Option<Shown>,
    polling: bool,
    pending: Option<Pending>,
    start_intent: Option<StartIntent>,
    failures: u32,
    repeat_dirty: bool,
    pause_dirty: bool,
    /// The window was looked at again: read the device now, Spotify's own
    /// queue included.
    refresh: bool,
}

#[derive(Clone)]
enum Remap { Keep, Remove(usize), RemoveMany(Vec<usize>), Move(usize, usize), FromEngine }

impl Remap {
    fn remove_many(indices: &[usize]) -> Self {
        let mut sorted = indices.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        Self::RemoveMany(sorted)
    }

    fn removes(&self, row: usize) -> bool {
        match self {
            Remap::Remove(removed) => *removed == row,
            Remap::RemoveMany(removed) => removed.binary_search(&row).is_ok(),
            _ => false,
        }
    }

    /// Where engine row `row` sits after the edit; `None` once it is gone.
    fn apply(&self, row: usize) -> Option<usize> {
        match self {
            Remap::Keep | Remap::FromEngine => Some(row),
            Remap::Remove(removed) => match row.cmp(removed) {
                std::cmp::Ordering::Less => Some(row),
                std::cmp::Ordering::Equal => None,
                std::cmp::Ordering::Greater => Some(row - 1),
            },
            Remap::RemoveMany(removed) => match removed.binary_search(&row) {
                Ok(_) => None,
                Err(before) => Some(row - before),
            },
            Remap::Move(from, to) => Some(if row == *from { *to }
                else if *from < row && row <= *to { row - 1 }
                else if *to <= row && row < *from { row + 1 }
                else { row }),
        }
    }
}

impl Remote {
    fn new(state: PlaybackState, supports_volume: bool) -> Self {
        Self {
            anchor: state.current_index,
            engine_revision: state.queue_revision,
            plan: state.upcoming.to_vec(),
            state,
            mode: Mode::Prepared,
            consumed: HashSet::new(),
            supports_volume,
            anchored: Instant::now(),
            published_queue: None,
            published_order: None,
            shown: None,
            polling: false,
            pending: None,
            start_intent: None,
            failures: 0,
            repeat_dirty: false,
            pause_dirty: false,
            refresh: false,
        }
    }

    fn kind(&self) -> Kind {
        match self.mode { Mode::Prepared => Kind::Prepared, Mode::Owned(_) => Kind::Owned, Mode::Foreign => Kind::Foreign }
    }

    fn position(&self) -> u32 { projected_position(&self.state, self.anchored.elapsed()) }

    fn rebase(&mut self) {
        self.state.position_ms = self.position();
        self.anchored = Instant::now();
    }

    /// Records a publish; `full` when it carried the row fields too.
    fn record_shown(&mut self, full: bool) {
        let state = &self.state;
        let row = if full {
            Some((state.current_index, state.current_uri.clone(), state.duration_ms, state.output_device_name.clone()))
        } else {
            self.shown.take().and_then(|shown| shown.row)
        };
        self.shown = Some(Shown { playing: state.playing, volume: state.volume, shuffle: state.shuffle, repeat: state.repeat.clone(),
            error: state.error.clone(), position_ms: state.position_ms, at: self.anchored, row });
    }

    /// Whether everything last shown still holds: the same rows, row and
    /// settings, and a playhead where the shown one projects.
    fn still_shown(&self) -> bool {
        let Some(shown) = &self.shown else { return false; };
        let state = &self.state;
        shown.row.as_ref().is_some_and(|(index, uri, duration, device)| *index == state.current_index
            && *uri == state.current_uri && *duration == state.duration_ms && *device == state.output_device_name)
            && self.published_queue == Some(state.queue_revision) && self.published_order == Some(state.order_revision)
            && shown.playing == state.playing && shown.volume == state.volume && shown.shuffle == state.shuffle
            && shown.repeat == state.repeat && shown.error == state.error
            && project(shown.position_ms, shown.playing, state.duration_ms, shown.at.elapsed()).abs_diff(self.position()) <= DRIFT_MS
    }

    /// The rows after the device's row that Spotify can play, as many as fit.
    /// Under sequential repeat the lap is cycled to fill them, so a short
    /// queue does not need a new window, and a rebuffer, at every track.
    fn window_tail(&self, order: &[usize]) -> Vec<usize> {
        window_tail(&self.state.queue, order, !self.state.shuffle && self.state.repeat == "context")
    }

    /// Spotify plays the window in order; only repeat-one is its own job.
    fn spotify_repeat(&self) -> &'static str { if self.state.repeat == "track" { "track" } else { "off" } }

    fn device_path(&self, endpoint: &str, query: &[(&str, String)]) -> Result<String, String> {
        player_path(&self.state.output_device_id, endpoint, query)
    }

    fn expect(&mut self, uri: Option<String>, playing: Option<bool>) {
        self.pending = Some(Pending { since: Instant::now(), uri, playing, position_ms: None, retries: 0 });
        self.polling = true;
    }

    /// Points the view at row `row` of the rows it shows.
    fn show_row(&mut self, row: Option<usize>) {
        self.state.current_index = row.filter(|row| *row < self.state.queue.len());
        match self.state.current_index.map(|row| &self.state.queue[row]) {
            Some(track) => {
                self.state.current_uri.clone_from(&track.uri);
                self.state.context.clone_from(&track.context);
                self.state.duration_ms = track.duration_ms;
            }
            None => {
                self.state.current_uri.clear();
                self.state.context.clear();
                self.state.duration_ms = 0;
            }
        }
    }

    fn adopt_engine(&mut self, view: EngineView) {
        if let Some(engine) = view.state {
            // An unchanged revision names rows the view already holds. An
            // unnamed (zero) revision, or a view of the phone's own rows,
            // takes the engine's rows.
            if engine.queue_revision == 0 || engine.queue_revision != self.engine_revision || self.kind() == Kind::Foreign {
                self.state.queue = engine.queue;
                self.state.queue_revision = next_revision(self.state.queue_revision);
            }
            self.engine_revision = engine.queue_revision;
            self.anchor = engine.current_index;
            self.state.shuffle = engine.shuffle;
            self.state.repeat = engine.repeat;
        }
        self.plan = view.upcoming;
        self.state.priority_count = view.priority_count;
    }

    fn set_order(&mut self, order: Vec<usize>) {
        if *self.state.upcoming != *order {
            self.state.upcoming = order.into();
            self.state.order_revision = next_revision(self.state.order_revision);
        }
    }

    fn order_from(&self, current: Option<usize>, cut: usize) -> Option<Vec<usize>> {
        order_from(
            self.anchor,
            &self.plan,
            self.state.priority_count,
            self.state.shuffle,
            &self.state.repeat,
            current,
            cut,
            &self.consumed,
        )
    }

    /// Shuffle with repeat has drawn every row of this lap: a new lap is a new
    /// draw, which only the engine makes, and only from a fresh anchor.
    fn lap_spent(&self, current: Option<usize>) -> bool {
        self.state.shuffle && self.state.repeat == "context" && (self.anchor != current || !self.consumed.is_empty())
    }

    fn adopt_transport(&mut self, player: &PlayerState) {
        self.state.playing = player.is_playing;
        self.state.position_ms = player.progress_ms.unwrap_or(0);
        self.state.volume = player.device.volume_percent.unwrap_or(self.state.volume);
        self.state.output_device_name.clone_from(&player.device.name);
        self.state.error.clear();
        self.supports_volume = player.device.supports_volume;
        self.anchored = Instant::now();
    }

    /// Shows the device's item followed by Spotify's own queue.
    fn show_foreign(&mut self, player: Option<&PlayerState>, queue: &[Value]) {
        let current = player.and_then(|player| player.item.as_ref()).and_then(|item| track_from_player(item).ok());
        let offset = usize::from(current.is_some());
        let mut rows = Vec::with_capacity(queue.len() + offset);
        rows.extend(current);
        rows.extend(queue.iter().filter_map(|item| track_from_player(item).ok()));
        if *self.state.queue != *rows {
            self.state.queue = rows.into();
            self.state.queue_revision = next_revision(self.state.queue_revision);
        }
        self.show_row((offset == 1).then_some(0));
        self.state.context.clear();
        self.state.priority_count = 0;
        self.set_order((offset..self.state.queue.len()).collect());
        if let Some(duration) = player.and_then(|player| player.item.as_ref()).and_then(|item| item["duration_ms"].as_u64()) {
            self.state.duration_ms = duration.min(u64::from(u32::MAX)) as u32;
        }
    }
}

impl Pending {
    fn met_by(&self, player: Option<&PlayerState>, repeat: Option<&str>) -> bool {
        let Some(player) = player else { return false; };
        self.uri.as_deref().is_none_or(|uri| item_uri(player) == uri)
            && self.playing.is_none_or(|playing| player.is_playing == playing)
            && self.position_ms.is_none_or(|position| player.progress_ms.is_some_and(|progress| {
                let elapsed = if player.is_playing { self.since.elapsed().as_millis().min(u32::MAX as u128) as u32 } else { 0 };
                progress.abs_diff(position.saturating_add(elapsed)) <= 3000
            }))
            && repeat.is_none_or(|repeat| !player.shuffle_state && player.repeat_state == repeat)
    }
}

#[derive(Serialize)]
pub struct DeviceDiscovery {
    devices: Vec<Device>,
    discovery_error: Option<String>,
}

fn merge_devices(mut devices: Vec<Device>, local: Result<Vec<ConnectDevice>, String>) -> DeviceDiscovery {
    let mut seen = HashSet::new();
    devices.retain(|device| device.id.as_ref().is_none_or(|id| seen.insert(id.clone())));
    match local {
        Ok(local) => {
            for device in local {
                if !seen.insert(device.id.clone()) { continue; }
                devices.push(Device { id: Some(device.id), name: device.name, kind: device.kind,
                    is_active: false, is_private_session: false, is_restricted: false,
                    volume_percent: None, supports_volume: false });
            }
            DeviceDiscovery { devices, discovery_error: None }
        }
        Err(error) => DeviceDiscovery { devices, discovery_error: Some(error) },
    }
}

pub struct PlaybackRouter {
    host: Arc<EngineHost>,
    personal: Arc<PersonalApi>,
    soloist: Arc<SoloistManager>,
    core: Core,
    backend_change: AsyncMutex<()>,
}

impl PlaybackRouter {
    pub fn new(
        host: Arc<EngineHost>,
        personal: Arc<PersonalApi>,
        soloist: Arc<SoloistManager>,
        devices_enabled: bool,
        soloist_backend: bool,
    ) -> Arc<Self> {
        let core = Core::default();
        core.enabled.store(devices_enabled, Ordering::Relaxed);
        core.soloist_backend.store(soloist_backend, Ordering::Relaxed);
        Arc::new(Self { host, personal, soloist, core, backend_change: AsyncMutex::new(()) })
    }

    fn app_host<'a>(&'a self, app: &'a AppHandle) -> AppHost<'a> {
        AppHost { app, host: &self.host, personal: &self.personal, soloist: &self.soloist }
    }

    pub fn is_remote(&self) -> bool { self.core.remote.lock().is_some() }

    /// Whether the router currently owns the active playback state (either a
    /// remote Connect device OR the local Spotify Soloist backend).
    pub fn owns_playback(&self) -> bool { self.core.owns_playback() }

    pub fn is_soloist_backend(&self) -> bool { self.core.soloist_backend.load(Ordering::Relaxed) }

    pub fn remote_generation(&self) -> u64 { self.core.remote_generation.load(Ordering::Relaxed) }

    pub async fn set_devices_enabled(&self, app: &AppHandle, enabled: bool) {
        self.core.set_enabled(&self.app_host(app), enabled).await;
    }

    pub(crate) async fn set_soloist_backend<T>(
        &self,
        app: &AppHandle,
        enabled: bool,
        persist: impl Future<Output = Result<T, String>> + Send,
    ) -> Result<(T, SoloistStatus), String> {
        let _change = self.backend_change.lock().await;
        let settings = self.core.set_soloist_backend(&self.app_host(app), enabled, persist).await?;
        let status = self.soloist.set_enabled(enabled).await;
        Ok((settings, status))
    }

    pub(crate) async fn initialize_soloist_backend(&self) {
        let _change = self.backend_change.lock().await;
        if self.is_soloist_backend() {
            self.soloist.set_enabled(true).await;
        }
    }

    /// Fence the exit playhead and active listening history against an in-flight handoff or queue edit.
    pub(crate) async fn checkpoint_soloist_cursor(&self, app: &AppHandle) -> Result<(), String> {
        if self.is_remote() {
            return Ok(());
        }
        let _operation = self.core.operation.lock().await;
        if self.is_soloist_backend() && !self.is_remote() {
            self.core.checkpoint_soloist_for_exit(&self.app_host(app)).await?;
        }
        Ok(())
    }

    /// Mirrors engine auth / restored-queue updates into Soloist local state
    /// while the engine stays paused as canonical queue & metadata owner.
    pub fn on_engine_state(&self, app: &AppHandle, state: &PlaybackState) {
        self.core.on_engine_state(&self.app_host(app), state);
    }

    pub fn snapshot(&self) -> Option<PlaybackState> { self.core.snapshot() }

    pub fn apply_cache_marks(&self, reset: bool, removed: &[String], added: &[String]) {
        self.core.apply_cache_marks(reset, removed, added);
    }

    pub fn report_error(&self, app: &AppHandle, error: &str) {
        self.core.report_error(&self.app_host(app), error);
    }

    pub async fn select(&self, app: &AppHandle, device_id: Option<String>) -> Result<(), String> {
        self.core.select(&self.app_host(app), device_id).await
    }

    pub async fn devices(&self, app: &AppHandle) -> Result<DeviceDiscovery, String> {
        self.core.devices(&self.app_host(app)).await
    }

    pub async fn disconnect(&self, app: &AppHandle) {
        self.core.disconnect(&self.app_host(app)).await;
    }

    pub async fn run(&self, app: &AppHandle, action: Action) -> Result<(), String> {
        self.core.run(&self.app_host(app), action).await
    }

    pub(crate) async fn play_playlist_row(
        &self,
        app: &AppHandle,
        selection: PlaylistRows<Vec<Track>>,
        index: usize,
        context: String,
        start: PlaylistRowStart,
    ) -> Result<Option<PlayedPlaylistRow>, String> {
        self.core
            .play_playlist_row(&self.app_host(app), selection, index, &context, start)
            .await
    }

    pub async fn eligibility_changed(&self, app: &AppHandle) {
        self.core.eligibility_changed(&self.app_host(app)).await;
    }

    pub fn set_visible(&self, visible: bool, refresh: bool) { self.core.set_visible(visible, refresh); }

    pub async fn watch(self: Arc<Self>, app: AppHandle) {
        let host = self.app_host(&app);
        let events = self.soloist.subscribe_events();
        self.core.watch_with_soloist(&host, events).await;
    }
}

const MAX_SOLOIST_HISTORY: usize = 1_000;
const SOLOIST_TICK_BACKOFF: Duration = Duration::from_secs(3);

struct SoloistStart {
    deadline: Instant,
    awaiting_item: bool,
    playing_seen: bool,
    seek_ms: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SoloistHistory {
    Idle,
    Playing(String),
    Paused(String),
}

/// Local playback state when the user selects Spotify Soloist as their local
/// playback backend. The paused Rust engine remains the canonical queue,
/// shuffle, exclusion, and checkpoint owner.
struct SoloistLocal {
    state: PlaybackState,
    anchored: Instant,
    /// Engine row currently loaded on Soloist (enables instant Pause/Play).
    loaded_row: Option<usize>,
    /// URI most recently loaded/confirmed on Soloist (survives `soloist_install_view`).
    last_loaded_uri: Option<String>,
    /// The daemon has no queue removal command. Retain the URI even if an edit
    /// removed its row, so a stale handoff is never mistaken for a foreign play.
    prequeued: Option<(Option<usize>, String)>,
    /// Played row history in this session so Previous works under shuffle.
    history: Vec<usize>,
    /// Tracks the active play forwarded to the shared local listening history.
    history_play: SoloistHistory,
    /// A play request is not active until the daemon identifies the item and starts it.
    start: Option<SoloistStart>,
    /// Backoff deadline after a failed prequeue.
    tick_backoff_until: Option<Instant>,
    /// EOF or a playhead reset arrived before the daemon identified its next item.
    boundary_at: Option<Instant>,
    /// When Soloist went idle in the middle of a playing track.
    idled_at: Option<Instant>,
    /// Last repeat mode synced to Soloist (`"track"` or `"off"`).
    synced_repeat: Option<&'static str>,
    /// Whether initial shuffle=false and volume have been synced once.
    synced_session: bool,
    repeat_current_on_eof: bool,
    published_queue: Option<u64>,
    published_order: Option<u64>,
}

impl SoloistLocal {
    fn from_engine(mut state: PlaybackState) -> Self {
        state.playing = false;
        state.buffering = false;
        state.output_device_id.clear();
        state.output_device_name.clear();
        state.playback_speed = 1.0;
        state.audible_playback_speed = 1.0;
        state.error.clear();
        state.cached_ids = None;
        state.uncached_ids = None;
        let history = state.queue_navigation.as_ref()
            .map_or_else(Vec::new, |plan| plan.previous_rows().collect());
        Self {
            state,
            anchored: Instant::now(),
            loaded_row: None,
            last_loaded_uri: None,
            prequeued: None,
            history,
            history_play: SoloistHistory::Idle,
            start: None,
            tick_backoff_until: None,
            boundary_at: None,
            idled_at: None,
            synced_repeat: None,
            synced_session: false,
            repeat_current_on_eof: false,
            published_queue: None,
            published_order: None,
        }
    }

    fn push_history(&mut self, row: usize) {
        if self.history.len() >= MAX_SOLOIST_HISTORY {
            let overflow = self.history.len() + 1 - MAX_SOLOIST_HISTORY;
            self.history.drain(..overflow);
        }
        self.history.push(row);
    }

    fn confirm_start(&mut self) -> Option<u32> {
        if self.start.as_ref().is_some_and(|start| !start.awaiting_item && start.playing_seen) {
            self.state.buffering = false;
            self.anchored = Instant::now();
            return self.start.take().and_then(|start| start.seek_ms);
        }
        None
    }

    fn is_near_end(&self) -> bool {
        self.state.playing
            && self.loaded_row.is_some()
            && (self.state.duration_ms == 0
                || self.position().saturating_add(SOLOIST_END_SLACK_MS.min(self.state.duration_ms / 4)) >= self.state.duration_ms
                || self.boundary_at.is_some())
    }

    fn rewound_at_end(&self, position: u32) -> bool {
        position < 5_000.min(self.state.duration_ms / 4)
            && self.is_near_end()
    }

    fn position(&self) -> u32 {
        if self.state.buffering {
            return self.state.position_ms;
        }
        projected_position(&self.state, self.anchored.elapsed())
    }

    fn rebase(&mut self) {
        self.state.position_ms = self.position();
        self.anchored = Instant::now();
    }

    fn history_start_or_resume(&mut self) -> Option<ExternalHistoryEvent> {
        let mut track = self.state.current_index.and_then(|row| self.state.queue.get(row))?.clone();
        if track.id.is_empty() {
            return None;
        }
        if track.duration_ms == 0 && self.state.duration_ms > 0 {
            track.duration_ms = self.state.duration_ms;
        }
        if matches!(&self.history_play, SoloistHistory::Playing(id) if id == &track.id) {
            return None;
        }
        self.history_play = SoloistHistory::Playing(track.id.clone());
        Some(ExternalHistoryEvent::StartOrResume(track))
    }

    fn history_pause(&mut self) -> Option<ExternalHistoryEvent> {
        match &self.history_play {
            SoloistHistory::Playing(id) => {
                self.history_play = SoloistHistory::Paused(id.clone());
                Some(ExternalHistoryEvent::Pause)
            }
            _ => None,
        }
    }

    fn history_finalize(&mut self, completed: bool) -> Option<ExternalHistoryEvent> {
        if self.history_play == SoloistHistory::Idle {
            return None;
        }
        self.history_play = SoloistHistory::Idle;
        Some(ExternalHistoryEvent::Finalize { completed })
    }

    fn reset_session(&mut self) -> (bool, Option<ExternalHistoryEvent>) {
        let changed = self.state.playing || self.state.buffering || self.loaded_row.is_some();
        let history_ev = self.history_finalize(false);
        self.rebase();
        self.state.playing = false;
        self.state.buffering = false;
        self.loaded_row = None;
        self.last_loaded_uri = None;
        self.prequeued = None;
        self.start = None;
        self.tick_backoff_until = None;
        self.boundary_at = None;
        self.idled_at = None;
        self.synced_session = false;
        self.synced_repeat = None;
        (changed, history_ev)
    }

    fn soloist_repeat(&self) -> &'static str {
        if self.state.repeat == "track" { "track" } else { "off" }
    }

    fn show_row(&mut self, index: Option<usize>) {
        self.state.current_index = index;
        if let Some(track) = index.and_then(|row| self.state.queue.get(row)) {
            self.state.current_uri.clone_from(&track.uri);
            self.state.duration_ms = track.duration_ms;
            self.state.context.clone_from(&track.context);
        } else {
            self.state.current_uri.clear();
            self.state.duration_ms = 0;
            self.state.context.clear();
        }
    }

    fn adopt_view(&mut self, view: EngineView, remap: Remap) {
        if let Some(engine_state) = view.state {
            let prev_queue_rev = self.state.queue_revision;
            self.state.ready = engine_state.ready;
            self.state.auth_state = engine_state.auth_state;
            self.state.auth_url = engine_state.auth_url;
            self.state.username = engine_state.username;
            self.state.shuffle = engine_state.shuffle;
            self.state.repeat = engine_state.repeat;
            self.state.queue = engine_state.queue;
            self.state.queue_revision = engine_state.queue_revision;
            self.state.order_revision = engine_state.order_revision;
            let rows_changed = engine_state.queue_revision != prev_queue_rev;
            if matches!(remap, Remap::FromEngine) {
                let had_loaded = self.loaded_row.is_some();
                self.show_row(engine_state.current_index);
                self.loaded_row = if had_loaded { engine_state.current_index } else { None };
                if rows_changed {
                    if let Some((row, _)) = &mut self.prequeued {
                        *row = None;
                    }
                    if let Some(plan) = engine_state.queue_navigation.as_ref() {
                        self.history = plan.previous_rows().collect();
                    }
                }
            } else if self.loaded_row.is_none() {
                self.show_row(engine_state.current_index);
                self.state.position_ms = engine_state.position_ms;
                self.anchored = Instant::now();
            } else {
                self.loaded_row = self.loaded_row.and_then(|row| remap.apply(row));
                let remapped_current = self.state.current_index.and_then(|row| remap.apply(row));
                let current = remapped_current.or(engine_state.current_index);
                self.show_row(current);
                if remapped_current.is_none() {
                    self.loaded_row = None;
                }
            }
            if !matches!(remap, Remap::FromEngine) {
                if let Some((row, uri)) = &mut self.prequeued {
                    *row = row.and_then(|row| remap.apply(row))
                        .filter(|&row| self.state.queue.get(row).is_some_and(|t| t.uri == *uri));
                }
                if !matches!(remap, Remap::Keep) {
                    self.history.retain_mut(|row| {
                        let Some(mapped) = remap.apply(*row) else { return false; };
                        *row = mapped;
                        true
                    });
                }
            }
        }
        self.adopt_order(view.upcoming, view.priority_count, view.repeat_current_on_eof);
    }

    fn adopt_order(&mut self, upcoming: Vec<usize>, priority_count: usize, repeat_current_on_eof: bool) {
        self.state.upcoming = upcoming.into();
        self.state.priority_count = priority_count;
        self.repeat_current_on_eof = repeat_current_on_eof;
    }

    fn next_row(&self) -> Option<usize> {
        self.state.upcoming.iter().copied().find(|&row| self.state.queue.get(row).is_some_and(remote_playable))
    }

    fn prequeue_row(&self) -> Option<(usize, &str)> {
        if self.state.repeat == "track" || self.prequeued.is_some() {
            return None;
        }
        let row = self.next_row()?;
        let uri = &self.state.queue[row].uri;
        uri.starts_with("spotify:track:").then_some((row, uri))
    }

    fn transition_at(&self) -> Option<Instant> {
        if !self.state.playing {
            return None;
        }
        if let Some(at) = self.boundary_at {
            return Some(at + SOLOIST_HANDOFF_GRACE);
        }
        if self.state.buffering || self.state.duration_ms == 0 {
            return None;
        }
        let remaining = self.state.duration_ms.saturating_sub(self.state.position_ms);
        let deadline = self.anchored + Duration::from_millis(remaining.into()) + SOLOIST_HANDOFF_GRACE;
        Some(deadline)
    }

    fn wake_at(&self) -> Option<Instant> {
        if let Some(start) = &self.start {
            return Some(start.deadline);
        }
        let transition = self.transition_at()?;
        let desired = if self.boundary_at.is_none() && self.prequeue_row().is_some() {
            let remaining = self.state.duration_ms.saturating_sub(self.state.position_ms);
            self.anchored + Duration::from_millis(remaining.saturating_sub(SOLOIST_PREQUEUE_LEAD_MS).into())
        } else {
            transition
        };
        Some(self.tick_backoff_until.map_or(desired, |until| desired.max(until)).min(transition))
    }
}

struct Core {
    operation: AsyncMutex<()>,
    remote: Mutex<Option<Remote>>,
    soloist: Mutex<Option<SoloistLocal>>,
    /// What waits in Soloist's own queue. The daemon keeps entries across plays
    /// and offers no removal, so each must be skipped before another track is
    /// started: anything left would play at the next track end.
    soloist_queue: Mutex<Vec<String>>,
    soloist_backend: AtomicBool,
    soloist_session: AtomicU64,
    changed: Notify,
    visible: AtomicBool,
    enabled: AtomicBool,
    remote_generation: AtomicU64,
}

impl Default for Core {
    fn default() -> Self {
        Self {
            operation: AsyncMutex::new(()),
            remote: Mutex::new(None),
            soloist: Mutex::new(None),
            soloist_queue: Mutex::new(Vec::new()),
            soloist_backend: AtomicBool::new(false),
            soloist_session: AtomicU64::new(0),
            changed: Notify::new(),
            visible: AtomicBool::new(true),
            enabled: AtomicBool::new(true),
            remote_generation: AtomicU64::new(0),
        }
    }
}

impl Core {
    fn owns_playback(&self) -> bool {
        self.remote.lock().is_some() || self.soloist_backend.load(Ordering::Relaxed)
    }

    fn snapshot(&self) -> Option<PlaybackState> {
        if let Some(remote) = self.remote.lock().as_ref() {
            let mut state = remote.state.clone();
            state.position_ms = remote.position();
            return Some(state);
        }
        self.soloist.lock().as_ref().map(|soloist| {
            let mut state = soloist.state.clone();
            state.position_ms = soloist.position();
            state
        })
    }

    fn apply_cache_marks(&self, reset: bool, removed: &[String], added: &[String]) {
        if !reset && removed.is_empty() && added.is_empty() { return; }
        let use_sets = added.len() + removed.len() > 4;
        let added_set: Option<HashSet<&str>> =
            use_sets.then(|| added.iter().map(String::as_str).collect());
        let removed_set: Option<HashSet<&str>> =
            use_sets.then(|| removed.iter().map(String::as_str).collect());
        let is_added = |id: &str| match &added_set {
            Some(set) => set.contains(id),
            None => added.iter().any(|item| item == id),
        };
        let is_removed = |id: &str| match &removed_set {
            Some(set) => set.contains(id),
            None => removed.iter().any(|item| item == id),
        };
        let cached = |track: &Track| {
            is_added(&track.id) || (!reset && track.cached && !is_removed(&track.id))
        };
        if let Some(remote) = self.remote.lock().as_mut() {
            if remote.state.queue.iter().any(|track| track.cached != cached(track)) {
                for track in Arc::make_mut(&mut remote.state.queue) { track.cached = cached(track); }
            }
            // These are one-shot wire lanes, not part of a remote snapshot.
            // Replaying an older positive lane could revive a later eviction.
            remote.state.cached_ids = None;
            remote.state.uncached_ids = None;
        }
        if let Some(soloist) = self.soloist.lock().as_mut() {
            if soloist.state.queue.iter().any(|track| track.cached != cached(track)) {
                for track in Arc::make_mut(&mut soloist.state.queue) { track.cached = cached(track); }
            }
            soloist.state.cached_ids = None;
            soloist.state.uncached_ids = None;
        }
    }

    fn publish_soloist<H: Host>(&self, host: &H) {
        let (state, include_queue, include_order) = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            soloist.rebase();
            let include_queue = soloist.published_queue != Some(soloist.state.queue_revision);
            let include_order = soloist.published_order != Some(soloist.state.order_revision);
            self.remote_generation.fetch_add(1, Ordering::Relaxed);
            soloist.published_queue = Some(soloist.state.queue_revision);
            soloist.published_order = Some(soloist.state.order_revision);
            (soloist.state.clone(), include_queue, include_order)
        };
        host.emit("state", PlaybackEvent::new(&state, include_queue, include_order));
        host.media(&state);
    }

    fn publish_soloist_transport<H: Host>(&self, host: &H) {
        let state = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            soloist.rebase();
            soloist.state.clone()
        };
        host.emit("state", json!({
            "playing": state.playing,
            "buffering": state.buffering,
            "position_ms": state.position_ms,
            "volume": state.volume,
            "shuffle": state.shuffle,
            "repeat": state.repeat,
            "error": state.error,
        }));
        host.media(&state);
    }

    fn ensure_soloist<H: Host>(&self, host: &H) {
        self.sync_soloist_session(host);
        if !self.soloist_backend.load(Ordering::Relaxed) || self.soloist.lock().is_some() {
            return;
        }
        let local = host.local_state();
        let mut guard = self.soloist.lock();
        if guard.is_none() {
            host.soloist_set_initial_volume(local.volume);
            *guard = Some(SoloistLocal::from_engine(local));
        }
    }

    fn sync_soloist_session<H: Host>(&self, host: &H) -> u64 {
        let current = host.soloist_session_id();
        // All callers hold `operation`, including the event watcher.
        if self.soloist_session.load(Ordering::Relaxed) != current {
            self.soloist_session.store(current, Ordering::Relaxed);
            let (changed, history_ev) = self
                .soloist
                .lock()
                .as_mut()
                .map_or((false, None), SoloistLocal::reset_session);
            if let Some(ev) = history_ev {
                host.record_soloist_history(ev);
            }
            if changed {
                self.publish_soloist_transport(host);
            }
            self.changed.notify_one();
        }
        current
    }

    async fn soloist_send<H: Host>(&self, host: &H, command: SoloistCommand) -> Result<(), String> {
        let session_id = self.soloist_session.load(Ordering::Relaxed);
        host.soloist_send(session_id, command).await
    }

    fn on_engine_state<H: Host>(&self, host: &H, engine_state: &PlaybackState) {
        if !self.soloist_backend.load(Ordering::Relaxed) || self.remote.lock().is_some() {
            return;
        }
        let (should_publish, history_ev) = {
            let mut guard = self.soloist.lock();
            if !self.soloist_backend.load(Ordering::Relaxed) {
                return;
            }
            let mut history_ev = None;
            let should_publish = if guard.is_none() {
                host.soloist_set_initial_volume(engine_state.volume);
                *guard = Some(SoloistLocal::from_engine(engine_state.clone()));
                true
            } else if let Some(soloist) = guard.as_mut() {
                let mut changed = false;
                if soloist.state.ready != engine_state.ready
                    || soloist.state.auth_state != engine_state.auth_state
                    || soloist.state.auth_url != engine_state.auth_url
                    || soloist.state.username != engine_state.username
                {
                    soloist.state.ready = engine_state.ready;
                    soloist.state.auth_state.clone_from(&engine_state.auth_state);
                    soloist.state.auth_url.clone_from(&engine_state.auth_url);
                    soloist.state.username.clone_from(&engine_state.username);
                    changed = true;
                }
                // Cold-start playback restore arrives after initial startup; adopt
                // the restored paused queue when Soloist has not played anything yet.
                if soloist.state.queue.is_empty()
                    && !engine_state.queue.is_empty()
                    && !soloist.state.playing
                    && soloist.loaded_row.is_none()
                {
                    let mut adopted = SoloistLocal::from_engine(engine_state.clone());
                    adopted.state.error.clone_from(&soloist.state.error);
                    host.soloist_set_initial_volume(adopted.state.volume);
                    *soloist = adopted;
                    changed = true;
                }
                // Logout or cache clear empties the local queue as well.
                if (matches!(engine_state.auth_state.as_str(), "logged_out" | "needs_login")
                    || engine_state.queue.is_empty())
                    && !soloist.state.queue.is_empty()
                {
                    history_ev = soloist.history_finalize(false);
                    *soloist = SoloistLocal::from_engine(engine_state.clone());
                    changed = true;
                }
                changed
            } else {
                false
            };
            (should_publish, history_ev)
        };
        if let Some(ev) = history_ev {
            host.record_soloist_history(ev);
        }
        if should_publish {
            self.publish_soloist(host);
        }
    }

    async fn set_soloist_backend<H: Host, T>(
        &self,
        host: &H,
        enabled: bool,
        persist: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let _operation = self.operation.lock().await;
        if self.soloist_backend.load(Ordering::Relaxed) == enabled {
            return persist.await;
        }
        let remote = self.remote.lock().is_some();
        if enabled {
            let local = host.local_state();
            if local.preview {
                return Err("Finish the track preview before switching playback engine".into());
            }
            let view = if remote { None } else { Some(host.engine(None).await?) };
            let before = view.as_ref().and_then(|view| view.state.as_ref()).unwrap_or(&local);
            let was_playing = before.playing;
            let needs_pause = before.current_index.is_some() && (was_playing || before.buffering);
            if needs_pause {
                host.pause_engine().await?;
            }
            let settings = match persist.await {
                Ok(settings) => settings,
                Err(error) => {
                    if needs_pause && was_playing {
                        if let Err(resume) = host.local(Action::Play).await {
                            return Err(format!("{error}; could not resume built-in playback: {resume}"));
                        }
                    }
                    return Err(error);
                }
            };
            let soloist = view.map(|view| {
                let base = if needs_pause { host.local_state() } else { view.state.unwrap_or(local) };
                host.soloist_set_initial_volume(base.volume);
                let mut soloist = SoloistLocal::from_engine(base);
                soloist.adopt_order(view.upcoming, view.priority_count, view.repeat_current_on_eof);
                soloist
            });
            {
                let mut guard = self.soloist.lock();
                *guard = soloist;
                self.soloist_backend.store(true, Ordering::Relaxed);
            }
            if !remote {
                self.publish_soloist(host);
            }
            self.changed.notify_one();
            return Ok(settings);
        }

        // Don't disturb the daemon or its queue if the preference cannot be saved.
        let settings = persist.await?;
        self.sync_soloist_session(host);
        let resume = {
            let mut guard = self.soloist.lock();
            self.soloist_backend.store(false, Ordering::Relaxed);
            guard.take().map(|mut soloist| {
                let needs_pause = soloist.loaded_row.is_some() || soloist.state.playing;
                let history_ev = soloist.history_finalize(false);
                (needs_pause, soloist.state.current_index, soloist.position(), history_ev)
            })
        };
        if let Some((_, _, _, Some(ev))) = &resume {
            host.record_soloist_history(ev.clone());
        }
        if let Some((true, _, _, _)) = resume {
            let _ = self.soloist_send(host, SoloistCommand::Pause).await;
        }
        self.remote_generation.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_one();
        if !remote {
            if let Some((_, Some(index), position_ms, _)) = resume {
                let _ = host.save_soloist_cursor(index, position_ms).await;
            }
            host.publish_local();
        }
        Ok(settings)
    }

    fn publish<H: Host>(&self, host: &H) {
        let (state, include_queue, include_order) = {
            let mut guard = self.remote.lock();
            let Some(remote) = guard.as_mut() else { return; };
            remote.rebase();
            let include_queue = remote.published_queue != Some(remote.state.queue_revision);
            let include_order = remote.published_order != Some(remote.state.order_revision);
            self.remote_generation.fetch_add(1, Ordering::Relaxed);
            remote.published_queue = Some(remote.state.queue_revision);
            remote.published_order = Some(remote.state.order_revision);
            remote.record_shown(true);
            (remote.state.clone(), include_queue, include_order)
        };
        host.emit("state", PlaybackEvent::new(&state, include_queue, include_order));
        host.media(&state);
    }

    /// Transport-only changes must not serialize a long queue or its order.
    fn publish_transport<H: Host>(&self, host: &H) {
        let state = {
            let mut guard = self.remote.lock();
            let Some(remote) = guard.as_mut() else { return; };
            remote.rebase();
            remote.record_shown(false);
            remote.state.clone()
        };
        host.emit("state", json!({ "playing": state.playing, "position_ms": state.position_ms, "volume": state.volume,
            "shuffle": state.shuffle, "repeat": state.repeat, "error": state.error }));
        host.media(&state);
    }

    /// A reading publishes only what it changed: a confirmed playhead is no
    /// news to the webview or the media session.
    fn publish_changed<H: Host>(&self, host: &H) {
        if self.remote.lock().as_ref().is_some_and(|remote| !remote.still_shown()) { self.publish(host); }
    }

    fn set_visible(&self, visible: bool, refresh: bool) {
        let was = self.visible.swap(visible, Ordering::Relaxed);
        // With devices off there is no device to read and nothing to wake.
        if !self.enabled.load(Ordering::Relaxed) { return; }
        // Coming back into view reads the device at once: a hidden, paused
        // window read nothing meanwhile.
        let refresh = visible && (refresh || !was);
        if refresh {
            if let Some(remote) = self.remote.lock().as_mut() { remote.refresh = true; }
        }
        if refresh || was != visible { self.changed.notify_one(); }
    }

    fn report_error<H: Host>(&self, host: &H, error: &str) {
        let remote = match self.remote.lock().as_mut() {
            Some(remote) => { remote.state.error = error.to_owned(); true }
            None => false,
        };
        let soloist = if !remote {
            match self.soloist.lock().as_mut() {
                Some(soloist) => { soloist.state.error = error.to_owned(); true }
                None => false,
            }
        } else {
            false
        };
        host.emit("playback-action-error", error);
        if remote {
            self.publish_transport(host);
            self.changed.notify_one();
        } else if soloist {
            self.publish_soloist_transport(host);
            self.changed.notify_one();
        }
    }

    fn suspend<H: Host>(&self, host: &H, error: &str) {
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.polling = false;
        }
        self.report_error(host, error);
    }

    async fn command<H: Host>(&self, host: &H, method: Method, endpoint: &str, query: &[(&str, String)], body: Option<Value>) -> Result<(), String> {
        let path = self.remote.lock().as_ref().ok_or(RELEASED)?.device_path(endpoint, query)?;
        host.spotify(method, path, body).await.map(drop)
    }

    async fn select<H: Host>(&self, host: &H, device_id: Option<String>) -> Result<(), String> {
        let _operation = self.operation.lock().await;
        let result = self.select_locked(host, device_id).await;
        if let Err(error) = &result { self.report_error(host, error); }
        // The watcher plans only for a device; a hand-back already woke it.
        if self.remote.lock().is_some() { self.changed.notify_one(); }
        result
    }

    async fn devices<H: Host>(&self, host: &H) -> Result<DeviceDiscovery, String> {
        let _operation = self.operation.lock().await;
        if !self.enabled.load(Ordering::Relaxed) { return Err(DEVICES_OFF.into()); }
        // The account-bound device grant must succeed before any LAN work.
        let devices = host.cloud_devices().await?;
        Ok(merge_devices(devices, host.discover_connect_devices().await))
    }

    async fn connect_device<H: Host>(&self, host: &H, device_id: &str) -> Result<Device, String> {
        if let Some(device) = host.cloud_devices().await?.into_iter().find(|device| device.id.as_deref() == Some(device_id)) {
            return Ok(device);
        }
        host.activate_connect_device(device_id).await
            .map_err(|error| format!("Could not activate the selected Spotify receiver: {error}"))?;
        tokio::time::timeout(CONNECT_VISIBILITY_TIMEOUT, async {
            loop {
                if let Some(device) = host.cloud_devices().await?.into_iter().find(|device| device.id.as_deref() == Some(device_id)) {
                    return Ok(device);
                }
                tokio::time::sleep(CONNECT_VISIBILITY_POLL).await;
            }
        }).await.map_err(|_| "The receiver was activated but did not become available on Spotify; check its network connection and refresh devices".to_owned())?
    }

    async fn select_locked<H: Host>(&self, host: &H, device_id: Option<String>) -> Result<(), String> {
        let Some(device_id) = device_id.filter(|id| !id.is_empty()) else {
            return self.return_local(host).await;
        };
        if !self.enabled.load(Ordering::Relaxed) { return Err(DEVICES_OFF.into()); }
        player_path(&device_id, "play", &[])?;
        let selected = self.remote.lock().as_ref().map(|remote| (remote.state.output_device_id == device_id, remote.kind(), remote.state.playing));
        if let Some((true, kind, _)) = selected {
            return if kind == Kind::Prepared { Ok(()) } else { self.sync(host).await };
        }
        let device = self.connect_device(host, &device_id).await?;
        if device.is_restricted { return Err("Spotify does not allow controlling this device".into()); }
        if let Some((_, kind, playing)) = selected {
            // Spotify moves its whole session — window, position and all.
            let play = playing && kind != Kind::Prepared;
            host.spotify(Method::PUT, "me/player".into(), Some(json!({ "device_ids": [device_id], "play": play }))).await?;
            {
                let mut guard = self.remote.lock();
                let remote = guard.as_mut().ok_or(RELEASED)?;
                remote.state.output_device_id = device_id;
                remote.state.output_device_name = device.name;
                remote.supports_volume = device.supports_volume;
                remote.state.volume = device.volume_percent.unwrap_or(remote.state.volume);
                if kind != Kind::Prepared { remote.expect(None, Some(play)); }
            }
            self.publish(host);
            return Ok(());
        }
        self.sync_soloist_session(host);
        let soloist_snapshot = {
            let mut guard = self.soloist.lock();
            guard.as_mut().map(|soloist| {
                soloist.rebase();
                let pos = soloist.state.position_ms;
                let was_playing = soloist.state.playing;
                let needs_pause = soloist.loaded_row.is_some() || was_playing;
                let index = soloist.state.current_index;
                let pause_ev = soloist.history_pause();
                soloist.state.playing = false;
                soloist.state.buffering = false;
                (soloist.state.clone(), was_playing, needs_pause, index, pos, pause_ev)
            })
        };
        let (mut state, was_playing) = if let Some((st, was_playing, needs_pause, index, pos, pause_ev)) = soloist_snapshot {
            if let Some(ev) = pause_ev {
                host.record_soloist_history(ev);
            }
            if needs_pause {
                let _ = self.soloist_send(host, SoloistCommand::Pause).await;
            }
            if let Some(index) = index {
                let _ = host.engine(Some(EngineOp::Cursor { index, position_ms: pos, preserve_playlist: false })).await;
            }
            (st, was_playing)
        } else {
            let st = host.local_state();
            if st.preview { return Err("Return to This computer and finish the track preview before selecting another output".into()); }
            let playing = st.playing;
            // Await the actual engine pause before any remote transfer or start.
            host.pause_engine().await?;
            (st, playing)
        };
        host.spotify(Method::PUT, "me/player".into(), Some(json!({ "device_ids": [device_id], "play": false }))).await?;
        let view = host.engine(None).await?;
        if let Some(mut soloist) = self.soloist.lock().take() {
            if let Some(ev) = soloist.history_finalize(false) {
                host.record_soloist_history(ev);
            }
        }
        state.output_device_id = device_id;
        state.output_device_name = device.name;
        state.volume = device.volume_percent.unwrap_or(state.volume);
        state.buffering = false;
        state.playing = false;
        state.playback_speed = 1.0;
        state.audible_playback_speed = 1.0;
        state.error.clear();
        let position_ms = state.position_ms;
        let mut remote = Remote::new(state, device.supports_volume);
        remote.adopt_engine(view);
        remote.show_row(remote.anchor);
        remote.set_order(remote.plan.clone());
        let current = remote.anchor;
        if current.is_none() {
            // Nothing local to hand over: show what the device plays.
            remote.mode = Mode::Foreign;
            remote.polling = true;
        }
        *self.remote.lock() = Some(remote);
        self.publish(host);
        match current {
            Some(current) if was_playing => self.start(host, current, position_ms).await,
            Some(_) => Ok(()),
            None => self.sync(host).await,
        }
    }

    async fn return_local<H: Host>(&self, host: &H) -> Result<(), String> {
        let Some(kind) = self.remote.lock().as_ref().map(Remote::kind) else { return Ok(()); };
        // Returning is deliberately paused, never an automatic local fallback.
        let needs_pause = kind != Kind::Prepared || self.remote.lock().as_ref().is_some_and(|remote| remote.pause_dirty || remote.start_intent.is_some());
        let stopped = if needs_pause { self.command(host, Method::PUT, "pause", &[], None).await } else { Ok(()) };
        let Some(remote) = self.remote.lock().take() else { return Ok(()); };
        self.remote_generation.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_one();
        // Resume here where the device was only if it played the engine's
        // order. Anything the phone started leaves the local queue alone.
        let resume = match (&remote.mode, remote.state.current_index) {
            (Mode::Owned(_), Some(row)) => Some((row, remote.position())),
            _ => None,
        };
        let soloist_active = self.soloist_backend.load(Ordering::Relaxed);
        let mut restored = match resume {
            Some((index, position_ms)) => host.engine(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: false })).await.map(Some),
            None if soloist_active => host.engine(None).await.map(Some),
            None => Ok(None),
        };
        if soloist_active {
            let view = restored.as_mut().ok().and_then(Option::take);
            let (base, order) = match view {
                Some(EngineView { state, upcoming, priority_count, repeat_current_on_eof }) =>
                    (state, Some((upcoming, priority_count, repeat_current_on_eof))),
                None => (None, None),
            };
            let mut soloist = SoloistLocal::from_engine(base.unwrap_or_else(|| host.local_state()));
            if let Some((upcoming, priority_count, repeat_current_on_eof)) = order {
                soloist.adopt_order(upcoming, priority_count, repeat_current_on_eof);
            }
            *self.soloist.lock() = Some(soloist);
            self.publish_soloist(host);
        } else if resume.is_none() || restored.is_err() {
            // A restore publishes the engine's own state through the normal path.
            host.publish_local();
        }
        restored.map(drop)?;
        stopped.map_err(|error| format!("Could not pause the previous output: {error}. Stop it in Spotify before resuming here."))
    }

    async fn disconnect<H: Host>(&self, host: &H) {
        let _operation = self.operation.lock().await;
        if let Err(error) = self.return_local(host).await { self.report_error(host, &error); }
        if self.soloist_backend.load(Ordering::Relaxed) {
            self.sync_soloist_session(host);
            let needs_pause = self.soloist.lock().as_ref().is_some_and(|s| s.loaded_row.is_some() || s.state.playing);
            if needs_pause {
                let _ = self.soloist_send(host, SoloistCommand::Pause).await;
            }
            let history_ev = self.soloist.lock().as_mut().and_then(|soloist| {
                soloist.state.playing = false;
                soloist.state.buffering = false;
                soloist.loaded_row = None;
                soloist.prequeued = None;
                soloist.start = None;
                soloist.history_finalize(false)
            });
            if let Some(ev) = history_ev {
                host.record_soloist_history(ev);
            }
            self.publish_soloist(host);
        }
    }

    /// Off is set before the hand-back, under the same operation lock, so no
    /// selection can slip in between; the hand-back itself is `disconnect`'s.
    async fn set_enabled<H: Host>(&self, host: &H, enabled: bool) {
        let _operation = self.operation.lock().await;
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled { return; }
        if let Err(error) = self.return_local(host).await { self.report_error(host, &error); }
    }

    async fn run<H: Host>(&self, host: &H, action: Action) -> Result<(), String> {
        let operation = self.operation.lock().await;
        let kind = self.remote.lock().as_ref().map(Remote::kind);
        if kind == Some(Kind::Foreign) {
            let foreign_tracks = match &action {
                Action::Add(track, _) => Some(std::slice::from_ref(track)),
                Action::AddBatch(tracks, _, _) => Some(tracks.as_slice()),
                _ => None,
            };
            if let Some(tracks) = foreign_tracks {
                let result = self.queue_on_spotify_unlocked(host, operation, tracks).await;
                let _operation = self.operation.lock().await;
                let current_kind = self.remote.lock().as_ref().map(Remote::kind);
                self.finish_operation(host, current_kind, &result);
                return result;
            }
        }
        let result = match kind {
            // Held under the operation lock, so early commands keep their order.
            None => match host.startup_restored().await {
                Err(error) => Err(error),
                Ok(()) if self.soloist_backend.load(Ordering::Relaxed) => self.run_soloist(host, action).await,
                Ok(()) => host.local(action).await,
            },
            Some(kind) => self.run_remote(host, kind, action).await,
        };
        if kind.is_none() && self.soloist_backend.load(Ordering::Relaxed) {
            if let Err(error) = &result {
                self.report_error(host, error);
            } else {
                let cleared = self.soloist.lock().as_mut().is_some_and(|s| {
                    if s.state.error.is_empty() { return false; }
                    s.state.error.clear();
                    true
                });
                if cleared { self.publish_soloist_transport(host); }
                self.changed.notify_one();
            }
        } else {
            self.finish_operation(host, kind, &result);
        }
        result
    }

    fn finish_operation<H: Host, T>(&self, host: &H, kind: Option<Kind>, result: &Result<T, String>) {
        if let Err(error) = result { self.report_error(host, error); }
        else if kind.is_some() {
            let recovered = self.remote.lock().as_mut().is_some_and(|remote| {
                let unapplied = remote.start_intent.is_some() || remote.repeat_dirty || remote.pause_dirty
                    || matches!(&remote.mode, Mode::Owned(window) if window.stale);
                if remote.state.error.is_empty() || unapplied { return false; }
                remote.state.error.clear();
                true
            });
            if recovered { self.publish_transport(host); }
        }
        if kind.is_some() { self.changed.notify_one(); }
    }

    async fn play_playlist_row<H: Host>(
        &self,
        host: &H,
        selection: PlaylistRows<Vec<Track>>,
        index: usize,
        context: &str,
        start: PlaylistRowStart,
    ) -> Result<Option<PlayedPlaylistRow>, String> {
        let _operation = self.operation.lock().await;
        let target = {
            let guard = self.remote.lock();
            if let Some(remote) = guard.as_ref() {
                // The phone may now own a different queue even when the paused
                // engine still holds precisely the rows the last click sent.
                if let PlaylistRows::Reuse(receipt) = &selection {
                    if remote.kind() == Kind::Foreign || receipt.revision != remote.engine_revision
                        || !remote.state.queue.get(index).is_some_and(remote_playable) {
                        return Ok(None);
                    }
                }
                Some((remote.kind(), remote.state.output_device_id.clone()))
            } else { None }
        };
        if target.is_none() {
            if let Err(error) = host.startup_restored().await {
                self.report_error(host, &error);
                return Err(error);
            }
        }
        let soloist_local = target.is_none() && self.soloist_backend.load(Ordering::Relaxed);
        if soloist_local {
            return self.play_soloist_playlist_row(host, selection, index, context, start).await;
        }
        let result = async {
            if target.is_some() {
                if start.force_shuffle {
                    return Err("Starting a fresh local shuffle requires This computer".into());
                }
                if let PlaylistRows::Rows(rows) = &selection {
                    validate_remote_track(rows.get(index).ok_or("queue index is out of range")?)?;
                }
            }
            let output = target.as_ref().map_or("", |(_, id)| id.as_str());
            let reused = matches!(&selection, PlaylistRows::Reuse(_));
            let Some(mut played) = host
                .playlist_row(selection, index, context, output, start)
                .await?
            else {
                return Ok(None);
            };
            if target.is_some() {
                let view = host.engine(None).await?;
                if !view.state.as_ref().is_some_and(|state| state.queue_revision == played.queue_revision) {
                    if reused { return Ok(None); }
                    return Err("The engine queue changed before the Spotify device could start".into());
                }
                self.start_installed_queue(host, view, false).await?;
                played.queue_revision = self.remote.lock().as_ref().ok_or(RELEASED)?.state.queue_revision;
            }
            Ok(Some(played))
        }.await;
        // A miss did not act on the output, clear an error or wake its watcher.
        if !matches!(result, Ok(None)) {
            self.finish_operation(host, target.map(|(kind, _)| kind), &result);
        }
        result
    }

    async fn run_remote<H: Host>(&self, host: &H, kind: Kind, action: Action) -> Result<(), String> {
        let foreign = kind == Kind::Foreign;
        match action {
            Action::Speed(_) | Action::Preview(..) | Action::RestorePreview(_) => Err(LOCAL_ONLY.into()),
            Action::ResumePlaylistQueue(..) | Action::PlayOnlyTrack(..) =>
                Err("Resume queue and Play only this song require This computer".into()),
            Action::Volume(percent) => self.volume(host, percent).await,
            Action::Seek(position_ms) => self.seek(host, kind, position_ms).await,
            Action::Pause => self.pause(host, kind).await,
            Action::Play => self.play(host, kind).await,
            Action::Toggle => self.toggle_remote(host, kind).await,
            Action::Next => self.next(host, kind).await,
            Action::Previous => self.previous(host, kind).await,
            Action::Shuffle(enabled) if foreign => self.foreign_setting(host, "shuffle", enabled.to_string()).await,
            Action::Shuffle(enabled) => self.edit(host, kind, EngineOp::Shuffle(enabled)).await,
            Action::Repeat(mode) => {
                if !matches!(mode.as_str(), "off" | "context" | "track") { return Err("invalid repeat mode".into()); }
                if foreign { self.foreign_setting(host, "repeat", mode).await } else { self.edit(host, kind, EngineOp::Repeat(&mode)).await }
            }
            Action::Queue(queue, index, context, automatic, paused) => self.play_queue(host, queue, index, context, automatic, paused).await,
            Action::Index(index) if foreign => self.play_foreign_row(host, index).await,
            Action::Index(index) => self.jump(host, index).await,
            Action::Add(_, _) | Action::AddBatch(_, _, _) if foreign => unreachable!("foreign queue additions run unlocked in Core::run"),
            Action::Add(track, context) => self.edit(host, kind, EngineOp::Add(&track, &context)).await,
            Action::AddBatch(tracks, _, _) if tracks.is_empty() => Ok(()),
            Action::AddBatch(tracks, context, background) => self.edit(host, kind, EngineOp::AddBatch(&tracks, &context, background)).await,
            Action::PlayNext(_, _) | Action::PlayNextBatch(_, _) if foreign => Err(FOREIGN_QUEUE.into()),
            Action::PlayNext(track, context) => self.edit(host, kind, EngineOp::PlayNext(&track, &context)).await,
            Action::PlayNextBatch(tracks, _) if tracks.is_empty() => Ok(()),
            Action::PlayNextBatch(tracks, context) => self.edit(host, kind, EngineOp::PlayNextBatch(&tracks, &context)).await,
            Action::Remove(_) | Action::RemoveBatch(_) | Action::Move(..) | Action::MoveUpcoming(..) | Action::ClearUpcoming(_) if foreign => Err(FOREIGN_QUEUE.into()),
            Action::Remove(index) => self.edit(host, kind, EngineOp::Remove(index)).await,
            Action::RemoveBatch(indices) if indices.is_empty() => Ok(()),
            Action::RemoveBatch(indices) => self.edit(host, kind, EngineOp::RemoveBatch(&indices)).await,
            Action::Move(from, to) => self.edit(host, kind, EngineOp::Move(from, to)).await,
            Action::MoveUpcoming(from, to, target_priority) => {
                self.edit(host, kind, EngineOp::MoveUpcoming(from, to, target_priority)).await
            }
            Action::ClearUpcoming(priority_only) => self.edit(host, kind, EngineOp::ClearUpcoming(priority_only)).await,
        }
    }

    async fn volume<H: Host>(&self, host: &H, percent: u8) -> Result<(), String> {
        if percent > 100 { return Err("volume percent must be between 0 and 100".into()); }
        if !self.remote.lock().as_ref().is_some_and(|remote| remote.supports_volume) {
            return Err("This Spotify device does not support remote volume control".into());
        }
        self.command(host, Method::PUT, "volume", &[("volume_percent", percent.to_string())], None).await?;
        if let Some(remote) = self.remote.lock().as_mut() { remote.state.volume = percent; }
        self.publish_transport(host);
        Ok(())
    }

    async fn seek<H: Host>(&self, host: &H, kind: Kind, position_ms: u32) -> Result<(), String> {
        let duration = self.remote.lock().as_ref().map_or(0, |remote| remote.state.duration_ms);
        let position_ms = if duration == 0 { position_ms } else { position_ms.min(duration) };
        let staged = kind == Kind::Prepared || self.remote.lock().as_ref().is_some_and(|remote| remote.start_intent.is_some());
        if !staged {
            self.command(host, Method::PUT, "seek", &[("position_ms", position_ms.to_string())], None).await?;
        }
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.state.position_ms = position_ms;
            remote.anchored = Instant::now();
            if let Some(intent) = remote.start_intent.as_mut() { intent.position_ms = position_ms; }
            if !staged {
                remote.expect(Some(remote.state.current_uri.clone()), None);
                if let Some(pending) = remote.pending.as_mut() { pending.position_ms = Some(position_ms); }
            }
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn pause<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        let needs_pause = kind != Kind::Prepared || self.remote.lock().as_ref().is_some_and(|remote| remote.start_intent.is_some());
        if needs_pause { self.command(host, Method::PUT, "pause", &[], None).await?; }
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.start_intent = None;
            remote.rebase();
            remote.state.playing = false;
            // A staged queue with its start cancelled has nothing left to watch.
            if kind != Kind::Prepared { remote.expect(None, Some(false)); } else { remote.polling = remote.pause_dirty; }
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn play<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        let (current, position_ms, stale) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let stale = matches!(&remote.mode, Mode::Owned(window) if window.stale);
            (remote.state.current_index, remote.state.position_ms, stale)
        };
        if kind == Kind::Prepared || stale {
            return self.start(host, current.ok_or("No track is selected")?, position_ms).await;
        }
        self.command(host, Method::PUT, "play", &[], None).await?;
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.rebase();
            remote.state.playing = true;
            remote.expect(None, Some(true));
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn toggle_remote<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        let (device, pending_intent) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let intent = if remote.start_intent.is_some() {
                Some(true)
            } else if kind == Kind::Prepared {
                Some(false)
            } else {
                remote.pending.as_ref().filter(|pending| pending.since.elapsed() < GRACE)
                    .and_then(|pending| pending.playing)
            };
            (remote.state.output_device_id.clone(), intent)
        };
        // Hidden paused devices aren't polled. Resolve the toggle on demand,
        // but preserve unconfirmed intent while Spotify applies our own command.
        let playing = match pending_intent {
            Some(playing) => playing,
            None => Self::read_selected_player(host, &device).await?.is_some_and(|player| player.is_playing),
        };
        if playing { self.pause(host, kind).await } else { self.play(host, kind).await }
    }

    async fn next<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        if kind == Kind::Foreign {
            self.command(host, Method::POST, "next", &[], None).await?;
            if let Some(remote) = self.remote.lock().as_mut() {
                // The phone's queue is shown in Spotify's order: its next row is due.
                let next = remote.state.current_index.and_then(|row| remote.state.queue.get(row + 1)).map(|track| track.uri.clone());
                remote.expect(next, None);
            }
            return Ok(());
        }
        let (current, step) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let step = match &remote.mode {
                Mode::Owned(window) if !window.stale => window.rows.get(window.at + 1).copied().flatten()
                    .map(|row| (row, window.uris[window.at + 1].clone())),
                _ => None,
            };
            (remote.state.current_index, step)
        };
        let Some(current) = current else { return Ok(()); };
        let Some((row, uri)) = step else {
            // Nothing staged next on the device: send the order from the next row.
            let order = self.order(host, Some(current), current).await?;
            return match order.first() {
                Some(&next) => self.start(host, next, 0).await,
                None => self.finish(host).await,
            };
        };
        self.command(host, Method::POST, "next", &[], None).await?;
        {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            let duplicate = remote.state.current_uri == uri;
            if let Mode::Owned(window) = &mut remote.mode { window.at += 1; }
            remote.consumed.insert(row);
            remote.show_row(Some(row));
            remote.state.position_ms = 0;
            remote.state.playing = true;
            remote.anchored = Instant::now();
            // Devices differ on whether a skip while paused resumes; the
            // reading settles that.
            remote.expect(Some(uri), None);
            if duplicate {
                if let Some(pending) = remote.pending.as_mut() { pending.position_ms = Some(0); }
            }
        }
        self.show_order(host, row).await
    }

    async fn previous<H: Host>(&self, host: &H, kind: Kind) -> Result<(), String> {
        if kind == Kind::Foreign {
            self.command(host, Method::POST, "previous", &[], None).await?;
            if let Some(remote) = self.remote.lock().as_mut() { remote.expect(None, None); }
            return Ok(());
        }
        let (current, back) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let back = match &remote.mode {
                Mode::Owned(window) if !window.stale => Some((remote.position() < 3000 && window.at > 0)
                    .then(|| window.rows[window.at - 1].map(|row| (row, window.uris[window.at - 1].clone()))).flatten()),
                _ => None,
            };
            (remote.state.current_index, back)
        };
        let current = current.ok_or("No track is selected")?;
        // Nothing earlier on the device (or nothing sent yet): restart this row.
        let Some(back) = back else { return self.start(host, current, 0).await; };
        self.command(host, Method::POST, "previous", &[], None).await?;
        let row = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            let row = match back {
                Some((row, uri)) => {
                    // Spotify's Previous steps back once this item is under 3 s in.
                    if let Mode::Owned(window) = &mut remote.mode { window.at -= 1; }
                    remote.consumed.remove(&current);
                    remote.show_row(Some(row));
                    remote.expect(Some(uri), None);
                    row
                }
                None => {
                    let uri = remote.state.current_uri.clone();
                    remote.expect(Some(uri), None);
                    current
                }
            };
            remote.state.position_ms = 0;
            remote.state.playing = true;
            remote.anchored = Instant::now();
            row
        };
        self.show_order(host, row).await
    }

    /// Publishes the order from the device's row after Spotify moved there
    /// on its own; the window itself is checked by the next reconciliation.
    async fn show_order<H: Host>(&self, host: &H, row: usize) -> Result<(), String> {
        self.reanchor(host, row, self.snapshot().map_or(0, |state| state.position_ms)).await?;
        let order = self.order(host, Some(row), row).await?;
        if let Some(remote) = self.remote.lock().as_mut() { remote.set_order(order); }
        self.publish(host);
        Ok(())
    }

    /// The order ran out: stop, and let the next Play start the last row again.
    async fn finish<H: Host>(&self, host: &H) -> Result<(), String> {
        let playing = self.remote.lock().as_ref().is_some_and(|remote| remote.state.playing);
        if playing { self.command(host, Method::PUT, "pause", &[], None).await?; }
        {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            remote.start_intent = None;
            remote.state.playing = false;
            remote.state.position_ms = 0;
            remote.anchored = Instant::now();
            remote.set_order(Vec::new());
            if let Mode::Owned(window) = &mut remote.mode { window.stale = true; }
            if playing { remote.expect(None, Some(false)); }
        }
        self.publish(host);
        Ok(())
    }

    async fn jump<H: Host>(&self, host: &H, index: usize) -> Result<(), String> {
        {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            validate_remote_track(remote.state.queue.get(index).ok_or("queue index is out of range")?)?;
        }
        self.start(host, index, 0).await
    }

    async fn play_queue<H: Host>(&self, host: &H, queue: Vec<Track>, index: usize, context: String, automatic: bool, paused: bool) -> Result<(), String> {
        if queue.is_empty() {
            let view = host.engine(Some(EngineOp::Restore { queue: &queue, index: 0, position_ms: 0, context: &context, automatic: false })).await?;
            {
                let mut guard = self.remote.lock();
                let remote = guard.as_mut().ok_or(RELEASED)?;
                let needs_pause = remote.kind() != Kind::Prepared || remote.pause_dirty || remote.start_intent.is_some();
                remote.adopt_engine(view);
                remote.show_row(None);
                remote.set_order(Vec::new());
                remote.state.position_ms = 0;
                remote.state.playing = false;
                remote.mode = Mode::Prepared;
                remote.pending = None;
                remote.start_intent = None;
                remote.pause_dirty = needs_pause;
                remote.polling = needs_pause;
            }
            self.publish(host);
            self.apply_pause(host).await?;
            return Ok(());
        }
        if index >= queue.len() { return Err("queue index is out of range".into()); }
        let index = if automatic {
            let excluded = host.exclusions(&context).await?;
            (index..queue.len()).chain(0..index)
                .find(|&row| remote_playable(&queue[row]) && !excluded.contains(&queue[row].id))
                .ok_or("No eligible tracks remain for automatic playback")?
        } else { index };
        validate_remote_track(&queue[index])?;
        let view = host.engine(Some(EngineOp::Restore { queue: &queue, index, position_ms: 0, context: &context, automatic })).await?;
        self.start_installed_queue(host, view, paused).await
    }

    async fn start_installed_queue<H: Host>(&self, host: &H, view: EngineView, paused: bool) -> Result<(), String> {
        let current = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            // A paused start stages the queue the way a paused selection does:
            // the device only has to stop what it was playing.
            let needs_pause = remote.kind() != Kind::Prepared || remote.pause_dirty || remote.start_intent.is_some();
            remote.adopt_engine(view);
            remote.consumed.clear();
            // Old URIs remain on the device until the write succeeds, but they
            // no longer name any occurrence in this replacement queue.
            if let Mode::Owned(window) = &mut remote.mode {
                window.rows.fill(None);
                window.stale = true;
            }
            remote.pending = None;
            remote.show_row(remote.anchor);
            remote.state.position_ms = 0;
            remote.state.playing = false;
            remote.anchored = Instant::now();
            remote.set_order(remote.plan.clone());
            if paused {
                remote.mode = Mode::Prepared;
                remote.start_intent = None;
                remote.pause_dirty = needs_pause;
                remote.polling = needs_pause;
            }
            remote.anchor
        };
        if paused {
            self.publish(host);
            return self.apply_pause(host).await;
        }
        // Either way publishes once, with the state Spotify's answer settles.
        match current {
            Some(current) => self.start(host, current, 0).await,
            None => self.finish(host).await,
        }
    }

    /// Commit the device's occurrence to the canonical engine queue. The engine
    /// consumes upcoming draws/history without replacing any rows.
    async fn reanchor<H: Host>(&self, host: &H, index: usize, position_ms: u32) -> Result<(), String> {
        let view = host.engine(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: false })).await?;
        let mut guard = self.remote.lock();
        let remote = guard.as_mut().ok_or(RELEASED)?;
        remote.adopt_engine(view);
        remote.consumed.clear();
        Ok(())
    }

    /// The engine's order from the device's row (or, after that row was
    /// removed, from where it was). Re-anchors when the engine's own order
    /// cannot answer.
    async fn order<H: Host>(&self, host: &H, current: Option<usize>, cut: usize) -> Result<Vec<usize>, String> {
        let position_ms = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            match remote.order_from(current, cut) {
                Some(order) if !(order.is_empty() && remote.lap_spent(current)) => return Ok(order),
                _ => if current.is_some() { remote.position() } else { 0 },
            }
        };
        self.reanchor(host, current.unwrap_or(cut), position_ms).await?;
        let guard = self.remote.lock();
        Ok(guard.as_ref().ok_or(RELEASED)?.order_from(current, cut).unwrap_or_default())
    }

    /// Starts the engine's order on the device at `current`.
    async fn start<H: Host>(&self, host: &H, current: usize, position_ms: u32) -> Result<(), String> {
        self.start_from(host, current, position_ms, Instant::now()).await
    }

    /// Starts, or retries, a selection made at `since`. It publishes once,
    /// when Spotify has answered: playing, or the staged row with the intent
    /// kept for retry. A play button that showed paused while the request was
    /// out would flicker on every start.
    async fn start_from<H: Host>(&self, host: &H, current: usize, position_ms: u32, since: Instant) -> Result<(), String> {
        {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            validate_remote_track(remote.state.queue.get(current).ok_or("queue index is out of range")?)?;
            remote.start_intent = Some(StartIntent { current, position_ms, since });
            remote.pending = None;
            remote.show_row(Some(current));
            remote.state.position_ms = position_ms;
            remote.state.playing = false;
            remote.anchored = Instant::now();
            remote.polling = true;
            if let Mode::Owned(window) = &mut remote.mode { window.stale = true; }
        }
        let result = self.send_start(host, current, position_ms).await;
        self.publish(host);
        result
    }

    /// Spotify's own shuffle and repeat go out of the way first unless the
    /// router already owns the device.
    async fn send_start<H: Host>(&self, host: &H, current: usize, position_ms: u32) -> Result<(), String> {
        if self.remote.lock().as_ref().is_some_and(|remote| remote.anchor != Some(current)) {
            self.reanchor(host, current, position_ms).await?;
        }
        let order = self.order(host, Some(current), current).await?;
        let (configure, tail) = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            remote.consumed.insert(current);
            let configure = (remote.kind() != Kind::Owned).then(|| (
                remote.device_path("shuffle", &[("state", "false".into())]),
                remote.device_path("repeat", &[("state", remote.spotify_repeat().into())]),
            ));
            let tail = remote.window_tail(&order);
            remote.set_order(order);
            (configure, tail)
        };
        if let Some((shuffle, repeat)) = configure {
            host.spotify(Method::PUT, shuffle?, None).await?;
            host.spotify(Method::PUT, repeat?, None).await?;
        }
        self.send_window(host, current, tail, position_ms).await
    }

    /// Hands Spotify the device's row followed by `tail`, resuming at
    /// `position_ms`: a brief rebuffer, never a restart from 0.
    async fn send_window<H: Host>(&self, host: &H, current: usize, tail: Vec<usize>, position_ms: u32) -> Result<(), String> {
        let (path, uris) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            validate_remote_track(remote.state.queue.get(current).ok_or("queue index is out of range")?)?;
            let uris: Vec<String> = std::iter::once(current).chain(tail.iter().copied())
                .map(|row| remote.state.queue[row].uri.clone()).collect();
            (remote.device_path("play", &[])?, uris)
        };
        host.spotify(Method::PUT, path, Some(json!({ "uris": uris, "offset": { "position": 0 }, "position_ms": position_ms }))).await?;
        let mut guard = self.remote.lock();
        let remote = guard.as_mut().ok_or(RELEASED)?;
        let uri = uris[0].clone();
        remote.mode = Mode::Owned(Window {
            rows: std::iter::once(Some(current)).chain(tail.into_iter().map(Some)).collect(),
            uris,
            at: 0,
            stale: false,
            expired: false,
        });
        remote.show_row(Some(current));
        remote.state.playing = true;
        remote.state.position_ms = position_ms;
        remote.state.error.clear();
        remote.failures = 0;
        remote.pause_dirty = false;
        remote.anchored = Instant::now();
        remote.expect(Some(uri), Some(true));
        remote.start_intent = None;
        Ok(())
    }

    /// Applies a queue edit to the engine and carries the device through it:
    /// Spotify hears a new window only when what it holds no longer matches.
    async fn edit<H: Host>(&self, host: &H, kind: Kind, op: EngineOp<'_>) -> Result<(), String> {
        let remap = match &op {
            EngineOp::Remove(row) => Remap::Remove(*row),
            EngineOp::RemoveBatch(indices) => Remap::remove_many(indices),
            EngineOp::Move(from, to) => Remap::Move(*from, *to),
            EngineOp::MoveUpcoming(..) | EngineOp::ClearUpcoming(_) => Remap::FromEngine,
            _ => Remap::Keep,
        };
        let needs_pre_anchor = matches!(
            op,
            EngineOp::PlayNext(..)
                | EngineOp::PlayNextBatch(..)
                | EngineOp::Add(..)
                | EngineOp::AddBatch(..)
                | EngineOp::Remove(_)
                | EngineOp::RemoveBatch(..)
                | EngineOp::Move(..)
                | EngineOp::MoveUpcoming(..)
                | EngineOp::ClearUpcoming(_)
        );
        if kind == Kind::Owned && needs_pre_anchor {
            let sync_cursor = {
                let guard = self.remote.lock();
                let remote = guard.as_ref().ok_or(RELEASED)?;
                remote
                    .state
                    .current_index
                    .filter(|&cur| remote.anchor != Some(cur))
                    .map(|cur| (cur, remote.position()))
            };
            if let Some((cur, position_ms)) = sync_cursor {
                self.reanchor(host, cur, position_ms).await?;
            }
        }
        // Toggling shuffle replaces the bag of draws; repeat keeps it.
        let new_draw = matches!(op, EngineOp::Shuffle(_));
        let shuffling_on = matches!(op, EngineOp::Shuffle(true));
        let (before, repeat_before, prev_engine_rev) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            (remote.state.current_index, remote.spotify_repeat(), remote.engine_revision)
        };
        let view = host.engine(Some(op)).await?;
        let (current, removed, anchor, position_ms, repeat_after) = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            remote.adopt_engine(view);
            let rows_changed = remote.engine_revision != prev_engine_rev;
            if let Some(mut intent) = remote.start_intent.take() {
                if matches!(remap, Remap::FromEngine) {
                    if let Some(current) = remote.anchor {
                        intent.current = current;
                        remote.start_intent = Some(intent);
                    }
                } else if let Some(current) = remap.apply(intent.current) {
                    intent.current = current;
                    remote.start_intent = Some(intent);
                } else if let Some(current) = remote.anchor {
                    intent.current = current;
                    intent.position_ms = 0;
                    remote.start_intent = Some(intent);
                }
            }
            if kind == Kind::Prepared {
                // Nothing plays there yet: the view is the engine's own. Its
                // replacement for a removed current row starts from 0.
                if before.is_some_and(|row| remap.removes(row)) { remote.state.position_ms = 0; }
                remote.show_row(remote.anchor);
                remote.set_order(remote.plan.clone());
                drop(guard);
                self.publish(host);
                return Ok(());
            }
            let current = if matches!(remap, Remap::FromEngine) {
                remote.anchor
            } else {
                before.and_then(|row| remap.apply(row))
            };
            remote.consumed = if new_draw || matches!(remap, Remap::FromEngine) {
                HashSet::new()
            } else {
                remote.consumed.iter().filter_map(|row| remap.apply(*row)).collect()
            };
            if let Mode::Owned(window) = &mut remote.mode {
                if matches!(remap, Remap::FromEngine) {
                    if rows_changed {
                        window.rows.fill(None);
                    }
                    window.stale = true;
                } else {
                    for row in &mut window.rows { *row = row.and_then(|row| remap.apply(row)); }
                }
            }
            remote.show_row(current);
            let removed = before.filter(|&row| current.is_none() && remap.removes(row));
            remote.repeat_dirty |= remote.spotify_repeat() != repeat_before;
            (current, removed, remote.anchor, remote.position(), remote.spotify_repeat())
        };
        self.publish(host);
        if shuffling_on && current.is_some() && anchor != current {
            // A new shuffle draw has to leave out the row the device plays.
            self.reanchor(host, current.unwrap_or_default(), position_ms).await?;
        }
        if repeat_after != repeat_before { self.apply_repeat(host).await?; }
        if let Some(cut) = removed {
            // The device's row is gone: continue where the engine order resumes.
            let order = self.order(host, None, cut).await?;
            let playing = self.remote.lock().as_ref().is_some_and(|remote| remote.state.playing);
            return match order.first().copied() {
                Some(next) if playing => self.start(host, next, 0).await,
                Some(next) => {
                    if let Some(remote) = self.remote.lock().as_mut() {
                        remote.consumed.insert(next);
                        remote.show_row(Some(next));
                        remote.state.position_ms = 0;
                        remote.set_order(order[1..].to_vec());
                        if let Mode::Owned(window) = &mut remote.mode { window.stale = true; }
                    }
                    self.publish(host);
                    Ok(())
                }
                None => self.finish(host).await,
            };
        }
        let Some(current) = current else {
            self.publish(host);
            return Ok(());
        };
        let order = self.order(host, Some(current), current).await?;
        self.settle(host, current, order).await
    }

    async fn eligibility_changed<H: Host>(&self, host: &H) {
        let _operation = self.operation.lock().await;
        let kind = self.remote.lock().as_ref().map(Remote::kind);
        if kind.is_none() && self.soloist_backend.load(Ordering::Relaxed) {
            self.ensure_soloist(host);
            if let Ok(view) = host.engine(None).await {
                if let Some(soloist) = self.soloist.lock().as_mut() {
                    soloist.adopt_view(view, Remap::Keep);
                }
                self.publish_soloist(host);
                self.changed.notify_one();
            }
            return;
        }
        if !matches!(kind, Some(Kind::Prepared | Kind::Owned)) { return; }
        let result: Result<(), String> = async {
            let view = host.engine(None).await?;
            let current = {
                let mut guard = self.remote.lock();
                let remote = guard.as_mut().ok_or(RELEASED)?;
                remote.adopt_engine(view);
                remote.state.current_index
            };
            if let Some(current) = current {
                let order = self.order(host, Some(current), current).await?;
                self.settle(host, current, order).await?;
            }
            Ok(())
        }.await;
        if let Err(error) = &result {
            // The engine kept the change: a stale window sends it on the next
            // reconciliation, or on Play.
            if let Some(Mode::Owned(window)) = self.remote.lock().as_mut().map(|remote| &mut remote.mode) { window.stale = true; }
            self.report_error(host, error);
        }
        self.changed.notify_one();
    }

    /// Publish canonical edits even if the Spotify write fails. A stale window
    /// keeps ownership and retries on reconciliation; paused edits wait for Play.
    async fn settle<H: Host>(&self, host: &H, current: usize, order: Vec<usize>) -> Result<(), String> {
        let send = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            let tail = remote.window_tail(&order);
            let playing = remote.state.playing;
            let position_ms = remote.position();
            remote.set_order(order);
            match &mut remote.mode {
                Mode::Owned(window) if window_differs(window, current, &tail) => {
                    window.stale = true;
                    if playing { Some((tail, position_ms)) } else { None }
                }
                _ => None,
            }
        };
        self.publish_changed(host);
        if let Some((tail, position_ms)) = send {
            self.send_window(host, current, tail, position_ms).await?;
            self.publish_changed(host);
        }
        Ok(())
    }

    async fn foreign_setting<H: Host>(&self, host: &H, endpoint: &str, value: String) -> Result<(), String> {
        self.command(host, Method::PUT, endpoint, &[("state", value.clone())], None).await?;
        if let Some(remote) = self.remote.lock().as_mut() {
            if endpoint == "shuffle" { remote.state.shuffle = value == "true"; } else { remote.state.repeat = value; }
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn play_foreign_row<H: Host>(&self, host: &H, index: usize) -> Result<(), String> {
        let (path, uris) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let rows = &remote.state.queue;
            validate_remote_track(rows.get(index).ok_or("queue index is out of range")?)?;
            let uris: Vec<&str> = rows[index..].iter().filter(|track| remote_playable(track)).take(WINDOW).map(|track| track.uri.as_str()).collect();
            (remote.device_path("play", &[])?, json!({ "uris": uris, "offset": { "position": 0 } }))
        };
        host.spotify(Method::PUT, path, Some(uris)).await?;
        {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            remote.show_row(Some(index));
            remote.set_order((index + 1..remote.state.queue.len()).collect());
            remote.state.playing = true;
            remote.state.position_ms = 0;
            remote.anchored = Instant::now();
            let uri = remote.state.current_uri.clone();
            remote.expect(Some(uri), Some(true));
        }
        self.publish(host);
        Ok(())
    }

    /// Spotify plays its own queue before the rest of whatever it plays.
    /// Releases `self.operation` across the sequential HTTP loop so transport
    /// commands and returning to This computer are never blocked behind a batch.
    async fn queue_on_spotify_unlocked<H: Host>(
        &self,
        host: &H,
        operation: tokio::sync::MutexGuard<'_, ()>,
        tracks: &[Track],
    ) -> Result<(), String> {
        if tracks.is_empty() {
            return Ok(());
        }
        if tracks.len() > MAX_SPOTIFY_QUEUE_BATCH {
            return Err(format!(
                "At most {MAX_SPOTIFY_QUEUE_BATCH} tracks can be queued at once on a Spotify device playing its own queue"
            ));
        }
        for track in tracks {
            validate_remote_track(track)?;
        }
        let (device_id, paths) = {
            let guard = self.remote.lock();
            let remote = guard.as_ref().ok_or(RELEASED)?;
            let device_id = remote.state.output_device_id.clone();
            let paths = tracks
                .iter()
                .map(|track| remote.device_path("queue", &[("uri", track.uri.clone())]))
                .collect::<Result<Vec<_>, _>>()?;
            (device_id, paths)
        };
        drop(operation);
        for path in paths {
            let same_foreign = self.remote.lock().as_ref().is_some_and(|remote| {
                remote.kind() == Kind::Foreign && remote.state.output_device_id == device_id
            });
            if !same_foreign {
                return Err(RELEASED.into());
            }
            host.spotify(Method::POST, path, None).await?;
        }
        let _operation = self.operation.lock().await;
        let same_foreign = self.remote.lock().as_ref().is_some_and(|remote| {
            remote.kind() == Kind::Foreign && remote.state.output_device_id == device_id
        });
        if !same_foreign {
            return Err(RELEASED.into());
        }
        let queue = self.spotify_queue(host).await?;
        if let Some(remote) = self.remote.lock().as_mut() {
            if remote.kind() != Kind::Foreign || remote.state.output_device_id != device_id {
                return Err(RELEASED.into());
            }
            let current = remote.state.current_index.and_then(|row| remote.state.queue.get(row)).cloned();
            let offset = usize::from(current.is_some());
            remote.state.queue = current.into_iter().chain(queue.iter().filter_map(|item| track_from_player(item).ok())).collect();
            remote.state.queue_revision = next_revision(remote.state.queue_revision);
            remote.show_row((offset == 1).then_some(0));
            remote.set_order((offset..remote.state.queue.len()).collect());
        }
        self.publish(host);
        Ok(())
    }

    async fn spotify_queue<H: Host>(&self, host: &H) -> Result<Vec<Value>, String> {
        match host.spotify(Method::GET, "me/player/queue".into(), None).await?.as_mut()
            .and_then(Value::as_object_mut).and_then(|answer| answer.remove("queue")) {
            Some(Value::Array(queue)) => Ok(queue),
            _ => Err("Spotify returned no playback queue".into()),
        }
    }

    async fn apply_repeat<H: Host>(&self, host: &H) -> Result<(), String> {
        let repeat = self.remote.lock().as_ref().filter(|remote| remote.repeat_dirty).map(Remote::spotify_repeat);
        if let Some(repeat) = repeat {
            self.command(host, Method::PUT, "repeat", &[("state", repeat.into())], None).await?;
            if let Some(remote) = self.remote.lock().as_mut() {
                remote.repeat_dirty = false;
                remote.expect(None, None);
            }
        }
        Ok(())
    }

    async fn apply_pause<H: Host>(&self, host: &H) -> Result<(), String> {
        if !self.remote.lock().as_ref().is_some_and(|remote| remote.pause_dirty) { return Ok(()); }
        self.command(host, Method::PUT, "pause", &[], None).await?;
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.pause_dirty = false;
            remote.polling = false;
            remote.failures = 0;
            remote.state.error.clear();
        }
        self.publish_transport(host);
        Ok(())
    }

    async fn read_selected_player<H: Host>(host: &H, device: &str) -> Result<Option<PlayerState>, String> {
        let player = host.spotify(Method::GET, "me/player?additional_types=track,episode".into(), None).await?
            .map(serde_json::from_value::<PlayerState>).transpose()
            .map_err(|_| "Spotify returned an invalid playback state".to_owned())?;
        if player.as_ref().is_some_and(|player| player.device.id.as_deref() != Some(device)) {
            return Err(MOVED_AWAY.into());
        }
        if player.as_ref().is_some_and(|player| player.device.is_restricted) {
            return Err("Spotify does not allow controlling this device".into());
        }
        Ok(player)
    }

    /// One reconciliation: reads the device and acts on what it reports.
    async fn sync<H: Host>(&self, host: &H) -> Result<(), String> {
        let Some(device) = self.remote.lock().as_ref().map(|remote| remote.state.output_device_id.clone()) else { return Ok(()); };
        self.apply_pause(host).await?;
        self.apply_repeat(host).await?;
        let intent = self.remote.lock().as_ref().and_then(|remote| remote.start_intent.as_ref()
            .map(|intent| (intent.current, intent.position_ms, intent.since)));
        if let Some((current, position_ms, since)) = intent {
            if since.elapsed() < START_DEADLINE { return self.start_from(host, current, position_ms, since).await; }
            self.expire_start(host);
        }
        {
            let mut guard = self.remote.lock();
            let Some(remote) = guard.as_mut() else { return Ok(()); };
            if remote.kind() == Kind::Prepared {
                // Nothing plays there for this queue until Play: nothing to watch.
                remote.polling = false;
                remote.failures = 0;
                remote.refresh = false;
                return Ok(());
            }
        }
        let player = Self::read_selected_player(host, &device).await?;
        let (kind, commanded, refresh) = {
            let mut guard = self.remote.lock();
            let Some(remote) = guard.as_mut() else { return Ok(()); };
            let repeat = (remote.kind() == Kind::Owned).then(|| remote.spotify_repeat());
            if let Some(pending) = remote.pending.as_mut() {
                // Spotify still catching up with the router's own command.
                if pending.since.elapsed() < GRACE && !pending.met_by(player.as_ref(), repeat) {
                    pending.retries += 1;
                    return Ok(());
                }
            }
            let commanded = remote.pending.take().is_some();
            (remote.kind(), commanded, std::mem::take(&mut remote.refresh))
        };
        let result = match kind {
            Kind::Owned => self.observe_owned(host, player, !commanded).await,
            Kind::Foreign => self.observe_foreign(host, player, refresh).await,
            Kind::Prepared => Ok(()),
        };
        if result.is_ok() {
            if let Some(remote) = self.remote.lock().as_mut() { remote.failures = 0; }
        }
        result
    }

    /// A start Spotify never accepted is dropped once it is old: the selection
    /// stays staged and waits for Play instead of starting long after it was
    /// made, and the device's obsolete entries are only shown from now on.
    fn expire_start<H: Host>(&self, host: &H) {
        if let Some(remote) = self.remote.lock().as_mut() {
            remote.start_intent = None;
            if let Mode::Owned(window) = &mut remote.mode {
                window.stale = true;
                window.expired = true;
            } else {
                // The phone's own session was never replaced.
                remote.mode = Mode::Prepared;
            }
        }
        self.publish_changed(host);
    }

    async fn observe_owned<H: Host>(&self, host: &H, player: Option<PlayerState>, infer_transition: bool) -> Result<(), String> {
        enum Seen {
            /// Spotify plays this engine row of the window.
            Row(usize),
            /// Spotify left the order it was handed (a removed row, or
            /// autoplay past the last entry): the order goes on after this row.
            Resume(Option<usize>),
            Elsewhere,
            /// An old occurrence must not replace a newly staged selection:
            /// one the device is paused on, or any after a start expired.
            Staged,
            /// The phone resumed an obsolete removed row: play the staged row,
            /// not the row after it.
            Start(usize),
        }
        let Some(player) = player else {
            // The device dropped its session: show it stopped. Play starts the
            // window again; until then only a visible window keeps reading.
            if let Some(remote) = self.remote.lock().as_mut() {
                remote.rebase();
                remote.state.playing = false;
                remote.state.error.clear();
            }
            self.publish_changed(host);
            return Ok(());
        };
        let seen = {
            let mut guard = self.remote.lock();
            let remote = guard.as_mut().ok_or(RELEASED)?;
            let past_end = remote.state.playing && remote.state.duration_ms > 0
                && remote.position().saturating_add(END_SLACK_MS) >= remote.state.duration_ms;
            let plan_kept = !player.shuffle_state && player.repeat_state == remote.spotify_repeat();
            // Compare actual reports, not an extrapolated playhead: near-end
            // progress and sparse/missing polls cannot identify another copy.
            let reset = infer_transition && remote.state.repeat != "track" && player.is_playing
                && player.progress_ms.is_some_and(|progress| remote.state.position_ms > progress.saturating_add(3000));
            let Mode::Owned(window) = &mut remote.mode else { return Ok(()); };
            let uri = item_uri(&player);
            // Spotify exposes a URI, not an occurrence ID. A progress reset
            // disambiguates consecutive copies; command confirmations must
            // not count an already-applied skip twice.
            let next_copy = reset && window.uris.get(window.at + 1).is_some_and(|next| next == uri)
                && window.uris.get(window.at).is_some_and(|current| current == uri);
            let found = if next_copy { Some(window.at + 1) } else {
                window.uris[window.at..].iter().position(|held| held == uri).map(|j| window.at + j)
                    .or_else(|| window.uris[..window.at].iter().rposition(|held| held == uri))
            };
            match found {
                // Spotify's own shuffle or repeat reorders what it holds: that is
                // the phone taking over, not the window playing.
                Some(_) if !plan_kept => Seen::Elsewhere,
                Some(j) if (window.expired && window.rows[j].is_none()) || (!player.is_playing && window.stale
                    && (window.rows[j].is_none() || window.rows[j] != remote.state.current_index)) => {
                    remote.state.volume = player.device.volume_percent.unwrap_or(remote.state.volume);
                    remote.supports_volume = player.device.supports_volume;
                    Seen::Staged
                }
                Some(j) => {
                    if j > window.at {
                        remote.consumed.extend(window.rows[window.at + 1..=j].iter().flatten());
                    } else {
                        for row in window.rows[j + 1..=window.at].iter().flatten() { remote.consumed.remove(row); }
                    }
                    window.at = j;
                    let row = window.rows[j];
                    let before = window.rows[..j].iter().rev().flatten().next().copied();
                    remote.adopt_transport(&player);
                    match row {
                        Some(row) => {
                            remote.show_row(Some(row));
                            if let Some(duration) = player.item.as_ref().and_then(|item| item["duration_ms"].as_u64()).filter(|duration| *duration > 0) {
                                remote.state.duration_ms = duration.min(u64::from(u32::MAX)) as u32;
                            }
                            Seen::Row(row)
                        }
                        None if player.is_playing => match remote.state.current_index {
                            Some(current) => Seen::Start(current),
                            None => Seen::Resume(before),
                        },
                        None => Seen::Staged,
                    }
                }
                // Past the last entry Spotify's autoplay takes over: the order
                // either goes on (the window was not extended in time) or ends.
                None if past_end && window.at + 1 == window.uris.len() => Seen::Resume(window.rows[window.at]),
                None => Seen::Elsewhere,
            }
        };
        match seen {
            Seen::Staged => { self.publish_changed(host); Ok(()) }
            Seen::Start(current) => self.start(host, current, 0).await,
            Seen::Row(row) => {
                if self.remote.lock().as_ref().is_some_and(|remote| remote.anchor != Some(row)) {
                    self.reanchor(host, row, player.progress_ms.unwrap_or(0)).await?;
                }
                let order = self.order(host, Some(row), row).await?;
                self.settle(host, row, order).await
            }
            Seen::Resume(after) => {
                let order = match after {
                    Some(row) => self.order(host, Some(row), row).await?,
                    None => self.order(host, None, 0).await?,
                };
                match order.first() { Some(&next) => self.start(host, next, 0).await, None => self.finish(host).await }
            }
            Seen::Elsewhere => {
                // The phone started something else: show it, leave the engine alone.
                // Do not surrender ownership or lose rows on a failed read.
                let queue = self.spotify_queue(host).await?;
                if let Some(remote) = self.remote.lock().as_mut() {
                    remote.mode = Mode::Foreign;
                    remote.adopt_transport(&player);
                    remote.state.shuffle = player.shuffle_state;
                    remote.state.repeat.clone_from(&player.repeat_state);
                    remote.show_foreign(Some(&player), &queue);
                }
                self.publish(host);
                Ok(())
            }
        }
    }

    /// `refresh` when the window was just looked at again.
    async fn observe_foreign<H: Host>(&self, host: &H, player: Option<PlayerState>, refresh: bool) -> Result<(), String> {
        // Spotify's own queue is read only when the item changes or the window
        // is looked at again. A failed read keeps the rows shown rather than
        // silently deleting queued entries.
        let item = player.as_ref().filter(|player| player.item.is_some()).map(item_uri);
        let read = item.is_some_and(|uri| refresh || self.remote.lock().as_ref().is_some_and(|remote| remote.state.current_uri != uri));
        let queue = if read {
            match self.spotify_queue(host).await {
                Ok(queue) => Some(queue),
                Err(error) => {
                    if let Some(remote) = self.remote.lock().as_mut() { remote.refresh |= refresh; }
                    return Err(error);
                }
            }
        } else { None };
        if let Some(remote) = self.remote.lock().as_mut() {
            match &player {
                Some(player) => {
                    remote.adopt_transport(player);
                    remote.state.shuffle = player.shuffle_state;
                    remote.state.repeat.clone_from(&player.repeat_state);
                }
                None => {
                    remote.rebase();
                    remote.state.playing = false;
                    remote.state.error.clear();
                }
            }
            match (&queue, item) {
                (Some(queue), _) => remote.show_foreign(player.as_ref(), queue),
                (None, None) => remote.show_foreign(player.as_ref(), &[]),
                // The same item: the rows shown stand.
                (None, Some(_)) => {}
            }
        }
        self.publish_changed(host);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Local Spotify Soloist playback
    // -----------------------------------------------------------------------

    async fn run_soloist<H: Host>(&self, host: &H, action: Action) -> Result<(), String> {
        self.ensure_soloist(host);
        match action {
            Action::Speed(_) | Action::Preview(..) | Action::RestorePreview(_) => {
                Err(SOLOIST_BUILTIN_ONLY.into())
            }
            Action::Play => self.soloist_play(host).await,
            Action::Pause => self.soloist_pause(host).await,
            Action::Toggle => {
                let playing = self.soloist.lock().as_ref().is_some_and(|s| s.state.playing);
                if playing { self.soloist_pause(host).await } else { self.soloist_play(host).await }
            }
            Action::Next => self.soloist_next(host).await,
            Action::Previous => self.soloist_previous(host).await,
            Action::Seek(position_ms) => self.soloist_seek(host, position_ms).await,
            Action::Volume(percent) => self.soloist_volume(host, percent).await,
            Action::Shuffle(enabled) => self.soloist_edit(host, EngineOp::Shuffle(enabled), Remap::Keep).await,
            Action::Repeat(mode) => {
                if !matches!(mode.as_str(), "off" | "context" | "track") {
                    return Err("invalid repeat mode".into());
                }
                self.soloist_edit(host, EngineOp::Repeat(&mode), Remap::Keep).await
            }
            Action::Queue(queue, index, context, automatic, paused) => {
                if !queue.is_empty() && !automatic {
                    let target = queue.get(index).ok_or("queue index is out of range")?;
                    validate_remote_track(target)?;
                }
                let start_playing = !paused && !queue.is_empty();
                if start_playing {
                    host.soloist_logged_in()?;
                }
                self.save_soloist_cursor(host).await?;
                let view = host
                    .engine(Some(EngineOp::Restore {
                        queue: &queue,
                        index,
                        position_ms: 0,
                        context: &context,
                        automatic,
                    }))
                    .await?;
                self.soloist_install_view(host, view, start_playing).await
            }
            Action::Index(index) => {
                let prev = self.soloist.lock().as_ref().and_then(|s| s.state.current_index);
                self.soloist_start_row(host, index, 0, true).await?;
                if let Some(prev) = prev.filter(|&row| row != index) {
                    if let Some(soloist) = self.soloist.lock().as_mut() {
                        soloist.push_history(prev);
                    }
                }
                Ok(())
            }
            Action::Add(track, context) => self.soloist_edit(host, EngineOp::Add(&track, &context), Remap::Keep).await,
            Action::AddBatch(tracks, _, _) if tracks.is_empty() => Ok(()),
            Action::AddBatch(tracks, context, background) => self.soloist_edit(host, EngineOp::AddBatch(&tracks, &context, background), Remap::Keep).await,
            Action::PlayNext(track, context) => self.soloist_edit(host, EngineOp::PlayNext(&track, &context), Remap::Keep).await,
            Action::PlayNextBatch(tracks, _) if tracks.is_empty() => Ok(()),
            Action::PlayNextBatch(tracks, context) => self.soloist_edit(host, EngineOp::PlayNextBatch(&tracks, &context), Remap::Keep).await,
            Action::Remove(index) => self.soloist_edit(host, EngineOp::Remove(index), Remap::Remove(index)).await,
            Action::RemoveBatch(indices) if indices.is_empty() => Ok(()),
            Action::RemoveBatch(indices) => {
                let remap = Remap::remove_many(&indices);
                self.soloist_edit(host, EngineOp::RemoveBatch(&indices), remap).await
            }
            Action::Move(from, to) => self.soloist_edit(host, EngineOp::Move(from, to), Remap::Move(from, to)).await,
            Action::MoveUpcoming(from, to, target_priority) => {
                self.soloist_edit(host, EngineOp::MoveUpcoming(from, to, target_priority), Remap::FromEngine).await
            }
            Action::ClearUpcoming(priority_only) => {
                self.soloist_edit(host, EngineOp::ClearUpcoming(priority_only), Remap::FromEngine).await
            }
            Action::PlayOnlyTrack(track, context) => {
                validate_remote_track(&track)?;
                host.soloist_logged_in()?;
                self.save_soloist_cursor(host).await?;
                let view = host.engine(Some(EngineOp::PlayOnlyTrack(&track, &context))).await?;
                self.soloist_install_view(host, view, true).await
            }
            Action::ResumePlaylistQueue(playlist_id, members) => {
                host.soloist_logged_in()?;
                self.save_soloist_cursor(host).await?;
                let view = host
                    .engine(Some(EngineOp::ResumePlaylistQueue(&playlist_id, members.as_deref())))
                    .await?;
                self.soloist_install_view(host, view, true).await
            }
        }
    }

    async fn play_soloist_playlist_row<H: Host>(
        &self,
        host: &H,
        selection: PlaylistRows<Vec<Track>>,
        index: usize,
        context: &str,
        start: PlaylistRowStart,
    ) -> Result<Option<PlayedPlaylistRow>, String> {
        self.ensure_soloist(host);
        let result: Result<Option<PlayedPlaylistRow>, String> = async {
            if let PlaylistRows::Rows(rows) = &selection {
                if !start.automatic {
                    validate_remote_track(rows.get(index).ok_or("queue index is out of range")?)?;
                }
            }
            host.soloist_logged_in()?;
            let reused = matches!(&selection, PlaylistRows::Reuse(_));
            if !reused {
                self.save_soloist_cursor(host).await?;
            }
            let Some(played) = host
                .playlist_row(selection, index, context, "soloist", start)
                .await?
            else {
                return Ok(None);
            };
            let view = host.engine(None).await?;
            if !view.state.as_ref().is_some_and(|s| s.queue_revision == played.queue_revision) {
                if reused {
                    return Ok(None);
                }
                return Err("The engine queue changed before Soloist could start".into());
            }
            self.soloist_install_view(host, view, true).await?;
            Ok(Some(played))
        }
        .await;
        if !matches!(result, Ok(None)) {
            if let Err(error) = &result {
                self.report_error(host, error);
            } else {
                self.changed.notify_one();
            }
        }
        result
    }

    async fn save_soloist_cursor<H: Host>(&self, host: &H) -> Result<(), String> {
        let cursor = self.soloist.lock().as_ref().and_then(|soloist| {
            let index = soloist.state.current_index?;
            soloist.state.queue.get(index).filter(|track| remote_playable(track))?;
            Some((index, soloist.position()))
        });
        if let Some((index, position_ms)) = cursor {
            host.save_soloist_cursor(index, position_ms).await?;
        }
        Ok(())
    }

    async fn checkpoint_soloist_for_exit<H: Host>(&self, host: &H) -> Result<(), String> {
        let history_ev = self
            .soloist
            .lock()
            .as_mut()
            .and_then(|soloist| soloist.history_finalize(false));
        if let Some(ev) = history_ev {
            host.record_soloist_history(ev);
        }
        self.save_soloist_cursor(host).await
    }

    async fn soloist_install_view<H: Host>(
        &self,
        host: &H,
        view: EngineView,
        start_playing: bool,
    ) -> Result<(), String> {
        let (target_row, position_ms, was_active, history_ev) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            let history_ev = soloist.history_finalize(false);
            let was_active = soloist.loaded_row.is_some() || soloist.state.playing;
            soloist.loaded_row = None;
            soloist.prequeued = None;
            soloist.history.clear();
            if let Some(plan) = view.state.as_ref().and_then(|state| state.queue_navigation.as_ref()) {
                soloist.history.extend(plan.previous_rows());
            }
            soloist.start = None;
            soloist.boundary_at = None;
            soloist.tick_backoff_until = None;
            soloist.adopt_view(view, Remap::Keep);
            (soloist.state.current_index, soloist.state.position_ms, was_active, history_ev)
        };
        if let Some(ev) = history_ev {
            host.record_soloist_history(ev);
        }
        let Some(row) = target_row else {
            if was_active {
                let _ = self.soloist_send(host, SoloistCommand::Pause).await;
            }
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.state.playing = false;
                soloist.state.buffering = false;
            }
            self.publish_soloist(host);
            return Ok(());
        };
        if start_playing {
            self.soloist_start_row(host, row, position_ms, false).await
        } else {
            if was_active {
                let _ = self.soloist_send(host, SoloistCommand::Pause).await;
            }
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.state.playing = false;
                soloist.state.buffering = false;
            }
            self.publish_soloist(host);
            Ok(())
        }
    }

    async fn soloist_start_row<H: Host>(
        &self,
        host: &H,
        row: usize,
        position_ms: u32,
        select: bool,
    ) -> Result<(), String> {
        let (uri, awaiting_item, repeat, volume, sync_session, sync_repeat) = {
            let guard = self.soloist.lock();
            let soloist = guard.as_ref().ok_or(RELEASED)?;
            let track = soloist.state.queue.get(row).ok_or("queue index is out of range")?;
            validate_remote_track(track)?;
            let repeat = soloist.soloist_repeat();
            (
                track.uri.clone(),
                soloist.last_loaded_uri.as_deref() != Some(track.uri.as_str()),
                repeat,
                soloist.state.volume,
                !soloist.synced_session,
                soloist.synced_repeat != Some(repeat),
            )
        };
        host.soloist_logged_in()?;
        let op = if select { EngineOp::SelectPausedRow(row) }
            else { EngineOp::Cursor { index: row, position_ms, preserve_playlist: true } };
        let view = host.engine(Some(op)).await?;
        let leftovers = self.soloist_queue.lock().len();
        let awaiting_item = awaiting_item || leftovers > 0;
        let history_ev = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            let history_ev = soloist.history_finalize(false);
            soloist.loaded_row = None;
            soloist.start = None;
            soloist.prequeued = None;
            soloist.tick_backoff_until = None;
            soloist.boundary_at = None;
            soloist.idled_at = None;
            soloist.adopt_view(view, Remap::Keep);
            soloist.show_row(Some(row));
            soloist.state.position_ms = position_ms;
            soloist.anchored = Instant::now();
            soloist.state.error.clear();
            history_ev
        };
        if let Some(ev) = history_ev {
            host.record_soloist_history(ev);
        }
        let send_res: Result<(), String> = async {
            if sync_session {
                self.soloist_send(host, SoloistCommand::SetShuffle(false)).await?;
                self.soloist_send(host, SoloistCommand::SetVolume(volume)).await?;
            }
            if sync_session || sync_repeat {
                self.soloist_send(host, SoloistCommand::SetRepeat(repeat.to_owned())).await?;
            }
            for _ in 0..leftovers {
                self.soloist_send(host, SoloistCommand::SkipNext).await?;
            }
            self.soloist_send(host, SoloistCommand::PlayUri(uri.clone())).await?;
            self.soloist_queue.lock().clear();
            Ok(())
        }
        .await;
        if let Err(error) = send_res {
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.state.playing = false;
                soloist.state.buffering = false;
                soloist.state.error = error.clone();
            }
            self.publish_soloist(host);
            return Err(error);
        }
        {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            soloist.synced_session = true;
            soloist.synced_repeat = Some(repeat);
            soloist.loaded_row = Some(row);
            soloist.start = Some(SoloistStart {
                deadline: Instant::now() + SOLOIST_START_TIMEOUT,
                awaiting_item,
                playing_seen: false,
                seek_ms: (position_ms > 0).then_some(position_ms),
            });
            soloist.state.playing = true;
            soloist.state.buffering = true;
            soloist.state.position_ms = position_ms;
            soloist.anchored = Instant::now();
        }
        self.publish_soloist(host);
        Ok(())
    }

    async fn soloist_play<H: Host>(&self, host: &H) -> Result<(), String> {
        let (current, position_ms, can_resume, playing) = {
            let guard = self.soloist.lock();
            let soloist = guard.as_ref().ok_or(RELEASED)?;
            let had_current = soloist.state.current_index.is_some();
            let current = soloist.state.current_index.or_else(|| soloist.next_row());
            let pos = soloist.position();
            let at_end = soloist.state.duration_ms > 0 && pos >= soloist.state.duration_ms;
            let can_resume = had_current && soloist.loaded_row == current && !at_end;
            let position = if !had_current || at_end { 0 } else { pos };
            (current, position, can_resume, soloist.state.playing)
        };
        if playing {
            return Ok(());
        }
        let row = current.ok_or("No track is selected")?;
        if can_resume {
            host.soloist_logged_in()?;
            self.soloist_send(host, SoloistCommand::Play).await?;
            let history_ev = self.soloist.lock().as_mut().and_then(|soloist| {
                soloist.rebase();
                soloist.state.playing = true;
                soloist.state.buffering = false;
                soloist.state.error.clear();
                soloist.history_start_or_resume()
            });
            if let Some(ev) = history_ev {
                host.record_soloist_history(ev);
            }
            self.publish_soloist_transport(host);
            return Ok(());
        }
        self.soloist_start_row(host, row, position_ms, false).await
    }

    async fn soloist_pause<H: Host>(&self, host: &H) -> Result<(), String> {
        let (needs_pause, cursor, history_ev) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            soloist.rebase();
            let pos = soloist.state.position_ms;
            let needs_pause = soloist.loaded_row.is_some() || soloist.state.playing;
            let history_ev = soloist.history_pause();
            soloist.state.playing = false;
            soloist.state.buffering = false;
            soloist.boundary_at = None;
            if soloist.start.take().is_some() {
                soloist.loaded_row = None;
                soloist.last_loaded_uri = None;
            }
            (needs_pause, soloist.state.current_index.map(|index| (index, pos)), history_ev)
        };
        if let Some(ev) = history_ev {
            host.record_soloist_history(ev);
        }
        if needs_pause {
            let _ = self.soloist_send(host, SoloistCommand::Pause).await;
        }
        if let Some((index, position_ms)) = cursor {
            let _ = host.engine(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: true })).await;
        }
        self.publish_soloist_transport(host);
        Ok(())
    }

    async fn soloist_seek<H: Host>(&self, host: &H, position_ms: u32) -> Result<(), String> {
        let (index, clamped, send) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            let clamped = if soloist.state.duration_ms > 0 {
                position_ms.min(soloist.state.duration_ms)
            } else {
                position_ms
            };
            soloist.state.position_ms = clamped;
            soloist.anchored = Instant::now();
            if let Some(start) = soloist.start.as_mut() {
                start.seek_ms = Some(clamped);
            }
            soloist.boundary_at = None;
            (soloist.state.current_index, clamped, soloist.loaded_row.is_some() && soloist.start.is_none())
        };
        if send {
            self.soloist_send(host, SoloistCommand::Seek(clamped)).await?;
        }
        if let Some(index) = index {
            host.save_soloist_cursor(index, clamped).await?;
        }
        self.publish_soloist_transport(host);
        Ok(())
    }

    async fn soloist_volume<H: Host>(&self, host: &H, percent: u8) -> Result<(), String> {
        if percent > 100 {
            return Err("volume percent must be between 0 and 100".into());
        }
        if let Some(soloist) = self.soloist.lock().as_mut() {
            soloist.state.volume = percent;
        }
        host.soloist_set_initial_volume(percent);
        let _ = host.set_engine_volume(percent).await;
        if host.soloist_logged_in().is_ok() {
            self.soloist_send(host, SoloistCommand::SetVolume(percent)).await?;
        }
        self.publish_soloist_transport(host);
        Ok(())
    }

    async fn soloist_next<H: Host>(&self, host: &H) -> Result<(), String> {
        let (current, mut next_row, refill) = {
            let guard = self.soloist.lock();
            let soloist = guard.as_ref().ok_or(RELEASED)?;
            (soloist.state.current_index, soloist.next_row(),
                soloist.state.shuffle && soloist.state.repeat == "context" && !soloist.repeat_current_on_eof)
        };
        // Eligibility can change after the engine last refreshed its repeat-all lap.
        if let Some(index) = current.filter(|_| next_row.is_none() && refill) {
            let position_ms = self.soloist.lock().as_ref().ok_or(RELEASED)?.position();
            let view = host.engine(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: true })).await?;
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            soloist.adopt_view(view, Remap::Keep);
            next_row = soloist.next_row();
        }
        let Some(next_row) = next_row else {
            return self.soloist_finish(host, false, true).await;
        };
        self.soloist_start_row(host, next_row, 0, false).await?;
        if let Some(prev) = current {
            if let Some(soloist) = self.soloist.lock().as_mut() {
                soloist.push_history(prev);
            }
        }
        Ok(())
    }

    async fn soloist_natural_end<H: Host>(&self, host: &H) -> Result<(), String> {
        let (replay, history_ev) = {
            let mut guard = self.soloist.lock();
            match guard.as_mut() {
                Some(soloist) => {
                    let history_ev = soloist.history_finalize(true);
                    let replay = soloist.state.current_index.filter(|_| {
                        soloist.state.repeat == "track" || soloist.repeat_current_on_eof
                    });
                    (replay, history_ev)
                }
                None => (None, None),
            }
        };
        if let Some(ev) = history_ev {
            host.record_soloist_history(ev);
        }
        if let Some(row) = replay {
            self.soloist_start_row(host, row, 0, false).await
        } else {
            self.soloist_next(host).await
        }
    }

    async fn soloist_previous<H: Host>(&self, host: &H) -> Result<(), String> {
        let (position_ms, target, popped_from_history) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            let pos = soloist.position();
            if pos >= 3000 {
                (pos, None, None)
            } else {
                let mut prev = None;
                while let Some(row) = soloist.history.pop() {
                    if soloist.state.queue.get(row).is_some_and(remote_playable) {
                        prev = Some(row);
                        break;
                    }
                }
                let fallback = prev.or_else(|| {
                    soloist
                        .state
                        .current_index
                        .and_then(|row| row.checked_sub(1))
                        .filter(|&row| soloist.state.queue.get(row).is_some_and(remote_playable))
                });
                (pos, fallback, prev)
            }
        };
        if let Some(prev_row) = target {
            let res = self.soloist_start_row(host, prev_row, 0, false).await;
            if res.is_err() {
                if let Some(restored) = popped_from_history {
                    if let Some(soloist) = self.soloist.lock().as_mut() {
                        soloist.push_history(restored);
                    }
                }
            }
            res
        } else if position_ms > 0 {
            self.soloist_seek(host, 0).await
        } else {
            let current = self.soloist.lock().as_ref().and_then(|s| s.state.current_index);
            if let Some(current) = current {
                self.soloist_start_row(host, current, 0, false).await
            } else {
                Ok(())
            }
        }
    }

    async fn soloist_finish<H: Host>(&self, host: &H, was_loaded: bool, exhausted: bool) -> Result<(), String> {
        let needs_pause = self
            .soloist
            .lock()
            .as_ref()
            .is_some_and(|s| s.loaded_row.is_some() || s.state.playing);
        if needs_pause || was_loaded {
            let _ = self.soloist_send(host, SoloistCommand::Pause).await;
        }
        let (cursor, history_ev) = match self.soloist.lock().as_mut() {
            Some(soloist) => {
                let history_ev = soloist.history_finalize(false);
                soloist.state.playing = false;
                soloist.state.buffering = false;
                soloist.state.position_ms = if exhausted { soloist.state.duration_ms } else { 0 };
                soloist.anchored = Instant::now();
                soloist.loaded_row = None;
                soloist.prequeued = None;
                soloist.start = None;
                soloist.boundary_at = None;
                (soloist.state.current_index.map(|index| (index, soloist.state.position_ms)), history_ev)
            }
            None => (None, None),
        };
        if let Some(ev) = history_ev {
            host.record_soloist_history(ev);
        }
        self.publish_soloist_transport(host);
        if let Some((index, position)) = cursor {
            host.save_soloist_cursor(index, position).await?;
        }
        Ok(())
    }

    async fn soloist_edit<H: Host>(&self, host: &H, op: EngineOp<'_>, remap: Remap) -> Result<(), String> {
        // Draining engine events can publish an empty queue before the edit
        // returns. Remember whether this edit removed the audible occurrence.
        let (removed_current, was_playing, was_loaded) = {
            let guard = self.soloist.lock();
            let soloist = guard.as_ref().ok_or(RELEASED)?;
            let removed_current = soloist.state.current_index.is_some_and(|current| remap.removes(current));
            (removed_current, soloist.state.playing, soloist.loaded_row.is_some())
        };
        let view = host.engine(Some(op)).await?;
        let (repeat_sync, removed_active) = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut().ok_or(RELEASED)?;
            soloist.adopt_view(view, remap);
            let repeat = soloist.soloist_repeat();
            let repeat_sync = if soloist.loaded_row.is_some() && soloist.synced_repeat != Some(repeat) {
                Some(repeat)
            } else {
                None
            };
            let restart = if removed_current && was_playing {
                soloist.state.current_index
            } else {
                None
            };
            (repeat_sync, (removed_current, restart))
        };
        if let Some(repeat) = repeat_sync {
            if self.soloist_send(host, SoloistCommand::SetRepeat(repeat.to_owned())).await.is_ok() {
                if let Some(soloist) = self.soloist.lock().as_mut() {
                    soloist.synced_repeat = Some(repeat);
                }
            }
        }
        match removed_active {
            (true, Some(replacement)) => self.soloist_start_row(host, replacement, 0, false).await,
            (true, None) => {
                self.soloist_finish(host, was_loaded || was_playing, false).await?;
                self.publish_soloist(host);
                Ok(())
            }
            _ => {
                self.publish_soloist(host);
                Ok(())
            }
        }
    }

    async fn soloist_tick<H: Host>(&self, host: &H) {
        self.sync_soloist_session(host);
        enum Due {
            Prequeue(usize, String),
            Hold,
            Advance,
            StartTimeout,
            None,
        }
        let due = {
            let guard = self.soloist.lock();
            let Some(soloist) = guard.as_ref() else { return; };
            let now = Instant::now();
            if let Some(start) = &soloist.start {
                if now >= start.deadline { Due::StartTimeout } else { Due::None }
            } else if soloist.transition_at().is_some_and(|at| now >= at) {
                Due::Advance
            } else if soloist.wake_at().is_some_and(|at| now >= at) {
                match soloist.prequeue_row() {
                    // An entry of ours or another controller's plays first; one
                    // added behind it would only outlive this handoff.
                    Some((row, uri)) if self.soloist_queue.lock().is_empty() => Due::Prequeue(row, uri.to_owned()),
                    Some(_) => Due::Hold,
                    None => Due::None,
                }
            } else {
                Due::None
            }
        };
        match due {
            Due::Prequeue(row, uri) => {
                if self.soloist_send(host, SoloistCommand::AddToQueue(uri.clone())).await.is_ok() {
                    self.soloist_queue.lock().push(uri.clone());
                    if let Some(soloist) = self.soloist.lock().as_mut() {
                        soloist.prequeued = Some((Some(row), uri));
                        soloist.tick_backoff_until = None;
                    }
                } else if let Some(soloist) = self.soloist.lock().as_mut() {
                    soloist.tick_backoff_until = Some(Instant::now() + SOLOIST_TICK_BACKOFF);
                }
            }
            Due::Hold => {
                if let Some(soloist) = self.soloist.lock().as_mut() {
                    soloist.tick_backoff_until = Some(Instant::now() + SOLOIST_TICK_BACKOFF);
                }
            }
            Due::Advance => self.advance_soloist_after_end(host).await,
            Due::StartTimeout => self.stop_soloist_with_error(host, "Spotify Soloist did not start the selected item. Press Play to retry.").await,
            Due::None => {}
        }
    }

    async fn advance_soloist_after_end<H: Host>(&self, host: &H) {
        if let Err(error) = self.soloist_natural_end(host).await {
            self.stop_soloist_with_error(host, &error).await;
        }
        self.changed.notify_one();
    }

    async fn stop_soloist_with_error<H: Host>(&self, host: &H, error: &str) {
        let _ = self.soloist_send(host, SoloistCommand::Pause).await;
        let history_ev = self
            .soloist
            .lock()
            .as_mut()
            .and_then(|soloist| soloist.reset_session().1);
        if let Some(ev) = history_ev {
            host.record_soloist_history(ev);
        }
        self.report_error(host, error);
    }

    fn soloist_idle<H: Host>(&self, host: &H) {
        let (publish, history_ev) = {
            let mut guard = self.soloist.lock();
            let Some(soloist) = guard.as_mut() else { return; };
            if soloist.loaded_row.is_none() || soloist.start.is_some() {
                return;
            }
            if soloist.is_near_end() {
                // Idle, position reset and track_changed can describe the same
                // handoff. Give the queued occurrence first chance to claim it.
                soloist.boundary_at.get_or_insert_with(Instant::now);
                (false, soloist.history_pause())
            } else {
                soloist.rebase();
                soloist.idled_at = soloist.state.playing.then(Instant::now);
                soloist.state.playing = false;
                soloist.state.buffering = false;
                soloist.loaded_row = None;
                (true, soloist.history_finalize(false))
            }
        };
        if let Some(ev) = history_ev {
            host.record_soloist_history(ev);
        }
        if publish {
            self.publish_soloist_transport(host);
        }
        self.changed.notify_one();
    }

    /// A skip from another controller (a phone, say) with nothing queued ends
    /// Soloist's one-track context: it goes idle, then parks at the start of
    /// that context while still the active device. The queue is ours, so the
    /// skip is ours to carry out.
    fn soloist_skipped_elsewhere(&self, snap: &crate::soloist::SoloistSnapshot) -> bool {
        if snap.status == "idle" {
            return false;
        }
        let idled_at = self.soloist.lock().as_mut().and_then(|soloist| soloist.idled_at.take());
        snap.status == "paused"
            && snap.is_active
            && snap.position.position_ms == 0
            && idled_at.is_some_and(|at| at.elapsed() < SOLOIST_SKIP_SETTLE)
    }

    async fn handle_soloist_event<H: Host>(&self, host: &H, event: SoloistEvent) {
        if let SoloistEvent::QueueChanged { queued } = event {
            *self.soloist_queue.lock() = queued;
            return;
        }
        if self.remote.lock().is_some() || !self.soloist_backend.load(Ordering::Relaxed) {
            return;
        }
        match event {
            SoloistEvent::PlaybackChanged { status } => {
                if status == "idle" {
                    self.soloist_idle(host);
                    return;
                }
                let (seek_to, publish, history_ev) = {
                    let mut guard = self.soloist.lock();
                    let Some(soloist) = guard.as_mut() else { return; };
                    if soloist.loaded_row.is_none() {
                        return;
                    }
                    match status.as_str() {
                        "playing" => {
                            soloist.rebase();
                            soloist.state.playing = true;
                            if let Some(start) = soloist.start.as_mut() {
                                start.playing_seen = true;
                            } else {
                                soloist.state.buffering = false;
                            }
                            soloist.state.error.clear();
                            let seek = soloist.confirm_start();
                            let history_ev = if soloist.start.is_none() && !soloist.state.buffering {
                                soloist.history_start_or_resume()
                            } else {
                                None
                            };
                            (seek, true, history_ev)
                        }
                        "paused" => {
                            if soloist.start.is_some() || soloist.boundary_at.is_some() {
                                (None, false, None)
                            } else {
                                soloist.rebase();
                                soloist.state.playing = false;
                                soloist.state.buffering = false;
                                (None, true, soloist.history_pause())
                            }
                        }
                        "buffering" => {
                            soloist.rebase();
                            if let Some(start) = soloist.start.as_mut() {
                                start.playing_seen = false;
                            }
                            soloist.state.buffering = true;
                            (None, true, soloist.history_pause())
                        }
                        _ => (None, false, None),
                    }
                };
                if let Some(ev) = history_ev {
                    host.record_soloist_history(ev);
                }
                if let Some(ms) = seek_to {
                    let _ = self.soloist_send(host, SoloistCommand::Seek(ms)).await;
                }
                if publish {
                    self.publish_soloist_transport(host);
                }
                self.changed.notify_one();
            }
            SoloistEvent::PositionSync { position } => {
                let (pos, history_events) = {
                    let mut guard = self.soloist.lock();
                    let Some(soloist) = guard.as_mut() else { return; };
                    if soloist.loaded_row.is_none() || soloist.start.is_some() {
                        return;
                    }
                    let projected = position.projected_now(soloist.state.playing);
                    let clamped = if soloist.state.duration_ms > 0 {
                        projected.min(soloist.state.duration_ms)
                    } else {
                        projected
                    };
                    if soloist.boundary_at.is_some() {
                        return;
                    }
                    if soloist.rewound_at_end(clamped) {
                        if soloist.state.repeat != "track" {
                            soloist.boundary_at.get_or_insert_with(Instant::now);
                            let pause_ev = soloist.history_pause();
                            drop(guard);
                            if let Some(ev) = pause_ev {
                                host.record_soloist_history(ev);
                            }
                            self.changed.notify_one();
                            return;
                        }
                        let finish_ev = soloist.history_finalize(true);
                        soloist.state.position_ms = clamped;
                        soloist.anchored = Instant::now();
                        let start_ev = soloist.history_start_or_resume();
                        (clamped, [finish_ev, start_ev])
                    } else {
                        soloist.state.position_ms = clamped;
                        soloist.anchored = Instant::now();
                        (clamped, [None, None])
                    }
                };
                for ev in history_events.into_iter().flatten() {
                    host.record_soloist_history(ev);
                }
                host.emit("position", pos);
                host.media_position(pos);
                self.changed.notify_one();
            }
            SoloistEvent::VolumeChanged { volume } => {
                let changed = {
                    let mut guard = self.soloist.lock();
                    let Some(soloist) = guard.as_mut() else { return; };
                    if soloist.state.volume == volume {
                        false
                    } else {
                        soloist.state.volume = volume;
                        true
                    }
                };
                if changed {
                    host.soloist_set_initial_volume(volume);
                    let _ = host.set_engine_volume(volume).await;
                    self.publish_soloist_transport(host);
                }
            }
            SoloistEvent::TrackChanged { item } => {
                match self.reconcile_soloist_item(host, &item.uri, item.duration_ms, None, true).await {
                    Some(true) => self.publish_soloist(host),
                    Some(false) => {
                        let (seek_to, history_ev) = {
                            let mut guard = self.soloist.lock();
                            match guard.as_mut() {
                                Some(soloist) => {
                                    let seek = soloist.confirm_start();
                                    let history_ev = if soloist.start.is_none()
                                        && soloist.state.playing
                                        && !soloist.state.buffering
                                    {
                                        soloist.history_start_or_resume()
                                    } else {
                                        None
                                    };
                                    (seek, history_ev)
                                }
                                None => (None, None),
                            }
                        };
                        if let Some(ev) = history_ev {
                            host.record_soloist_history(ev);
                        }
                        if let Some(ms) = seek_to {
                            let _ = self.soloist_send(host, SoloistCommand::Seek(ms)).await;
                        }
                        self.publish_soloist_transport(host);
                    }
                    None => return,
                }
                self.changed.notify_one();
            }
            SoloistEvent::PlaybackState(snap) => {
                if snap.status == "idle" {
                    self.soloist_idle(host);
                    return;
                }
                if self.soloist_skipped_elsewhere(&snap) {
                    if let Err(error) = self.soloist_next(host).await {
                        self.stop_soloist_with_error(host, &error).await;
                    }
                    self.changed.notify_one();
                    return;
                }
                if snap.status == "paused" && self.soloist.lock().as_ref().is_some_and(|s| {
                    s.start.is_some() || s.boundary_at.is_some()
                }) {
                    return;
                }
                let Some(advanced) = self.reconcile_soloist_item(
                    host,
                    &snap.item.uri,
                    snap.item.duration_ms,
                    Some(snap.position.position_ms),
                    snap.status == "playing" || snap.status == "buffering",
                ).await else { return; };
                let (seek_to, vol_changed, history_ev) = {
                    let mut guard = self.soloist.lock();
                    let Some(soloist) = guard.as_mut() else { return; };
                    if soloist.loaded_row.is_none() {
                        return;
                    }
                    let playing = snap.status == "playing";
                    soloist.state.playing = playing || snap.status == "buffering";
                    soloist.state.buffering = soloist.start.is_some() || snap.status == "buffering";
                    if let Some(start) = soloist.start.as_mut() {
                        start.playing_seen = playing;
                    }
                    let seek = soloist.confirm_start();
                    let history_ev = if soloist.start.is_none() {
                        let pos = seek.unwrap_or_else(|| snap.position.projected_now(playing));
                        soloist.state.position_ms = if soloist.state.duration_ms > 0 {
                            pos.min(soloist.state.duration_ms)
                        } else {
                            pos
                        };
                        soloist.anchored = Instant::now();
                        if playing {
                            soloist.history_start_or_resume()
                        } else {
                            soloist.history_pause()
                        }
                    } else {
                        None
                    };
                    let vol_changed = if soloist.state.volume != snap.volume {
                        soloist.state.volume = snap.volume;
                        Some(snap.volume)
                    } else {
                        None
                    };
                    (seek, vol_changed, history_ev)
                };
                if let Some(ev) = history_ev {
                    host.record_soloist_history(ev);
                }
                if let Some(vol) = vol_changed {
                    host.soloist_set_initial_volume(vol);
                    let _ = host.set_engine_volume(vol).await;
                }
                if let Some(ms) = seek_to {
                    let _ = self.soloist_send(host, SoloistCommand::Seek(ms)).await;
                }
                if advanced {
                    self.publish_soloist(host);
                } else {
                    self.publish_soloist_transport(host);
                }
                self.changed.notify_one();
            }
            SoloistEvent::Error { message } => {
                if let Some(soloist) = self.soloist.lock().as_mut() {
                    if soloist.start.is_none() {
                        soloist.state.buffering = false;
                    }
                    soloist.state.error = message.clone();
                }
                host.emit("playback-action-error", message);
                self.publish_soloist_transport(host);
            }
            _ => {}
        }
    }

    /// Returns whether the event describes our item, and if so whether its
    /// occurrence advanced. The caller publishes once with the complete state.
    async fn reconcile_soloist_item<H: Host>(
        &self, host: &H, uri: &str, duration_ms: u32, snapshot_position: Option<u32>, playing: bool,
    ) -> Option<bool> {
        enum Outcome {
            Matched([Option<ExternalHistoryEvent>; 2]),
            GaplessAdvance(usize, Option<ExternalHistoryEvent>),
            TakeOverNext,
            Released(Option<ExternalHistoryEvent>),
        }
        if uri.is_empty() {
            return None;
        }
        let outcome = {
            let mut guard = self.soloist.lock();
            let soloist = guard.as_mut()?;
            if soloist.loaded_row.is_none() {
                return None;
            }
            let boundary = playing && snapshot_position.map_or_else(|| soloist.is_near_end(), |pos| soloist.rewound_at_end(pos));
            if soloist.state.current_uri != uri && soloist.start.is_some() {
                return None;
            }
            let from_queue = self.soloist_queue.lock().first().is_some_and(|front| front == uri);
            let prequeued_match = soloist
                .prequeued
                .as_ref()
                .is_some_and(|(_, pre_uri)| pre_uri == uri)
                && (soloist.state.current_uri != uri
                    || (soloist.state.repeat != "track" && soloist.start.is_none() && boundary));
            let outcome = if prequeued_match {
                let (next_row, _) = soloist.prequeued.take().unwrap();
                if let Some(next_row) = next_row.filter(|&row| soloist.next_row() == Some(row) && soloist.state.repeat != "track") {
                    let finish_ev = soloist.history_finalize(true);
                    Outcome::GaplessAdvance(next_row, finish_ev)
                } else {
                    Outcome::TakeOverNext
                }
            } else if soloist.state.current_uri == uri {
                if soloist.state.repeat != "track" && soloist.start.is_none()
                    && (soloist.boundary_at.is_some() || (boundary && snapshot_position.is_some()))
                {
                    soloist.boundary_at.get_or_insert_with(Instant::now);
                    let pause_ev = soloist.history_pause();
                    drop(guard);
                    if let Some(ev) = pause_ev {
                        host.record_soloist_history(ev);
                    }
                    self.changed.notify_one();
                    return None;
                }
                let mut repeat_events = [None, None];
                if soloist.state.repeat == "track" && soloist.start.is_none() && boundary {
                    repeat_events[0] = soloist.history_finalize(true);
                    soloist.state.position_ms = snapshot_position.unwrap_or(0);
                    soloist.anchored = Instant::now();
                    if playing && !soloist.state.buffering {
                        repeat_events[1] = soloist.history_start_or_resume();
                    }
                }
                if soloist.last_loaded_uri.as_deref() != Some(uri) {
                    soloist.last_loaded_uri = Some(uri.to_owned());
                }
                if let Some(start) = soloist.start.as_mut() {
                    start.awaiting_item = false;
                }
                if duration_ms > 0 {
                    soloist.state.duration_ms = duration_ms;
                }
                Outcome::Matched(repeat_events)
            } else if boundary || (playing && from_queue) {
                // The track ended, or another controller skipped it, onto an
                // entry that is not next here.
                Outcome::TakeOverNext
            } else {
                // Another Spotify client took control. Keep our queue staged
                // without applying that client's transport to it.
                let (_, history_ev) = soloist.reset_session();
                Outcome::Released(history_ev)
            };
            // Soloist moved onto this entry; its queue event follows.
            if from_queue && !matches!(outcome, Outcome::Matched(_)) {
                self.soloist_queue.lock().remove(0);
            }
            outcome
        };
        match outcome {
            Outcome::Matched(events) => {
                for ev in events.into_iter().flatten() {
                    host.record_soloist_history(ev);
                }
                Some(false)
            }
            Outcome::GaplessAdvance(row, finish_ev) => {
                if let Some(ev) = finish_ev {
                    host.record_soloist_history(ev);
                }
                let view = match host.engine(Some(EngineOp::Cursor { index: row, position_ms: 0, preserve_playlist: true })).await {
                    Ok(view) => view,
                    Err(error) => {
                        self.stop_soloist_with_error(host, &error).await;
                        return None;
                    }
                };
                let start_ev = {
                    let mut guard = self.soloist.lock();
                    let soloist = guard.as_mut()?;
                    if let Some(prev) = soloist.state.current_index {
                        soloist.push_history(prev);
                    }
                    soloist.loaded_row = Some(row);
                    soloist.adopt_view(view, Remap::Keep);
                    soloist.show_row(Some(row));
                    soloist.last_loaded_uri = Some(uri.to_owned());
                    soloist.start = None;
                    soloist.tick_backoff_until = None;
                    soloist.boundary_at = None;
                    if duration_ms > 0 {
                        soloist.state.duration_ms = duration_ms;
                    }
                    soloist.state.position_ms = 0;
                    soloist.state.playing = true;
                    soloist.state.buffering = false;
                    soloist.anchored = Instant::now();
                    soloist.history_start_or_resume()
                };
                if let Some(ev) = start_ev {
                    host.record_soloist_history(ev);
                }
                Some(true)
            }
            Outcome::TakeOverNext => {
                self.advance_soloist_after_end(host).await;
                None
            }
            Outcome::Released(history_ev) => {
                if let Some(ev) = history_ev {
                    host.record_soloist_history(ev);
                }
                self.publish_soloist_transport(host);
                self.changed.notify_one();
                None
            }
        }
    }

    async fn watch_with_soloist<H: Host>(
        &self,
        host: &H,
        mut soloist_events: tokio::sync::broadcast::Receiver<SessionEvent>,
    ) {
        loop {
            let visible = self.visible.load(Ordering::Relaxed);
            let remote_delay = self
                .remote
                .lock()
                .as_ref()
                .filter(|remote| remote.polling)
                .and_then(|remote| reconcile_delay(remote, visible));
            let soloist_delay = if remote_delay.is_none()
                && self.remote.lock().is_none()
                && self.soloist_backend.load(Ordering::Relaxed)
            {
                self.soloist.lock().as_ref().and_then(SoloistLocal::wake_at)
                    .map(|at| at.saturating_duration_since(Instant::now()))
            } else {
                None
            };
            let timer = remote_delay.or(soloist_delay);
            match timer {
                Some(delay) => {
                    tokio::select! {
                        _ = self.changed.notified() => continue,
                        event = soloist_events.recv() => {
                            match event {
                                Ok(event) => self.handle_session_event(host, Some(event)).await,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) =>
                                    self.handle_session_event(host, None).await,
                            }
                            continue;
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                None => {
                    tokio::select! {
                        _ = self.changed.notified() => continue,
                        event = soloist_events.recv() => {
                            match event {
                                Ok(event) => self.handle_session_event(host, Some(event)).await,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) =>
                                    self.handle_session_event(host, None).await,
                            }
                            continue;
                        }
                    }
                }
            }
            let _operation = self.operation.lock().await;
            if self.remote.lock().as_ref().is_some_and(|remote| remote.polling) {
                self.reconcile(host).await;
            } else if self.remote.lock().is_none() && self.soloist_backend.load(Ordering::Relaxed) {
                self.soloist_tick(host).await;
            }
        }
    }

    async fn handle_session_event<H: Host>(&self, host: &H, event: Option<SessionEvent>) {
        let _operation = self.operation.lock().await;
        let current = self.sync_soloist_session(host);
        if let Some(event) = event.filter(|event| event.session_id == current) {
            self.handle_soloist_event(host, event.event).await;
        }
    }

    async fn reconcile<H: Host>(&self, host: &H) {
        let Err(error) = self.sync(host).await else { return; };
        if !personal_api::is_transient(&error) {
            self.suspend(host, &error);
            return;
        }
        let surface = self.remote.lock().as_mut().is_some_and(|remote| {
            remote.failures = remote.failures.saturating_add(1);
            if remote.failures >= 3 { remote.state.error = error; true } else { false }
        });
        if surface { self.publish_transport(host); }
    }
}

/// When the watcher next reads the device; `None` waits for a change.
/// Commands are confirmed quickly with bounded retries. A visible window
/// reads the device regularly, playing or paused, and at the projected track
/// end. Hidden, only an owned window that plays is read, at its track end: it
/// must be extended, continue its repeat lap or stop autoplay, and the media
/// flyout and keys must stay right. Anything else hidden does no work.
fn reconcile_delay(remote: &Remote, visible: bool) -> Option<Duration> {
    if remote.failures > 0 { return Some(Duration::from_secs(1 << remote.failures.min(6)).min(MAX_BACKOFF)); }
    if let Some(pending) = &remote.pending { return Some(Duration::from_millis(750 << pending.retries.min(3))); }
    if remote.start_intent.is_some() || remote.repeat_dirty || remote.pause_dirty { return Some(Duration::from_millis(750)); }
    if remote.refresh { return Some(Duration::ZERO); }
    let track_end = (remote.state.playing && remote.state.duration_ms > 0).then(|| {
        Duration::from_millis(u64::from(remote.state.duration_ms.saturating_sub(remote.position())) + 750)
    });
    if visible { return Some(track_end.map_or(VISIBLE_POLL, |end| end.min(VISIBLE_POLL))); }
    track_end.filter(|_| remote.kind() == Kind::Owned)
}

/// The engine's order from the device's row `current`, derived from the
/// engine's own order after `anchor`. After the device's row was removed,
/// `current` is `None` and `cut` is where that row was. `None` when the
/// engine's order does not reach back that far (sequential, without repeat,
/// behind the engine's own row): the engine must be re-anchored.
fn order_from(
    anchor: Option<usize>,
    plan: &[usize],
    priority_count: usize,
    shuffle: bool,
    repeat: &str,
    current: Option<usize>,
    cut: usize,
    consumed: &HashSet<usize>,
) -> Option<Vec<usize>> {
    if anchor == current && consumed.iter().all(|row| Some(*row) == current) {
        return Some(plan.to_vec());
    }
    if priority_count > 0 && anchor != current {
        if current.is_none() {
            return Some(anchor.into_iter().chain(plan.iter().copied()).collect());
        }
        return None;
    }
    if shuffle {
        // Shuffle's plan is a bag of draws: the device has spent some of them.
        return Some(anchor.into_iter().chain(plan.iter().copied())
            .filter(|row| Some(*row) != current && !consumed.contains(row)).collect());
    }
    let after = |row: usize| match current { Some(current) => row > current, None => row >= cut };
    if repeat == "context" {
        // One sequential lap holds every eligible row once: begin it after the device's row.
        let mut lap = plan.to_vec();
        lap.sort_unstable();
        lap.dedup();
        let split = lap.partition_point(|row| !after(*row));
        lap.rotate_left(split);
        return Some(lap);
    }
    if anchor.is_some_and(|anchor| cut < anchor) { return None; }
    Some(anchor.into_iter().chain(plan.iter().copied()).filter(|row| after(*row)).collect())
}

/// The rows after the device's row that Spotify can play, as many as fit;
/// `cycle` repeats the order (one lap) until they do.
fn window_tail(rows: &[Track], order: &[usize], cycle: bool) -> Vec<usize> {
    let playable = order.iter().copied().filter(|row| rows.get(*row).is_some_and(remote_playable));
    if cycle { playable.cycle().take(WINDOW - 1).collect() } else { playable.take(WINDOW - 1).collect() }
}

/// Whether Spotify's remaining entries fall short of `tail`: a different
/// order, or running low while the order goes on.
fn window_differs(window: &Window, current: usize, tail: &[usize]) -> bool {
    if window.stale || window.rows.get(window.at) != Some(&Some(current)) { return true; }
    let held = &window.rows[window.at + 1..];
    let prefix = held.len() <= tail.len() && held.iter().zip(tail).all(|(held, row)| *held == Some(*row));
    !prefix || held.len() < LOW_WATER && tail.len() > held.len()
}

fn next_revision(revision: u64) -> u64 { revision % MAX_REVISION + 1 }

fn projected_position(state: &PlaybackState, elapsed: Duration) -> u32 {
    project(state.position_ms, state.playing, state.duration_ms, elapsed)
}

fn project(position_ms: u32, playing: bool, duration_ms: u32, elapsed: Duration) -> u32 {
    let position = if playing { position_ms.saturating_add(elapsed.as_millis().min(u32::MAX as u128) as u32) } else { position_ms };
    if duration_ms == 0 { position } else { position.min(duration_ms) }
}

fn item_uri(player: &PlayerState) -> &str {
    player.item.as_ref().and_then(|item| item["uri"].as_str()).unwrap_or_default()
}

fn remote_playable(track: &Track) -> bool { validate_remote_track(track).is_ok() }

fn validate_remote_track(track: &Track) -> Result<(), String> {
    if track.unavailable { return Err("This item is unavailable for playback".into()); }
    let id = track.uri.strip_prefix("spotify:track:").or_else(|| track.uri.strip_prefix("spotify:episode:"));
    if !id.is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric())) {
        return Err("Remote playback requires a Spotify track or episode URI".into());
    }
    Ok(())
}

fn track_from_player(item: &Value) -> Result<Track, String> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let uri = item["uri"].as_str().ok_or("Spotify playback item has no URI")?;
    let episode = item["type"] == "episode";
    let album = if episode { &item["show"] } else { &item["album"] };
    let images = if episode { &item["images"] } else { &album["images"] };
    let artists = item["artists"].as_array();
    Ok(Track {
        id: text(&item["id"]), uri: uri.to_owned(), name: text(&item["name"]),
        artist_names: if episode { vec![text(&album["publisher"])] } else { artists.map(|a| a.iter().map(|v| text(&v["name"])).collect()).unwrap_or_default() },
        artist_ids: artists.map(|a| a.iter().map(|v| text(&v["id"])).collect()).unwrap_or_default(),
        artist_id: artists.and_then(|a| a.first()).map(|a| text(&a["id"])).unwrap_or_default(),
        album_id: text(&album["id"]), album_name: text(&album["name"]),
        cover_url: images.as_array().and_then(|a| a.first()).map(|image| text(&image["url"])).unwrap_or_default(),
        duration_ms: item["duration_ms"].as_u64().unwrap_or(0).min(u32::MAX as u64) as u32,
        ..Track::default()
    })
}

struct AppHost<'a> {
    app: &'a AppHandle,
    host: &'a EngineHost,
    personal: &'a PersonalApi,
    soloist: &'a SoloistManager,
}

impl Host for AppHost<'_> {
    async fn spotify(&self, method: Method, path: String, body: Option<Value>) -> Result<Option<Value>, String> {
        self.personal.player(self.app, method, &path, body).await
    }

    async fn cloud_devices(&self) -> Result<Vec<Device>, String> { self.personal.devices(self.app).await }
    async fn discover_connect_devices(&self) -> Result<Vec<ConnectDevice>, String> { self.host.discover_connect_devices().await }
    async fn activate_connect_device(&self, device_id: &str) -> Result<(), String> { self.host.activate_connect_device(device_id).await }

    async fn engine(&self, op: Option<EngineOp<'_>>) -> Result<EngineView, String> {
        let mut lines = self.host.subscribe_lines();
        match op {
            None => {}
            Some(EngineOp::Restore { queue, index, position_ms, context, automatic }) => self.host.restore_queue(queue, index, position_ms, context, automatic, false).await?,
            Some(EngineOp::Cursor { index, position_ms, preserve_playlist }) => self.host.set_queue_cursor(index, position_ms, preserve_playlist).await?,
            Some(EngineOp::SelectPausedRow(index)) => self.host.select_paused_queue_row(index).await?,
            Some(EngineOp::Add(track, context)) => self.host.add_queue(track, context).await?,
            Some(EngineOp::AddBatch(tracks, context, background)) => self.host.add_queue_batch(tracks, context, background).await?,
            Some(EngineOp::PlayNext(track, context)) => self.host.play_next(track, context).await?,
            Some(EngineOp::PlayNextBatch(tracks, context)) => self.host.play_next_batch(tracks, context).await?,
            Some(EngineOp::Remove(index)) => self.host.remove_queue(index).await?,
            Some(EngineOp::RemoveBatch(indices)) => self.host.remove_queue_batch(indices.to_vec()).await?,
            Some(EngineOp::Move(from, to)) => self.host.move_queue(from, to).await?,
            Some(EngineOp::MoveUpcoming(from, to, target_priority)) => self.host.move_upcoming(from, to, target_priority).await?,
            Some(EngineOp::ClearUpcoming(priority_only)) => self.host.clear_upcoming(priority_only).await?,
            Some(EngineOp::Shuffle(enabled)) => self.host.set_shuffle(enabled).await?,
            Some(EngineOp::Repeat(mode)) => self.host.set_repeat(mode).await?,
            Some(EngineOp::PlayOnlyTrack(track, context)) => self.host.play_only_track_mode(track.clone(), context.to_owned(), false).await?,
            Some(EngineOp::ResumePlaylistQueue(id, members)) => self.host.resume_playlist_queue_mode(id.to_owned(), members.map(|m| m.to_vec()), false).await?,
        }
        let metadata = self.host.queue_metadata(None).await?;
        self.host.drain_events().await;
        let mut state = None;
        loop {
            match lines.try_recv() {
                Ok(StateLine::State(line)) => state = Some(line),
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
        if state.is_none() { state = self.host.current_state(); }
        Ok(EngineView {
            state,
            upcoming: metadata.upcoming,
            priority_count: metadata.priority_count,
            repeat_current_on_eof: metadata.repeat_current_on_eof,
        })
    }

    async fn startup_restored(&self) -> Result<(), String> {
        tokio::time::timeout(STARTUP_RESTORE_WAIT, self.host.startup_restore_settled())
            .await
            .map_err(|_| SIGNING_IN.to_owned())
    }

    async fn exclusions(&self, context: &str) -> Result<Vec<String>, String> {
        Ok(self.host.queue_metadata(Some(context)).await?.excluded_track_ids)
    }

    async fn pause_engine(&self) -> Result<(), String> {
        self.host.pause().await?;
        self.host.drain_events().await;
        Ok(())
    }

    async fn save_soloist_cursor(&self, index: usize, position_ms: u32) -> Result<(), String> {
        self.host.set_queue_cursor(index, position_ms, true).await?;
        self.host.drain_events().await;
        Ok(())
    }

    async fn local(&self, action: Action) -> Result<(), String> {
        match action {
            Action::Play => self.host.play().await,
            Action::Pause => self.host.pause().await,
            Action::Toggle => if self.host.is_playing() { self.host.pause().await } else { self.host.play().await },
            Action::Next => self.host.next().await,
            Action::Previous => self.host.previous().await,
            Action::Seek(ms) => self.host.seek(ms).await,
            Action::Volume(percent) => self.host.set_volume(percent).await,
            Action::Shuffle(enabled) => self.host.set_shuffle(enabled).await,
            Action::Repeat(mode) => self.host.set_repeat(&mode).await,
            Action::Speed(speed) => self.host.set_playback_speed(speed).await,
            Action::Queue(queue, index, context, automatic, paused) => self.host.play_queue(queue, index, 0, &context, automatic, paused).await,
            Action::Index(index) => self.host.play_queue_index(index).await,
            Action::Add(track, context) => self.host.add_queue(&track, &context).await,
            Action::AddBatch(tracks, context, background) => self.host.add_queue_batch(&tracks, &context, background).await,
            Action::PlayNext(track, context) => self.host.play_next(&track, &context).await,
            Action::PlayNextBatch(tracks, context) => self.host.play_next_batch(&tracks, &context).await,
            Action::Remove(index) => self.host.remove_queue(index).await,
            Action::RemoveBatch(indices) => self.host.remove_queue_batch(indices).await,
            Action::Move(from, to) => self.host.move_queue(from, to).await,
            Action::MoveUpcoming(from, to, target_priority) => self.host.move_upcoming(from, to, target_priority).await,
            Action::ClearUpcoming(priority_only) => self.host.clear_upcoming(priority_only).await,
            Action::Preview(track, cuts, loop_range, ms, lease) => self.host.preview_track_edit(&track, &cuts, loop_range, ms, lease).await,
            Action::RestorePreview(lease) => self.host.restore_preview(lease).await,
            Action::ResumePlaylistQueue(id, members) => self.host.resume_playlist_queue(id, members).await,
            Action::PlayOnlyTrack(track, context) => self.host.play_only_track(track, context).await,
        }
    }

    async fn playlist_row(
        &self,
        selection: PlaylistRows<Vec<Track>>,
        index: usize,
        context: &str,
        output: &str,
        start: PlaylistRowStart,
    ) -> Result<Option<PlayedPlaylistRow>, String> {
        self.host.play_playlist_row(selection, index, context, output, start).await
    }

    fn local_state(&self) -> PlaybackState {
        let managed = self.app.state::<Mutex<AppState>>();
        let guard = managed.lock();
        if guard.playback.preview { return guard.playback.clone(); }
        self.host.current_state().unwrap_or_else(|| guard.playback.clone())
    }

    fn publish_local(&self) {
        let playback = self.app.state::<Mutex<AppState>>().lock().playback.clone();
        let _ = self.app.emit("state", PlaybackEvent::new(&playback, true, true));
        media_keys::update_state(&playback);
    }

    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) { let _ = self.app.emit(event, payload); }

    fn media(&self, state: &PlaybackState) { media_keys::update_state(state); }

    fn media_position(&self, position_ms: u32) { media_keys::update_position(position_ms); }

    fn soloist_logged_in(&self) -> Result<(), String> {
        let status = self.soloist.status();
        if self.soloist.is_connected() && status.logged_in {
            Ok(())
        } else {
            Err(self.soloist.not_ready_message())
        }
    }

    fn soloist_session_id(&self) -> u64 { self.soloist.session_id() }

    async fn soloist_send(&self, session_id: u64, cmd: SoloistCommand) -> Result<(), String> {
        self.soloist.send(session_id, cmd).await
    }

    fn soloist_set_initial_volume(&self, percent: u8) {
        self.soloist.set_initial_volume(percent);
    }

    async fn set_engine_volume(&self, percent: u8) -> Result<(), String> {
        self.host.set_volume(percent).await
    }

    fn record_soloist_history(&self, event: ExternalHistoryEvent) {
        if !crate::presentation::active() {
            self.host.record_external_history(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use crate::types::QueueReceipt;

    fn track(id: &str) -> Track { Track { id: id.into(), uri: format!("spotify:track:{id}"), name: id.into(), duration_ms: 100_000, ..Track::default() } }

    #[test]
    fn remote_snapshots_cannot_reintroduce_invalidated_local_download_marks() {
        let core = Core::default();
        let row = Track { cached: true, ..track("a") };
        *core.remote.lock() = Some(Remote::new(PlaybackState { queue: vec![row].into(),
            cached_ids: Some(vec!["a".into()]), ..Default::default() }, true));
        core.apply_cache_marks(false, &["a".into()], &[]);
        assert!(!core.snapshot().unwrap().queue[0].cached);
        assert!(core.snapshot().unwrap().cached_ids.is_none());
        core.apply_cache_marks(false, &["a".into()], &["a".into()]);
        assert!(core.snapshot().unwrap().queue[0].cached);
        core.apply_cache_marks(true, &[], &[]);
        assert!(!core.snapshot().unwrap().queue[0].cached);
    }

    fn device() -> Value {
        json!({"id":"phone", "name":"Phone", "type":"Smartphone", "is_active":true, "is_private_session":false, "is_restricted":false, "volume_percent":35, "supports_volume":true})
    }

    fn reading(uri: &str, playing: bool, progress: u32) -> Value {
        json!({"device": device(), "is_playing": playing, "progress_ms": progress, "shuffle_state": false, "repeat_state": "off",
            "item": {"id": uri.rsplit(':').next(), "uri": uri, "name": uri, "type": "track", "duration_ms": 100_000}})
    }

    /// A local stand-in for the Spotify Web API: it answers player reads from
    /// what the test sets and records every request.
    #[derive(Default)]
    struct Spotify {
        player: Option<Value>,
        queue: Vec<Value>,
        devices: Option<Vec<Value>>,
        device_responses: VecDeque<Result<Vec<Value>, u16>>,
        failures: std::collections::VecDeque<u16>,
        write_failures: std::collections::VecDeque<u16>,
        write_acknowledgement: Option<String>,
        queue_failures: std::collections::VecDeque<u16>,
        log: Vec<(String, String, Option<Value>)>,
    }

    impl Spotify {
        /// Requests other than reads, as `METHOD path?query`.
        fn writes(&self) -> Vec<String> {
            self.log.iter().filter(|(method, ..)| method != "GET").map(|(method, path, _)| format!("{method} {path}")).collect()
        }
        fn last_play(&self) -> Option<Value> {
            self.log.iter().rev().find(|(method, path, _)| method == "PUT" && path.starts_with("me/player/play?")).and_then(|(.., body)| body.clone())
        }
        fn reads_of(&self, wanted: &str) -> usize {
            self.log.iter().filter(|(method, path, _)| method == "GET" && path.split('?').next() == Some(wanted)).count()
        }
    }

    /// The engine's queue semantics, sequential + priority tier, without audio.
    struct FakeEngine {
        rows: Vec<Track>,
        current: Option<usize>,
        repeat: String,
        revision: u64,
        playing: bool,
        position_ms: u32,
        volume: u8,
        ops: Vec<String>,
        excluded: HashSet<String>,
        repeat_current_on_eof: bool,
        suspended_playlist: Option<(Vec<Track>, usize, u32)>,
        priority_queue: VecDeque<usize>,
        priority_rows: HashSet<usize>,
        context_anchor: Option<usize>,
    }

    impl FakeEngine {
        fn upcoming_with_priority(&self) -> (Vec<usize>, usize) {
            if self.repeat_current_on_eof {
                return (Vec::new(), 0);
            }
            let eligible = |row: &usize| !self.rows[*row].unavailable && !self.excluded.contains(&self.rows[*row].id);
            let mut upcoming: Vec<usize> = self
                .priority_queue
                .iter()
                .copied()
                .filter(|row| Some(*row) != self.current && eligible(row))
                .collect();
            let p_count = upcoming.len();
            let Some(current) = self.current else {
                upcoming.extend((0..self.rows.len()).filter(|r| !self.priority_rows.contains(r) && eligible(r)));
                return (upcoming, p_count);
            };
            let start = self.context_anchor.unwrap_or(current + 1).min(self.rows.len());
            upcoming.extend((start..self.rows.len()).filter(|r| !self.priority_rows.contains(r) && eligible(r)));
            if self.repeat == "context" {
                upcoming.extend((0..start).filter(|r| !self.priority_rows.contains(r) && eligible(r)));
            }
            (upcoming, p_count)
        }
        fn state(&self) -> PlaybackState {
            let (upcoming, priority_count) = self.upcoming_with_priority();
            PlaybackState { queue: self.rows.as_slice().into(), current_index: self.current, queue_revision: self.revision, repeat: self.repeat.clone(),
                upcoming: upcoming.into(), priority_count, playing: self.playing, position_ms: self.position_ms, auth_state: "ready".into(), ready: true,
                current_uri: self.current.map(|row| self.rows[row].uri.clone()).unwrap_or_default(),
                context: self.current.map(|row| self.rows[row].context.clone()).unwrap_or_default(),
                duration_ms: 100_000, volume: self.volume, ..PlaybackState::default() }
        }
        fn view(&self) -> EngineView {
            let (upcoming, priority_count) = self.upcoming_with_priority();
            EngineView { state: Some(self.state()), upcoming, priority_count,
                repeat_current_on_eof: self.repeat_current_on_eof }
        }
        fn apply(&mut self, op: Option<EngineOp<'_>>) -> EngineView {
            let Some(op) = op else { return self.view(); };
            match op {
                EngineOp::Cursor { index, position_ms, .. } => {
                    self.ops.push(format!("cursor {index} {position_ms}"));
                    if self.priority_rows.contains(&index) {
                        if self.context_anchor.is_none() {
                            if let Some(cur) = self.current.filter(|c| !self.priority_rows.contains(c)) {
                                self.context_anchor = Some(cur + 1);
                            }
                        }
                        self.priority_queue.retain(|&r| r != index);
                    } else {
                        self.context_anchor = None;
                    }
                    self.current = Some(index);
                    self.position_ms = position_ms;
                    return self.view();
                }
                EngineOp::SelectPausedRow(index) => {
                    self.current = Some(index);
                    self.position_ms = 0;
                    return self.view();
                }
                EngineOp::Restore { queue, index, position_ms, .. } => {
                    self.ops.push(format!("restore {index} {position_ms}"));
                    self.rows = queue.to_vec();
                    self.current = (!queue.is_empty()).then_some(index);
                    self.position_ms = position_ms;
                    self.priority_queue.clear();
                    self.priority_rows.clear();
                    self.context_anchor = None;
                }
                EngineOp::Add(track, _) => {
                    self.ops.push(format!("add {}", track.id));
                    let idx = self.rows.len();
                    self.rows.push(track.clone());
                    self.priority_rows.insert(idx);
                    self.priority_queue.push_back(idx);
                }
                EngineOp::AddBatch(tracks, _, background) => {
                    self.ops.push("add batch".into());
                    let start = self.rows.len();
                    self.rows.extend_from_slice(tracks);
                    if !background {
                        for idx in start..self.rows.len() {
                            self.priority_rows.insert(idx);
                            self.priority_queue.push_back(idx);
                        }
                    }
                }
                EngineOp::PlayNext(track, _) => {
                    self.ops.push(format!("play_next {}", track.id));
                    let idx = self.rows.len();
                    self.rows.push(track.clone());
                    self.priority_rows.insert(idx);
                    self.priority_queue.push_front(idx);
                }
                EngineOp::PlayNextBatch(tracks, _) => {
                    self.ops.push("play_next_batch".into());
                    let start = self.rows.len();
                    self.rows.extend_from_slice(tracks);
                    for idx in (start..self.rows.len()).rev() {
                        self.priority_rows.insert(idx);
                        self.priority_queue.push_front(idx);
                    }
                }
                EngineOp::Remove(row) => {
                    self.ops.push(format!("remove {row}"));
                    let remap = Remap::Remove(row);
                    self.rows.remove(row);
                    self.current = self.current.and_then(|current| match remap.apply(current) {
                        Some(current) => Some(current),
                        None => (!self.rows.is_empty()).then(|| row.min(self.rows.len() - 1)),
                    });
                    self.priority_queue.retain_mut(|r| match remap.apply(*r) { Some(n) => { *r = n; true } None => false });
                    self.priority_rows = self.priority_rows.iter().filter_map(|&r| remap.apply(r)).collect();
                    self.context_anchor = self.context_anchor.map(|a| if row < a { a - 1 } else { a });
                }
                EngineOp::RemoveBatch(indices) => {
                    self.ops.push(format!("remove_batch {}", indices.len()));
                    let remap = Remap::remove_many(indices);
                    let mut idx = 0;
                    self.rows.retain(|_| { let keep = !remap.removes(idx); idx += 1; keep });
                    self.current = self.current.and_then(|current| match remap.apply(current) {
                        Some(current) => Some(current),
                        None => (!self.rows.is_empty()).then_some(0),
                    });
                    self.priority_queue.retain_mut(|r| match remap.apply(*r) { Some(n) => { *r = n; true } None => false });
                    self.priority_rows = self.priority_rows.iter().filter_map(|&r| remap.apply(r)).collect();
                }
                EngineOp::Move(from, to) => {
                    self.ops.push(format!("move {from} {to}"));
                    let remap = Remap::Move(from, to);
                    let track = self.rows.remove(from);
                    self.rows.insert(to, track);
                    self.current = self.current.map(|current| remap.apply(current).unwrap());
                    for r in &mut self.priority_queue { *r = remap.apply(*r).unwrap(); }
                    self.priority_rows = self.priority_rows.iter().map(|&r| remap.apply(r).unwrap()).collect();
                }
                EngineOp::MoveUpcoming(from, to, target_priority) => {
                    self.ops.push(format!("move_upcoming {from} {to}"));
                    let (upcoming, p_count) = self.upcoming_with_priority();
                    if from < upcoming.len() && to < upcoming.len() {
                        let moved = upcoming[from];
                        let from_p = from < p_count;
                        let to_p = target_priority.unwrap_or(to < p_count);
                        if from_p && to_p {
                            let pq_from = self.priority_queue.iter().position(|&r| r == moved).unwrap();
                            let pq_to = self.priority_queue.iter().position(|&r| r == upcoming[to]).unwrap();
                            let r = self.priority_queue.remove(pq_from).unwrap();
                            self.priority_queue.insert(pq_to, r);
                        } else if !from_p && to_p {
                            self.priority_rows.insert(moved);
                            if to < p_count {
                                let pq_to = self.priority_queue.iter().position(|&r| r == upcoming[to]).unwrap();
                                self.priority_queue.insert(pq_to, moved);
                            } else {
                                self.priority_queue.push_back(moved);
                            }
                        } else if !from_p && !to_p {
                            let target = upcoming[to];
                            let adj = if moved < target { target - 1 } else { target };
                            let dest = if from < to { adj + 1 } else { adj };
                            let remap = Remap::Move(moved, dest);
                            let track = self.rows.remove(moved);
                            self.rows.insert(dest, track);
                            self.current = self.current.map(|c| remap.apply(c).unwrap());
                            for r in &mut self.priority_queue { *r = remap.apply(*r).unwrap(); }
                            self.priority_rows = self.priority_rows.iter().map(|&r| remap.apply(r).unwrap()).collect();
                        }
                    }
                }
                EngineOp::ClearUpcoming(priority_only) => {
                    self.ops.push(format!("clear_upcoming {priority_only}"));
                    let to_remove: Vec<usize> = if priority_only {
                        self.priority_queue.iter().copied().collect()
                    } else if let Some(cur) = self.current {
                        let mut set: HashSet<usize> = self.priority_queue.iter().copied().collect();
                        let start = self.context_anchor.unwrap_or(cur + 1).min(self.rows.len());
                        set.extend(start..self.rows.len());
                        set.remove(&cur);
                        set.into_iter().collect()
                    } else {
                        (0..self.rows.len()).collect()
                    };
                    if !to_remove.is_empty() {
                        let remap = Remap::remove_many(&to_remove);
                        let mut idx = 0;
                        self.rows.retain(|_| { let keep = !remap.removes(idx); idx += 1; keep });
                        self.current = self.current.and_then(|c| remap.apply(c));
                        self.priority_queue.retain_mut(|r| match remap.apply(*r) { Some(n) => { *r = n; true } None => false });
                        self.priority_rows = self.priority_rows.iter().filter_map(|&r| remap.apply(r)).collect();
                        if !priority_only {
                            self.context_anchor = None;
                        }
                    }
                }
                EngineOp::Shuffle(enabled) => self.ops.push(format!("shuffle {enabled}")),
                EngineOp::Repeat(mode) => { self.ops.push(format!("repeat {mode}")); self.repeat = mode.into(); }
                EngineOp::PlayOnlyTrack(track, _) => {
                    self.ops.push(format!("only {}", track.id));
                    let rows = std::mem::replace(&mut self.rows, vec![track.clone()]);
                    if let Some(current) = self.current.filter(|&row| rows[row].context.starts_with("playlist:")) {
                        self.suspended_playlist = Some((rows, current, self.position_ms));
                    }
                    self.current = Some(0);
                    self.position_ms = 0;
                    self.priority_queue.clear();
                    self.priority_rows.clear();
                    self.context_anchor = None;
                }
                EngineOp::ResumePlaylistQueue(id, _) => {
                    self.ops.push(format!("resume {id}"));
                    if let Some((rows, current, position)) = self.suspended_playlist.take() {
                        self.rows = rows;
                        self.current = Some(current);
                        self.position_ms = position;
                    } else {
                        self.position_ms = 12_000;
                    }
                }
            }
            self.revision += 1;
            self.view()
        }
    }

    struct TestHost {
        spotify: Arc<Mutex<Spotify>>,
        engine: Mutex<FakeEngine>,
        local_shown: Mutex<u32>,
        events: Mutex<Vec<Value>>,
        discovery: Mutex<Result<Vec<ConnectDevice>, String>>,
        discoveries: Mutex<usize>,
        activation: Mutex<Result<(), String>>,
        activations: Mutex<Vec<String>>,
        device_read_state: Mutex<Vec<(bool, usize)>>,
        soloist_logged_in: Mutex<Result<(), String>>,
        soloist_commands: Mutex<Vec<SoloistCommand>>,
        soloist_history: Mutex<Vec<ExternalHistoryEvent>>,
        soloist_session: AtomicU64,
        snapshot_error: Mutex<Option<String>>,
        engine_observer: Mutex<Option<Arc<Core>>>,
        /// `None` while the startup restore is pending.
        startup_restored: tokio::sync::watch::Sender<Option<Result<(), String>>>,
    }

    impl Host for TestHost {
        async fn spotify(&self, method: Method, path: String, body: Option<Value>) -> Result<Option<Value>, String> {
            let (status, answer) = {
                let mut spotify = self.spotify.lock();
                spotify.log.push((method.to_string(), path.clone(), body));
                match (method.as_str(), path.split('?').next().unwrap()) {
                    ("GET", "me/player") => match spotify.failures.pop_front() {
                        Some(status) => (status, None),
                        None => spotify.player.clone().map_or((204, None), |player| (200, Some(player))),
                    },
                    ("GET", "me/player/devices") => match spotify.device_responses.pop_front() {
                        Some(Ok(devices)) => (200, Some(json!({"devices": devices}))),
                        Some(Err(status)) => (status, None),
                        None => (200, Some(json!({"devices": spotify.devices.clone().unwrap_or_else(|| vec![device()])}))),
                    },
                    ("GET", "me/player/queue") => match spotify.queue_failures.pop_front() {
                        Some(status) => (status, None),
                        None => (200, Some(json!({"queue": spotify.queue}))),
                    },
                    _ => (
                        spotify.write_failures.pop_front().unwrap_or(if spotify.write_acknowledgement.is_some() { 200 } else { 204 }),
                        None,
                    ),
                }
            };
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            if !status.is_success() {
                return Err(personal_api::spotify_error(status));
            }
            Ok(if method == Method::GET { answer } else { None })
        }
        async fn cloud_devices(&self) -> Result<Vec<Device>, String> {
            self.device_read_state.lock().push((self.engine.lock().playing, self.spotify.lock().writes().len()));
            let response = self.spotify(Method::GET, "me/player/devices".into(), None).await?.unwrap_or_default();
            serde_json::from_value(response["devices"].clone()).map_err(|_| "Spotify returned an invalid devices response".into())
        }
        async fn discover_connect_devices(&self) -> Result<Vec<ConnectDevice>, String> {
            *self.discoveries.lock() += 1;
            // Move rather than requiring the protocol DTO to implement Clone.
            std::mem::replace(&mut *self.discovery.lock(), Ok(Vec::new()))
        }
        async fn activate_connect_device(&self, device_id: &str) -> Result<(), String> {
            self.activations.lock().push(device_id.into());
            self.activation.lock().clone()
        }
        async fn engine(&self, op: Option<EngineOp<'_>>) -> Result<EngineView, String> {
            if op.is_none() {
                if let Some(error) = self.snapshot_error.lock().take() {
                    return Err(error);
                }
            }
            let view = self.engine.lock().apply(op);
            if let Some(core) = self.engine_observer.lock().as_ref() {
                core.on_engine_state(self, view.state.as_ref().unwrap());
            }
            Ok(view)
        }
        async fn startup_restored(&self) -> Result<(), String> {
            let mut restored = self.startup_restored.subscribe();
            let restored = restored.wait_for(Option::is_some).await.unwrap();
            restored.clone().unwrap()
        }
        async fn exclusions(&self, _context: &str) -> Result<Vec<String>, String> { Ok(self.engine.lock().excluded.iter().cloned().collect()) }
        async fn pause_engine(&self) -> Result<(), String> {
            let mut engine = self.engine.lock();
            if engine.current.is_none() {
                return Err("the queue has no current track".into());
            }
            engine.playing = false;
            Ok(())
        }
        async fn save_soloist_cursor(&self, index: usize, position_ms: u32) -> Result<(), String> {
            self.engine.lock().apply(Some(EngineOp::Cursor { index, position_ms, preserve_playlist: true }));
            Ok(())
        }
        async fn local(&self, action: Action) -> Result<(), String> {
            if matches!(action, Action::Play) {
                self.engine.lock().playing = true;
            }
            Ok(())
        }
        async fn playlist_row(
            &self,
            selection: PlaylistRows<Vec<Track>>,
            index: usize,
            _: &str,
            output: &str,
            _: PlaylistRowStart,
        ) -> Result<Option<PlayedPlaylistRow>, String> {
            let mut engine = self.engine.lock();
            match selection {
                PlaylistRows::Rows(rows) => { engine.rows = rows; engine.revision += 1; }
                PlaylistRows::Reuse(receipt) if receipt.revision != engine.revision || receipt.install != output => return Ok(None),
                PlaylistRows::Reuse(_) => {}
            }
            engine.current = Some(index);
            engine.position_ms = 0;
            engine.playing = output.is_empty();
            Ok(Some(PlayedPlaylistRow {
                receipt: Some(QueueReceipt { revision: engine.revision, install: output.into() }),
                queue_revision: engine.revision,
            }))
        }
        fn local_state(&self) -> PlaybackState { self.engine.lock().state() }
        fn publish_local(&self) { *self.local_shown.lock() += 1; }
        fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) {
            if event == "state" { self.events.lock().push(serde_json::to_value(payload).unwrap()); }
        }
        fn media(&self, _state: &PlaybackState) {}
        fn media_position(&self, _position_ms: u32) {}
        fn soloist_logged_in(&self) -> Result<(), String> { self.soloist_logged_in.lock().clone() }
        fn soloist_session_id(&self) -> u64 { self.soloist_session.load(Ordering::Relaxed) }
        async fn soloist_send(&self, session_id: u64, cmd: SoloistCommand) -> Result<(), String> {
            if session_id != self.soloist_session_id() {
                return Err("Soloist disconnected".into());
            }
            self.soloist_commands.lock().push(cmd);
            Ok(())
        }
        fn soloist_set_initial_volume(&self, _percent: u8) {}
        async fn set_engine_volume(&self, percent: u8) -> Result<(), String> {
            self.engine.lock().volume = percent;
            Ok(())
        }
        fn record_soloist_history(&self, event: ExternalHistoryEvent) {
            self.soloist_history.lock().push(event);
        }
    }

    async fn fixture(rows: usize, playing: bool) -> (Core, TestHost) {
        let spotify = Arc::new(Mutex::new(Spotify::default()));
        let engine = FakeEngine { rows: (0..rows).map(|row| track(&format!("t{row}"))).collect(),
            current: (rows > 0).then_some(0), repeat: "off".into(), revision: 1, playing, position_ms: 0,
            volume: 50, ops: Vec::new(), excluded: HashSet::new(), repeat_current_on_eof: false,
            suspended_playlist: None, priority_queue: VecDeque::new(), priority_rows: HashSet::new(),
            context_anchor: None };
        let host = TestHost { spotify, engine: Mutex::new(engine),
            local_shown: Mutex::new(0), events: Mutex::new(Vec::new()), discovery: Mutex::new(Ok(Vec::new())),
            discoveries: Mutex::new(0), activation: Mutex::new(Err("Receiver was not discovered; refresh devices".into())),
            activations: Mutex::new(Vec::new()), device_read_state: Mutex::new(Vec::new()),
            soloist_logged_in: Mutex::new(Ok(())), soloist_commands: Mutex::new(Vec::new()),
            soloist_history: Mutex::new(Vec::new()),
            soloist_session: AtomicU64::new(0), snapshot_error: Mutex::new(None),
            engine_observer: Mutex::new(None),
            startup_restored: tokio::sync::watch::Sender::new(Some(Ok(()))) };
        (Core::default(), host)
    }

    fn receiver() -> ConnectDevice {
        ConnectDevice { id: "receiver".into(), name: "Living room".into(), kind: "AVR".into() }
    }

    fn cloud_receiver() -> Value {
        let mut receiver = device();
        receiver["id"] = json!("receiver");
        receiver["name"] = json!("Living room");
        receiver["type"] = json!("AVR");
        receiver
    }

    #[test]
    fn local_discovery_merges_by_id_without_overriding_cloud_capabilities() {
        let mut cloud = cloud_receiver();
        cloud["is_restricted"] = json!(true);
        cloud["volume_percent"] = json!(71);
        cloud["name"] = json!("Cloud name");
        let devices = vec![serde_json::from_value(cloud.clone()).unwrap(), serde_json::from_value(cloud.clone()).unwrap()];
        let result = merge_devices(devices, Ok(vec![receiver(), receiver(),
            ConnectDevice { id: "other".into(), name: "Kitchen".into(), kind: "Speaker".into() }]));
        assert_eq!(result.devices.len(), 2);
        assert_eq!(serde_json::to_value(&result.devices[0]).unwrap(), cloud);
        assert_eq!(result.devices[1].id.as_deref(), Some("other"));
        assert_eq!(result.devices[1].volume_percent, None);
        assert!(!result.devices[1].supports_volume);
        assert!(result.discovery_error.is_none());
    }

    #[tokio::test]
    async fn discovery_keeps_cloud_devices_and_exposes_lan_errors() {
        let (core, host) = fixture(2, true).await;
        *host.discovery.lock() = Err("Local network access denied".into());
        let result = core.devices(&host).await.unwrap();
        assert_eq!(result.devices.len(), 1);
        assert_eq!(result.devices[0].id.as_deref(), Some("phone"));
        assert_eq!(result.discovery_error.as_deref(), Some("Local network access denied"));
        assert_eq!(*host.discoveries.lock(), 1);
        assert!(host.engine.lock().playing);
        assert!(host.spotify.lock().writes().is_empty());
    }

    #[tokio::test]
    async fn disabled_or_unauthorized_devices_never_discover_or_activate() {
        for disabled in [false, true] {
            let (core, host) = fixture(2, true).await;
            if disabled { core.enabled.store(false, Ordering::Relaxed); }
            host.spotify.lock().device_responses.extend([Err(403), Err(403)]);
            assert!(core.devices(&host).await.is_err());
            assert!(core.select(&host, Some("receiver".into())).await.is_err());
            assert_eq!(*host.discoveries.lock(), 0);
            assert!(host.activations.lock().is_empty());
            assert!(host.engine.lock().playing);
            assert!(host.spotify.lock().writes().is_empty());
            if disabled { assert!(host.spotify.lock().log.is_empty()); }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn local_only_receiver_activates_then_waits_for_cloud_before_queue_transfer() {
        let (core, host) = fixture(3, true).await;
        *host.activation.lock() = Ok(());
        host.spotify.lock().device_responses.extend([Ok(vec![]), Ok(vec![]), Ok(vec![cloud_receiver()])]);
        core.select(&host, Some("receiver".into())).await.unwrap();
        assert_eq!(&*host.activations.lock(), &["receiver"]);
        assert_eq!(&*host.device_read_state.lock(), &[(true, 0), (true, 0), (true, 0)],
            "local playback and all transfers must wait for cloud visibility");
        assert!(!host.engine.lock().playing);
        assert_eq!(core.snapshot().unwrap().output_device_id, "receiver");
        assert_eq!(core.snapshot().unwrap().volume, 35);
        let spotify = host.spotify.lock();
        assert_eq!(spotify.reads_of("me/player/devices"), 3);
        let play = spotify.last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t1", "spotify:track:t2"]);
        assert_eq!(spotify.writes()[0], "PUT me/player");
    }

    #[tokio::test]
    async fn activation_failure_preserves_local_playback_without_transfer() {
        let (core, host) = fixture(2, true).await;
        *host.activation.lock() = Err("Receiver refused activation".into());
        let error = core.select(&host, Some("receiver".into())).await.unwrap_err();
        assert!(error.contains("Receiver refused activation"));
        assert_eq!(&*host.activations.lock(), &["receiver"]);
        assert!(host.engine.lock().playing);
        assert!(host.spotify.lock().writes().is_empty());
        assert!(core.snapshot().is_none());
    }

    #[tokio::test]
    async fn activation_visibility_authorization_failure_does_not_pause_or_transfer() {
        let (core, host) = fixture(2, true).await;
        *host.activation.lock() = Ok(());
        host.spotify.lock().device_responses.extend([Ok(vec![]), Err(403)]);
        let error = core.select(&host, Some("receiver".into())).await.unwrap_err();
        assert_eq!(error, personal_api::spotify_error(reqwest::StatusCode::FORBIDDEN));
        assert!(host.engine.lock().playing);
        assert!(host.spotify.lock().writes().is_empty());
        assert!(core.snapshot().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn activation_visibility_deadline_preserves_local_playback() {
        let (core, host) = fixture(2, true).await;
        *host.activation.lock() = Ok(());
        let error = core.select(&host, Some("receiver".into())).await.unwrap_err();
        assert!(error.contains("did not become available"));
        assert_eq!(&*host.activations.lock(), &["receiver"]);
        assert!(host.engine.lock().playing);
        assert!(host.spotify.lock().writes().is_empty());
        assert!(core.snapshot().is_none());
    }

    #[tokio::test]
    async fn cloud_devices_skip_activation_and_keep_restrictions() {
        for restricted in [false, true] {
            let (core, host) = fixture(2, true).await;
            let mut target = cloud_receiver();
            target["is_restricted"] = json!(restricted);
            host.spotify.lock().devices = Some(vec![target]);
            let result = core.select(&host, Some("receiver".into())).await;
            assert_eq!(result.is_err(), restricted);
            assert!(host.activations.lock().is_empty());
            assert_eq!(*host.discoveries.lock(), 0);
            if restricted {
                assert!(host.engine.lock().playing);
                assert!(host.spotify.lock().writes().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn failed_receiver_activation_preserves_selected_output_and_queue() {
        let (core, host) = owned(3).await;
        host.spotify.lock().log.clear();
        let before = core.snapshot().unwrap();
        assert!(core.select(&host, Some("receiver".into())).await.is_err());
        let after = core.snapshot().unwrap();
        assert_eq!(after.output_device_id, before.output_device_id);
        assert_eq!(after.current_index, before.current_index);
        assert_eq!(after.playing, before.playing);
        assert!(host.spotify.lock().writes().is_empty());
    }

    #[tokio::test]
    async fn taking_over_phone_playback_accepts_opaque_success_acknowledgements_and_starts_our_queue() {
        let (core, host) = fixture(3, true).await;
        {
            let mut spotify = host.spotify.lock();
            spotify.player = Some(reading("spotify:track:phone-started", true, 9000));
            spotify.write_acknowledgement = Some("opaque-player-acknowledgment".into());
        }
        core.select(&host, Some("phone".into())).await.unwrap();
        let state = core.snapshot().unwrap();
        assert!(state.error.is_empty());
        assert!(state.playing);
        assert!(!host.engine.lock().playing);
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t1", "spotify:track:t2"]);
        core.run(&host, Action::Pause).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        assert!(core.snapshot().unwrap().playing);
    }

    #[tokio::test]
    async fn selecting_paused_outputs_seeds_actual_device_volume_without_polling_or_commands() {
        for playing in [false, true] {
            for (volume, supported) in [(Some(35), true), (None, true), (None, false), (Some(0), true), (Some(35), false)] {
                let (core, host) = fixture(2, playing).await;
                host.engine.lock().volume = 80;
                let mut target = device();
                target["volume_percent"] = json!(volume);
                target["supports_volume"] = json!(supported);
                host.spotify.lock().devices = Some(vec![target.clone()]);
                core.select(&host, Some("phone".into())).await.unwrap();
                assert_eq!(core.snapshot().unwrap().volume, volume.unwrap_or(80));
                assert_eq!(remote(&core, |remote| remote.supports_volume), supported);
                if playing { core.run(&host, Action::Pause).await.unwrap(); }
                // Different output, including a Prepared queue that will never
                // poll player state until explicit Play.
                remote(&core, |remote| remote.state.volume = 80);
                target["id"] = json!("other");
                target["name"] = json!("Other");
                host.spotify.lock().devices = Some(vec![target]);
                host.spotify.lock().log.clear();
                core.select(&host, Some("other".into())).await.unwrap();
                let state = core.snapshot().unwrap();
                assert_eq!(state.output_device_id, "other");
                assert_eq!(state.volume, volume.unwrap_or(80));
                assert!(!state.playing);
                assert_eq!(remote(&core, |remote| remote.supports_volume), supported);
                assert_eq!(host.spotify.lock().writes(), ["PUT me/player"]);
                assert_eq!(host.spotify.lock().reads_of("me/player"), 0);
                if !supported {
                    assert!(core.run(&host, Action::Volume(70)).await.is_err());
                    assert_eq!(core.snapshot().unwrap().volume, volume.unwrap_or(80));
                    assert_eq!(host.spotify.lock().writes(), ["PUT me/player"]);
                }
            }
        }
    }

    async fn duplicate_window() -> (Core, TestHost) {
        let (core, host) = fixture(4, true).await;
        host.engine.lock().rows = vec![track("a"), track("a"), track("a"), track("b")];
        core.select(&host, Some("phone".into())).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:a", true, 1000));
        core.sync(&host).await.unwrap();
        host.spotify.lock().log.clear();
        (core, host)
    }

    #[tokio::test]
    async fn duplicate_occurrences_only_advance_on_observed_reset_not_near_end_or_repeated_reset() {
        let (core, host) = duplicate_window().await;
        for (uri, progress, expected) in [
            ("a", 99_000, 0), ("a", 99_000, 0), ("a", 0, 1), ("a", 0, 1),
            ("a", 99_000, 1), ("a", 99_000, 1), ("a", 500, 2), ("a", 500, 2),
            ("b", 500, 3),
        ] {
            host.spotify.lock().player = Some(reading(&format!("spotify:track:{uri}"), true, progress));
            core.sync(&host).await.unwrap();
            assert_eq!(core.snapshot().unwrap().current_index, Some(expected));
            assert_eq!(host.engine.lock().current, Some(expected));
        }
        assert!(host.spotify.lock().writes().is_empty(), "observed transitions must not restart the window");
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 0);
    }

    #[tokio::test]
    async fn sparse_or_missing_progress_and_command_confirmation_cannot_skip_another_duplicate() {
        let (core, host) = duplicate_window().await;
        remote(&core, |remote| remote.anchored -= Duration::from_secs(120));
        host.spotify.lock().player = Some(reading("spotify:track:a", true, 2000));
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(0), "projected end is not an observed reset");
        host.spotify.lock().player.as_mut().unwrap()["progress_ms"] = Value::Null;
        host.spotify.lock().player.as_mut().unwrap()["item"]["duration_ms"] = Value::Null;
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(0), "missing progress is not zero");
        host.spotify.lock().player = Some(reading("spotify:track:a", true, 99_000));
        core.sync(&host).await.unwrap();
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        // The old near-end reading is still pending; the reset confirms the
        // command's already-applied occurrence exactly once.
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        host.spotify.lock().player = Some(reading("spotify:track:a", true, 0));
        core.sync(&host).await.unwrap();
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(host.spotify.lock().writes(), ["POST me/player/next?device_id=phone"]);
    }

    #[tokio::test]
    async fn removing_a_paused_current_row_stays_staged_until_explicit_or_device_resume() {
        for device_resume in [false, true] {
            let (core, host) = owned(3).await;
            core.run(&host, Action::Pause).await.unwrap();
            host.spotify.lock().player = Some(reading("spotify:track:t0", false, 1000));
            core.sync(&host).await.unwrap();
            host.spotify.lock().log.clear();
            core.run(&host, Action::Remove(0)).await.unwrap();
            for _ in 0..3 { core.sync(&host).await.unwrap(); }
            let state = core.snapshot().unwrap();
            assert!(!state.playing);
            assert_eq!(state.current_uri, "spotify:track:t1");
            assert_eq!(state.current_index, Some(0));
            assert_eq!(state.position_ms, 0);
            assert!(host.spotify.lock().writes().is_empty());
            if device_resume {
                host.spotify.lock().player = Some(reading("spotify:track:t0", true, 1000));
                core.sync(&host).await.unwrap();
            } else {
                core.run(&host, Action::Play).await.unwrap();
            }
            assert_eq!(uris(&host.spotify.lock().last_play().unwrap()), ["spotify:track:t1", "spotify:track:t2"]);
            assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t1");
        }
    }

    #[tokio::test]
    async fn a_failed_replacement_retains_intent_without_relabeling_the_old_window() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.extend([502, 502]);
        assert!(core.run(&host, Action::Queue(vec![track("new0"), track("new1")], 0, String::new(), false, false)).await.is_err());
        core.reconcile(&host).await;
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:new0");
        assert!(!state.playing);
        assert!(!state.error.is_empty());
        remote(&core, |remote| {
            assert!(remote.start_intent.is_some());
            assert!(remote.polling);
            let Mode::Owned(window) = &remote.mode else { panic!("lost applied window"); };
            assert_eq!(window.uris, ["spotify:track:t0", "spotify:track:t1"]);
            assert_eq!(window.rows, [None, None]);
        });
        assert_eq!(host.spotify.lock().reads_of("me/player"), 0);
        core.reconcile(&host).await;
        assert_eq!(uris(&host.spotify.lock().last_play().unwrap()), ["spotify:track:new0", "spotify:track:new1"]);
        host.spotify.lock().player = Some(reading("spotify:track:new0", true, 200));
        core.sync(&host).await.unwrap();
        assert!(core.snapshot().unwrap().playing);
        assert!(core.snapshot().unwrap().error.is_empty());
        assert!(!remote(&core, |remote| remote.start_intent.is_some()));
        assert_eq!(remote(&core, |remote| remote.failures), 0);
    }

    #[tokio::test]
    async fn clearing_a_failed_replacement_stops_the_old_session_and_cancels_retry() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Queue(vec![track("new")], 0, String::new(), false, false)).await.is_err());
        assert!(!core.snapshot().unwrap().playing);
        host.spotify.lock().log.clear();
        core.run(&host, Action::Queue(Vec::new(), 0, String::new(), false, false)).await.unwrap();
        core.reconcile(&host).await;
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        assert!(core.snapshot().unwrap().queue.is_empty());
        assert!(!remote(&core, |remote| remote.polling || remote.start_intent.is_some()));
        assert!(host.engine.lock().rows.is_empty());
        assert!(!host.engine.lock().playing);
    }

    #[tokio::test]
    async fn a_failed_start_follows_occurrences_through_edits_and_seek_but_pause_cancels_it() {
        let (core, host) = owned(3).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Index(1)).await.is_err());
        core.run(&host, Action::Move(1, 2)).await.unwrap();
        core.run(&host, Action::Seek(4321)).await.unwrap();
        core.reconcile(&host).await;
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t1"]);
        assert_eq!(play["position_ms"], 4321);

        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Index(0)).await.is_err());
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t1", false, 4321));
        host.spotify.lock().log.clear();
        core.sync(&host).await.unwrap();
        assert!(!core.snapshot().unwrap().playing);
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t0");
        assert!(host.spotify.lock().writes().is_empty());
        assert!(!remote(&core, |remote| remote.start_intent.is_some()));
    }

    #[tokio::test]
    async fn eligibility_changes_replace_playing_order_but_stage_paused_order() {
        for paused in [false, true] {
            let (core, host) = owned(3).await;
            if paused {
                core.run(&host, Action::Pause).await.unwrap();
                host.spotify.lock().player = Some(reading("spotify:track:t0", false, 4321));
                core.sync(&host).await.unwrap();
            } else {
                remote(&core, |remote| remote.state.position_ms = 4321);
            }
            host.spotify.lock().log.clear();
            host.engine.lock().excluded.insert("t1".into());
            core.eligibility_changed(&host).await;
            let state = core.snapshot().unwrap();
            assert_eq!(state.current_uri, "spotify:track:t0");
            assert_eq!(state.playing, !paused);
            assert_eq!(state.upcoming.as_ref(), [2]);
            if paused {
                assert_eq!(state.position_ms, 4321);
                assert!(host.spotify.lock().writes().is_empty());
                core.run(&host, Action::Play).await.unwrap();
            }
            let play = host.spotify.lock().last_play().unwrap();
            assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t2"]);
            assert!((4321..5321).contains(&play["position_ms"].as_u64().unwrap()));
            host.spotify.lock().log.clear();
            core.run(&host, Action::Next).await.unwrap();
            assert_eq!(host.spotify.lock().writes(), ["POST me/player/next?device_id=phone"]);
            assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t2");
        }
    }

    #[tokio::test]
    async fn volume_and_native_previous_do_not_replace_the_window_and_local_return_is_paused() {
        let (core, host) = owned(3).await;
        core.run(&host, Action::Volume(73)).await.unwrap();
        assert_eq!(core.snapshot().unwrap().volume, 73);
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/volume?device_id=phone&volume_percent=73"]);
        core.run(&host, Action::Next).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 100));
        core.sync(&host).await.unwrap();
        host.spotify.lock().log.clear();
        core.run(&host, Action::Previous).await.unwrap();
        assert_eq!(host.spotify.lock().writes(), ["POST me/player/previous?device_id=phone"]);
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
        core.select(&host, None).await.unwrap();
        assert!(!host.engine.lock().playing);
        assert_eq!(host.engine.lock().current, Some(0));
        assert!(core.snapshot().is_none());
    }

    #[test]
    fn a_visible_window_reads_regularly_and_a_hidden_one_only_at_an_owned_track_end() {
        let window = Window { rows: vec![Some(0)], uris: vec!["spotify:track:t0".into()], at: 0, stale: false, expired: false };
        let mut remote = Remote::new(PlaybackState { playing: true, position_ms: 20000, duration_ms: 100000, ..PlaybackState::default() }, true);
        remote.mode = Mode::Owned(window);
        assert_eq!(reconcile_delay(&remote, true), Some(VISIBLE_POLL));
        let hidden = reconcile_delay(&remote, false).unwrap();
        assert!((Duration::from_millis(80_000)..=Duration::from_millis(80_750)).contains(&hidden), "only the track end: {hidden:?}");
        remote.state.position_ms = 99000;
        assert!(reconcile_delay(&remote, true).unwrap() <= Duration::from_millis(1750));
        assert!(reconcile_delay(&remote, false).unwrap() <= Duration::from_millis(1750));

        remote.state.playing = false;
        assert_eq!(reconcile_delay(&remote, true), Some(VISIBLE_POLL), "paused, but looked at");
        assert_eq!(reconcile_delay(&remote, false), None, "hidden and paused does no work");
        remote.mode = Mode::Foreign;
        remote.state.playing = true;
        assert_eq!(reconcile_delay(&remote, false), None, "the phone's own session is not watched while hidden");
        assert!(reconcile_delay(&remote, true).unwrap() <= VISIBLE_POLL);

        remote.refresh = true;
        assert_eq!(reconcile_delay(&remote, false), Some(Duration::ZERO));
        remote.expect(None, Some(true));
        assert_eq!(reconcile_delay(&remote, false), Some(Duration::from_millis(750)), "a command is confirmed even while hidden");
        remote.pending.as_mut().unwrap().retries = 100;
        assert_eq!(reconcile_delay(&remote, false), Some(Duration::from_secs(6)));
    }

    #[tokio::test]
    async fn failed_window_write_retains_additions_and_reconciles_without_resetting_position() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Add(track("added"), String::new())).await.is_err());
        assert_eq!(host.engine.lock().rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["t0", "t1", "added"]);
        remote(&core, |remote| {
            assert_eq!(remote.kind(), Kind::Owned);
            assert!(matches!(&remote.mode, Mode::Owned(window) if window.stale));
            assert_eq!(remote.state.current_index, Some(0));
        });
        core.reconcile(&host).await;
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:added", "spotify:track:t1"]);
        assert!(play["position_ms"].as_u64().unwrap() >= 1000);
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Owned);
    }

    #[tokio::test]
    async fn failed_foreign_queue_read_does_not_surrender_the_owned_order() {
        let (core, host) = owned(3).await;
        host.spotify.lock().player = Some(reading("spotify:track:phone", true, 100));
        host.spotify.lock().queue_failures.push_back(502);
        core.reconcile(&host).await;
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Owned);
        assert_eq!(core.snapshot().unwrap().queue.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["t0", "t1", "t2"]);
        core.reconcile(&host).await;
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Foreign);
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:phone");
        assert_eq!(host.engine.lock().current, Some(0));
    }

    #[tokio::test]
    async fn consecutive_copies_advance_occurrences_without_double_counting_own_next() {
        let (core, host) = fixture(3, true).await;
        host.engine.lock().rows[1] = track("t0");
        core.select(&host, Some("phone".into())).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 5000));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| remote.anchored -= Duration::from_secs(100));
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 200));
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(host.engine.lock().current, Some(1));
        core.run(&host, Action::Previous).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 0));
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
        core.run(&host, Action::Next).await.unwrap();
        core.sync(&host).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
    }

    #[tokio::test]
    async fn explicit_empty_queue_clears_both_arrays_and_never_restores_old_rows() {
        let (core, host) = owned(2).await;
        core.run(&host, Action::Queue(Vec::new(), 0, String::new(), false, false)).await.unwrap();
        let events = host.events.lock();
        let clear = events.iter().rev().find(|event| event.get("queue").is_some()).unwrap();
        assert_eq!(clear["queue"], json!([]));
        assert_eq!(clear["upcoming"], json!([]));
        drop(events);
        core.select(&host, None).await.unwrap();
        assert!(host.engine.lock().rows.is_empty());
        assert_eq!(host.engine.lock().current, None);
    }

    #[tokio::test]
    async fn a_paused_edit_stages_new_order_until_resume_and_clears_recovered_error() {
        let (core, host) = owned(3).await;
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", false, 1000));
        core.sync(&host).await.unwrap();
        host.spotify.lock().log.clear();
        core.run(&host, Action::Move(2, 1)).await.unwrap();
        assert!(host.spotify.lock().writes().is_empty());
        assert_eq!(core.snapshot().unwrap().upcoming.as_ref(), [1, 2]);
        remote(&core, |remote| remote.state.error = "old failure".into());
        core.run(&host, Action::Play).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t2", "spotify:track:t1"]);
        assert_eq!(play["position_ms"], 1000);
        assert!(core.snapshot().unwrap().error.is_empty());
    }

    #[tokio::test]
    async fn repeat_write_failure_retries_without_mistaking_old_setting_for_phone_takeover() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Repeat("track".into())).await.is_err());
        assert_eq!(host.engine.lock().repeat, "track");
        host.spotify.lock().player.as_mut().unwrap()["repeat_state"] = json!("track");
        core.reconcile(&host).await;
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Owned);
        assert!(!remote(&core, |remote| remote.repeat_dirty));
        assert!(core.snapshot().unwrap().error.is_empty());
    }

    #[tokio::test]
    async fn returning_local_never_overwrites_newer_canonical_rows() {
        let (core, host) = owned(2).await;
        // A canonical write landed outside the cached projection.
        host.engine.lock().rows.push(track("newer"));
        host.engine.lock().revision += 1;
        core.select(&host, None).await.unwrap();
        assert_eq!(host.engine.lock().rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["t0", "t1", "newer"]);
        assert_eq!(host.engine.lock().current, Some(0));
    }

    /// Whether anything has woken the watcher since the last look.
    async fn woken(core: &Core) -> bool {
        let notified = core.changed.notified();
        tokio::pin!(notified);
        std::future::poll_fn(|cx| std::task::Poll::Ready(
            notified.as_mut().poll(cx).is_ready()
        )).await
    }

    #[tokio::test]
    async fn devices_off_hands_playback_back_then_nothing_wakes_and_on_needs_no_new_grant() {
        let (core, host) = owned(3).await;
        woken(&core).await;
        core.set_enabled(&host, false).await;
        // The one hand-back path: the device is paused, and the engine takes
        // its row here, paused.
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        assert!(core.snapshot().is_none());
        assert!(!host.engine.lock().playing);
        assert_eq!(host.engine.lock().current, Some(0));
        woken(&core).await;
        host.spotify.lock().log.clear();

        // Off: a selection is refused before any request, the window's
        // visibility wakes nothing, local playback reaches no device, and the
        // watcher is never woken.
        assert_eq!(core.select(&host, Some("phone".into())).await.unwrap_err(), DEVICES_OFF,
            "the user is told devices are off, not that the device failed");
        core.set_visible(false, false);
        core.set_visible(true, true);
        core.run(&host, Action::Play).await.unwrap();
        assert!(host.spotify.lock().log.is_empty());
        assert!(!woken(&core).await);

        // On again is instant: the same grant serves the next selection.
        core.set_enabled(&host, true).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        assert!(core.snapshot().is_some());
        assert!(woken(&core).await);
    }

    #[tokio::test]
    async fn clear_pause_failure_retries_while_preserving_explicit_empty_queue() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Queue(Vec::new(), 0, String::new(), false, false)).await.is_err());
        assert!(core.snapshot().unwrap().queue.is_empty());
        assert!(remote(&core, |remote| remote.pause_dirty && remote.polling));
        core.reconcile(&host).await;
        assert!(!remote(&core, |remote| remote.pause_dirty || remote.polling));
        assert!(host.engine.lock().rows.is_empty());
        assert!(core.snapshot().unwrap().error.is_empty());
    }

    #[tokio::test]
    async fn unavailable_direct_play_does_not_replace_the_current_canonical_queue() {
        let (core, host) = owned(2).await;
        let mut unavailable = track("blocked");
        unavailable.unavailable = true;
        assert!(core.run(&host, Action::Queue(vec![unavailable], 0, String::new(), false, false)).await.is_err());
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t0");
        assert_eq!(host.engine.lock().rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["t0", "t1"]);
        assert!(host.spotify.lock().writes().is_empty());
    }

    /// A start paused before it landed reaches the device as a staged queue:
    /// the old window is stopped and nothing new sounds until Play.
    #[tokio::test]
    async fn a_paused_start_on_a_device_stages_the_queue_and_only_stops_the_old_one() {
        let (core, host) = owned(2).await;
        core.run(&host, Action::Queue(vec![track("a"), track("b")], 1, String::new(), false, true)).await.unwrap();
        let state = core.snapshot().unwrap();
        assert!(!state.playing);
        assert_eq!(state.current_uri, "spotify:track:b");
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Prepared);
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"], "nothing new sounds on the device");
        assert!(!host.engine.lock().playing);
        host.spotify.lock().log.clear();
        core.run(&host, Action::Play).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play)[0], "spotify:track:b", "Play starts the staged row");
    }

    #[tokio::test]
    async fn moved_or_restricted_devices_suspend_without_starting_local_audio() {
        for restricted in [false, true] {
            let (core, host) = owned(2).await;
            let mut player = reading("spotify:track:t0", true, 2000);
            if restricted { player["device"]["is_restricted"] = json!(true); }
            else { player["device"]["id"] = json!("elsewhere"); }
            host.spotify.lock().player = Some(player);
            core.reconcile(&host).await;
            assert!(!remote(&core, |remote| remote.polling));
            assert_eq!(remote(&core, |remote| remote.kind()), Kind::Owned);
            assert!(!host.engine.lock().playing);
            assert!(host.spotify.lock().writes().is_empty());
            // The user is told which of the two happened: one needs another
            // device, the other a reselection.
            let error = core.snapshot().unwrap().error;
            if restricted {
                assert_eq!(error, "Spotify does not allow controlling this device");
            } else {
                assert_eq!(error, MOVED_AWAY);
            }
        }
    }

    #[tokio::test]
    async fn playlist_row_restarts_the_remote_window_and_refuses_a_foreign_queue() {
        let (core, host) = owned(3).await;
        let rows = PlaylistRows::Rows(vec![track("dup"), track("other"), track("dup")]);
        let start = PlaylistRowStart::default;
        let first = core.play_playlist_row(&host, rows, 0, "playlist:p", start()).await.unwrap().unwrap();
        let reuse = PlaylistRows::Reuse(first.receipt.unwrap());
        let second = core.play_playlist_row(&host, reuse.clone(), 2, "playlist:p", start()).await.unwrap().unwrap();
        assert_eq!(first.queue_revision, second.queue_revision);
        assert_eq!(host.engine.lock().current, Some(2));
        assert!(!host.engine.lock().playing);
        assert_eq!(core.snapshot().unwrap().current_index, Some(2));
        remote(&core, |remote| remote.mode = Mode::Foreign);
        assert!(core.play_playlist_row(&host, reuse, 1, "playlist:p", start()).await.unwrap().is_none());
        assert_eq!(host.engine.lock().current, Some(2));
    }

    #[tokio::test]
    async fn local_queue_continuations_do_not_interrupt_a_spotify_device() {
        let (core, host) = owned(3).await;
        for action in [
            Action::ResumePlaylistQueue("p".into(), None),
            Action::PlayOnlyTrack(track("detour"), "playlist:p".into()),
        ] {
            assert!(core.run(&host, action).await.unwrap_err().contains("This computer"));
            assert_eq!(core.snapshot().unwrap().current_index, Some(0));
            assert!(host.spotify.lock().writes().is_empty());
        }
    }

    /// The router owns the phone, which plays `t0` of a queue of `rows`.
    async fn owned(rows: usize) -> (Core, TestHost) {
        let (core, host) = fixture(rows, true).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 1000));
        // Spotify confirms the start, settling the router's own expectation.
        core.sync(&host).await.unwrap();
        assert!(remote(&core, |remote| remote.pending.is_none()));
        host.spotify.lock().log.clear();
        (core, host)
    }

    fn remote<R>(core: &Core, read: impl FnOnce(&mut Remote) -> R) -> R { read(core.remote.lock().as_mut().unwrap()) }

    fn window_uris(remote: &Remote) -> Vec<String> {
        match &remote.mode { Mode::Owned(window) => window.uris.clone(), _ => panic!("the router does not own the device") }
    }

    fn uris(body: &Value) -> Vec<&str> { body["uris"].as_array().unwrap().iter().map(|uri| uri.as_str().unwrap()).collect() }

    #[tokio::test]
    async fn selecting_a_playing_queue_hands_spotify_a_window_of_the_engine_order() {
        let (core, host) = fixture(3, true).await;
        host.engine.lock().position_ms = 4321;
        core.select(&host, Some("phone".into())).await.unwrap();
        let spotify = host.spotify.lock();
        assert_eq!(spotify.writes(), [
            "PUT me/player", "PUT me/player/shuffle?device_id=phone&state=false",
            "PUT me/player/repeat?device_id=phone&state=off", "PUT me/player/play?device_id=phone",
        ]);
        let play = spotify.last_play().unwrap();
        assert_eq!(play, json!({"uris": ["spotify:track:t0", "spotify:track:t1", "spotify:track:t2"], "offset": {"position": 0}, "position_ms": 4321}));
        assert!(host.engine.lock().ops.is_empty(), "the engine queue is not touched by a handover");
        assert_eq!(remote(&core, |remote| remote.state.upcoming.to_vec()), [1, 2]);
    }

    #[tokio::test]
    async fn a_stale_reading_after_next_is_retried_and_never_takes_control_away() {
        let (core, host) = owned(3).await;
        core.sync(&host).await.unwrap();
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(host.spotify.lock().writes(), ["POST me/player/next?device_id=phone"]);
        assert_eq!(remote(&core, |remote| remote.state.current_index), Some(1));
        // Spotify still reports the item before the skip.
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert_eq!(remote.kind(), Kind::Owned);
            assert_eq!(remote.state.current_index, Some(1));
            assert_eq!(remote.pending.as_ref().unwrap().retries, 1);
        });
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 0, "a stale reading is not an outside change");
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 400));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert!(remote.pending.is_none());
            assert_eq!(remote.state.current_index, Some(1));
            assert!(matches!(&remote.mode, Mode::Owned(window) if window.at == 1));
        });
        assert_eq!(host.engine.lock().current, Some(1));
    }

    #[tokio::test]
    async fn adding_while_the_device_plays_reaches_spotify_without_restarting_the_song() {
        let (core, host) = owned(2).await;
        core.sync(&host).await.unwrap();
        remote(&core, |remote| remote.anchored -= Duration::from_secs(5));
        core.run(&host, Action::Add(track("added"), String::new())).await.unwrap();
        assert_eq!(host.engine.lock().ops, ["add added"]);
        let play = host.spotify.lock().last_play().expect("the priority addition updates the window immediately");
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:added", "spotify:track:t1"]);
        assert!(play["position_ms"].as_u64().unwrap() >= 6000, "resumes where the song was, not from 0");
        assert_eq!(remote(&core, |remote| remote.state.upcoming.to_vec()), [2, 1]);
        assert_eq!(remote(&core, |remote| remote.state.priority_count), 1);

        // A long window already holds enough: a background tail append waits for its turn.
        let (core, host) = owned(30).await;
        core.sync(&host).await.unwrap();
        core.run(&host, Action::AddBatch(vec![track("late")], String::new(), true)).await.unwrap();
        assert!(host.spotify.lock().last_play().is_none());
        assert_eq!(remote(&core, |remote| remote.state.upcoming.last().copied()), Some(30));
    }

    #[tokio::test]
    async fn adding_while_the_phone_plays_its_own_queue_uses_spotifys_queue() {
        let (core, host) = owned(2).await;
        host.spotify.lock().player = Some(reading("spotify:track:phone", true, 30_000));
        core.sync(&host).await.unwrap();
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Foreign);
        host.spotify.lock().queue = vec![json!({"id": "added", "uri": "spotify:track:added", "name": "added", "duration_ms": 1000})];
        core.run(&host, Action::Add(track("added"), String::new())).await.unwrap();
        assert!(host.spotify.lock().writes().contains(&"POST me/player/queue?device_id=phone&uri=spotify%3Atrack%3Aadded".to_owned()));
        assert!(host.engine.lock().ops.is_empty(), "the phone's queue is not the engine's");
        assert_eq!(remote(&core, |remote| remote.state.queue.iter().map(|track| track.id.clone()).collect::<Vec<_>>()), ["phone", "added"]);
    }

    #[tokio::test]
    async fn a_transient_failure_backs_off_and_keeps_control() {
        let (core, host) = owned(3).await;
        core.sync(&host).await.unwrap();
        host.spotify.lock().failures.extend([502, 502]);
        core.reconcile(&host).await;
        remote(&core, |remote| {
            assert!(remote.polling);
            assert_eq!(remote.kind(), Kind::Owned);
            assert_eq!(remote.failures, 1);
            assert!(remote.state.error.is_empty(), "one failure is not worth a message");
            assert_eq!(reconcile_delay(remote, true), Some(Duration::from_secs(2)));
        });
        core.reconcile(&host).await;
        assert_eq!(remote(&core, |remote| reconcile_delay(remote, false)), Some(Duration::from_secs(4)));
        core.reconcile(&host).await;
        remote(&core, |remote| {
            assert_eq!(remote.failures, 0);
            assert!(remote.polling);
        });
        // A permanent failure still stops reconciling with a visible error.
        host.spotify.lock().failures.push_back(401);
        core.reconcile(&host).await;
        remote(&core, |remote| {
            assert!(!remote.polling);
            assert_eq!(remote.state.error, personal_api::spotify_error(reqwest::StatusCode::UNAUTHORIZED),
                "a permanent authorization failure tells the user to reconnect");
            assert!(remote.state.error.contains("authorization expired"));
        });
    }

    #[tokio::test]
    async fn the_device_plays_through_the_window_and_the_end_of_the_queue_is_seen() {
        let (core, host) = owned(2).await;
        core.sync(&host).await.unwrap();
        // Spotify moved on by itself: nothing is sent, the view follows.
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 800));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert_eq!(remote.state.current_index, Some(1));
            assert!(remote.state.playing);
            assert!(remote.state.upcoming.is_empty());
        });
        assert!(host.spotify.lock().writes().is_empty());
        // With autoplay off a finished single item can read as paused at 0.
        remote(&core, |remote| remote.anchored -= Duration::from_secs(120));
        host.spotify.lock().player = Some(reading("spotify:track:t1", false, 0));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert!(!remote.state.playing);
            assert_eq!(remote.kind(), Kind::Owned);
        });

        // With autoplay on, a song after the last entry is stopped, not adopted.
        let (core, host) = owned(2).await;
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 800));
        core.sync(&host).await.unwrap();
        remote(&core, |remote| remote.anchored -= Duration::from_secs(120));
        host.spotify.lock().player = Some(reading("spotify:track:autoplay", true, 900));
        core.sync(&host).await.unwrap();
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        remote(&core, |remote| {
            assert_eq!(remote.kind(), Kind::Owned);
            assert!(!remote.state.playing);
            assert_eq!(remote.state.current_index, Some(1));
        });
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 0);
    }

    #[tokio::test]
    async fn a_track_change_near_the_end_of_the_window_extends_it() {
        let (core, host) = owned(150).await;
        core.sync(&host).await.unwrap();
        assert_eq!(remote(&core, |remote| window_uris(remote).len()), WINDOW);
        host.spotify.lock().player = Some(reading("spotify:track:t91", true, 1200));
        core.sync(&host).await.unwrap();
        let play = host.spotify.lock().last_play().expect("eight entries left is too few");
        let sent = uris(&play);
        assert_eq!(sent.len(), 59);
        assert_eq!((sent[0], sent[58]), ("spotify:track:t91", "spotify:track:t149"));
        assert!((1200..1300).contains(&play["position_ms"].as_u64().unwrap()));
        // The extension's own reading is pending until Spotify reports it.
        assert!(remote(&core, |remote| remote.pending.is_some()));
    }

    #[tokio::test]
    async fn the_phone_starting_something_else_is_shown_without_touching_the_engine() {
        let (core, host) = owned(3).await;
        core.sync(&host).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:podcast", true, 30_000));
        host.spotify.lock().queue = vec![json!({"id": "next", "uri": "spotify:track:next", "name": "next", "duration_ms": 1000})];
        core.sync(&host).await.unwrap();
        remote(&core, |remote| {
            assert_eq!(remote.kind(), Kind::Foreign);
            assert_eq!(remote.state.current_uri, "spotify:track:podcast");
            assert_eq!(remote.state.upcoming.as_ref(), [1]);
            assert!(remote.state.queue_revision <= MAX_REVISION);
        });
        assert!(host.engine.lock().ops.is_empty());
        // No more window: later readings are only shown.
        host.spotify.lock().player = Some(reading("spotify:track:podcast", false, 31_000));
        core.sync(&host).await.unwrap();
        assert!(host.spotify.lock().last_play().is_none());
        // This computer keeps the local queue the phone never played.
        core.select(&host, None).await.unwrap();
        assert!(core.remote.lock().is_none());
        assert!(host.engine.lock().ops.is_empty());
        assert_eq!(*host.local_shown.lock(), 1);
    }

    #[tokio::test]
    async fn this_computer_resumes_where_the_device_played_the_engine_order() {
        let (core, host) = owned(3).await;
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 42_000));
        core.sync(&host).await.unwrap();
        host.spotify.lock().log.clear();
        core.select(&host, None).await.unwrap();
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        let engine = host.engine.lock();
        assert_eq!(engine.current, Some(1));
        assert!((42_000..43_000).contains(&engine.position_ms));
        assert_eq!(engine.rows.iter().map(|track| track.id.as_str()).collect::<Vec<_>>(), ["t0", "t1", "t2"]);
    }

    #[tokio::test]
    async fn a_paused_selection_waits_for_play_and_edits_stay_in_the_engine() {
        let (core, host) = fixture(3, false).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Prepared);
        assert!(!remote(&core, |remote| remote.polling), "nothing to watch before Play");
        core.run(&host, Action::Move(2, 1)).await.unwrap();
        assert_eq!(host.engine.lock().ops, ["move 2 1"]);
        assert!(host.spotify.lock().last_play().is_none());
        core.run(&host, Action::Play).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t0", "spotify:track:t2", "spotify:track:t1"]);
    }

    #[tokio::test]
    async fn removing_the_playing_row_continues_with_the_next_one() {
        let (core, host) = owned(3).await;
        host.spotify.lock().player = Some(reading("spotify:track:t1", true, 5000));
        core.sync(&host).await.unwrap();
        core.run(&host, Action::Remove(1)).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        assert_eq!(uris(&play), ["spotify:track:t2"]);
        assert_eq!(play["position_ms"], 0);
        assert_eq!(remote(&core, |remote| remote.state.current_index), Some(1));
    }

    #[test]
    fn the_order_from_the_device_is_read_off_the_engine_order() {
        let none = HashSet::new();
        // Sequential: what follows the device's row.
        assert_eq!(order_from(Some(0), &[1, 2, 3], 0, false, "off", Some(2), 2, &none), Some(vec![3]));
        // A removed row resumes at its position, the engine's row included.
        assert_eq!(order_from(Some(2), &[3, 4], 0, false, "off", None, 2, &none), Some(vec![2, 3, 4]));
        // Behind the engine's own row nothing is known.
        assert_eq!(order_from(Some(2), &[3], 0, false, "off", Some(1), 1, &none), None);
        // Repeat walks one lap from after the device's row.
        assert_eq!(order_from(Some(0), &[1, 2, 3, 0], 0, false, "context", Some(2), 2, &none), Some(vec![3, 0, 1, 2]));
        // Shuffle: the remaining draws, without the ones the device spent.
        let spent = HashSet::from([0, 7]);
        assert_eq!(order_from(Some(0), &[7, 3, 5, 1], 0, true, "off", Some(3), 3, &spent), Some(vec![5, 1]));
        // Priority rows require re-anchoring whenever the device leaves the engine's anchor.
        assert_eq!(order_from(Some(0), &[4, 5, 1, 2], 2, false, "off", Some(0), 0, &none), Some(vec![4, 5, 1, 2]));
        assert_eq!(order_from(Some(0), &[4, 5, 1, 2], 2, false, "off", Some(4), 4, &none), None);
    }

    #[test]
    fn a_window_is_resent_only_when_spotify_holds_the_wrong_order_or_too_little() {
        let window = |rows: &[usize], at: usize| Window { rows: rows.iter().copied().map(Some).collect(), uris: Vec::new(), at, stale: false, expired: false };
        let long: Vec<usize> = (1..=20).collect();
        assert!(!window_differs(&window(&(0..=20).collect::<Vec<_>>(), 0), 0, &long));
        assert!(window_differs(&window(&(0..=20).collect::<Vec<_>>(), 0), 1, &long), "another row plays");
        let mut reordered: Vec<usize> = (0..=20).collect();
        reordered.swap(3, 4);
        assert!(window_differs(&window(&reordered, 0), 0, &long));
        assert!(window_differs(&window(&[0, 1, 2], 0), 0, &[1, 2, 3]), "low and the order goes on");
        assert!(!window_differs(&window(&[0, 1, 2], 0), 0, &[1, 2]), "low but nothing more to send");
    }

    #[test]
    fn edits_carry_rows_to_their_new_places() {
        assert_eq!((0..4).map(|row| Remap::Remove(1).apply(row)).collect::<Vec<_>>(), [Some(0), None, Some(1), Some(2)]);
        assert_eq!((0..4).map(|row| Remap::Move(3, 0).apply(row).unwrap()).collect::<Vec<_>>(), [1, 2, 3, 0]);
        assert_eq!((0..4).map(|row| Remap::Move(0, 2).apply(row).unwrap()).collect::<Vec<_>>(), [2, 0, 1, 3]);
    }

    #[test]
    fn positions_do_not_drift_while_paused_or_past_the_end() {
        let mut state = PlaybackState { playing: false, position_ms: 90000, duration_ms: 100000, ..PlaybackState::default() };
        assert_eq!(projected_position(&state, Duration::from_secs(60)), 90000);
        state.playing = true;
        assert_eq!(projected_position(&state, Duration::from_secs(60)), 100000);
        assert_eq!(projected_position(&state, Duration::from_secs(2)), 92000);
    }

    #[test]
    fn the_phones_own_items_are_shown_with_their_details_and_duplicates() {
        let player: PlayerState = serde_json::from_value(json!({
            "device": device(), "is_playing": true, "progress_ms": 4321, "shuffle_state": false, "repeat_state": "off",
            "item": {"id":"episode", "uri":"spotify:episode:episode", "name":"New episode", "type":"episode", "duration_ms":500000, "images":[{"url":"cover"}], "show":{"id":"show", "name":"Show", "publisher":"Publisher"}}
        })).unwrap();
        let queue = vec![json!({"id":"a", "uri":"spotify:track:a", "name":"a", "duration_ms":100000}),
            json!({"id":"a", "uri":"spotify:track:a", "name":"a", "duration_ms":100000})];
        let mut remote = Remote::new(PlaybackState { queue: vec![track("old")].into(), current_index: Some(0), queue_revision: 7, ..PlaybackState::default() }, true);
        remote.show_foreign(Some(&player), &queue);
        assert_eq!(remote.state.current_uri, "spotify:episode:episode");
        assert_eq!(remote.state.queue[0].artist_names, vec!["Publisher"]);
        assert_eq!(remote.state.queue[0].cover_url, "cover");
        assert_eq!(remote.state.duration_ms, 500000);
        assert_eq!(remote.state.upcoming.as_ref(), [1, 2]);
        assert_eq!(remote.state.queue_revision, 8);
        remote.show_foreign(None, &[]);
        assert_eq!(remote.state.current_index, None);
        assert_eq!(remote.state.current_uri, "");
    }

    /// When the watcher would next read the device, as `watch` decides it.
    fn next_read(core: &Core) -> Option<Duration> {
        let visible = core.visible.load(Ordering::Relaxed);
        core.remote.lock().as_ref().filter(|remote| remote.polling).and_then(|remote| reconcile_delay(remote, visible))
    }

    #[tokio::test]
    async fn native_toggle_reads_a_hidden_device_that_resumed_in_spotify() {
        let (core, host) = owned(3).await;
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", false, 1000));
        core.sync(&host).await.unwrap();
        core.set_visible(false, false);
        assert_eq!(next_read(&core), None);
        {
            let mut spotify = host.spotify.lock();
            spotify.log.clear();
            spotify.player = Some(reading("spotify:track:t0", true, 2000));
        }
        core.run(&host, Action::Toggle).await.unwrap();
        assert_eq!(host.spotify.lock().reads_of("me/player"), 1);
        assert_eq!(host.spotify.lock().writes(), ["PUT me/player/pause?device_id=phone"]);
        assert!(!remote(&core, |remote| remote.state.playing));
    }

    #[tokio::test]
    async fn hiding_a_paused_window_stops_reading_and_showing_it_again_reads_at_once() {
        let (core, host) = owned(3).await;
        core.run(&host, Action::Pause).await.unwrap();
        host.spotify.lock().player = Some(reading("spotify:track:t0", false, 1000));
        core.sync(&host).await.unwrap();
        assert_eq!(next_read(&core), Some(VISIBLE_POLL));
        core.set_visible(false, false);
        assert_eq!(next_read(&core), None, "hidden and paused does no work");
        core.set_visible(true, false);
        assert_eq!(next_read(&core), Some(Duration::ZERO), "coming back into view reads at once");
        core.sync(&host).await.unwrap();
        assert_eq!(next_read(&core), Some(VISIBLE_POLL));
        core.set_visible(true, true);
        assert_eq!(next_read(&core), Some(Duration::ZERO), "focus reads at once");
        core.sync(&host).await.unwrap();

        // Hidden and playing, only the track end is read.
        core.set_visible(false, false);
        core.run(&host, Action::Play).await.unwrap();
        assert_eq!(next_read(&core), Some(Duration::from_millis(750)), "the command is confirmed");
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 40_000));
        core.sync(&host).await.unwrap();
        let end = next_read(&core).unwrap();
        assert!((Duration::from_millis(60_000)..=Duration::from_millis(60_750)).contains(&end), "{end:?}");
    }

    #[tokio::test]
    async fn the_phones_queue_is_read_only_for_a_new_item_or_a_fresh_look() {
        let (core, host) = owned(2).await;
        host.spotify.lock().player = Some(reading("spotify:track:phone", true, 30_000));
        core.sync(&host).await.unwrap();
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Foreign);
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 1);
        for _ in 0..3 { core.sync(&host).await.unwrap(); }
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 1, "the same item keeps its rows");
        core.set_visible(true, true);
        core.sync(&host).await.unwrap();
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 2, "a fresh look reads it");
        host.spotify.lock().player = Some(reading("spotify:track:other", true, 100));
        core.sync(&host).await.unwrap();
        assert_eq!(host.spotify.lock().reads_of("me/player/queue"), 3, "a new item reads it");
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:other");
    }

    #[tokio::test]
    async fn a_reading_that_confirms_what_is_shown_publishes_nothing() {
        let (core, host) = owned(3).await;
        host.events.lock().clear();
        for _ in 0..3 { core.sync(&host).await.unwrap(); }
        assert!(host.events.lock().is_empty(), "the playhead moved as projected");
        host.spotify.lock().player.as_mut().unwrap()["device"]["volume_percent"] = json!(60);
        core.sync(&host).await.unwrap();
        assert_eq!(host.events.lock().len(), 1);
        // A seek on the phone moves the playhead away from its projection.
        host.spotify.lock().player.as_mut().unwrap()["progress_ms"] = json!(50_000);
        core.sync(&host).await.unwrap();
        let events = host.events.lock();
        assert_eq!(events.len(), 2);
        assert!(events[1]["position_ms"].as_u64().unwrap() >= 50_000);
    }

    #[tokio::test]
    async fn an_expired_start_waits_for_play_instead_of_starting_late() {
        let (core, host) = owned(2).await;
        host.spotify.lock().write_failures.push_back(502);
        assert!(core.run(&host, Action::Queue(vec![track("new0"), track("new1")], 0, String::new(), false, false)).await.is_err());
        remote(&core, |remote| remote.start_intent.as_mut().unwrap().since -= START_DEADLINE);
        // Spotify answers again, and the speaker still plays the old window.
        host.spotify.lock().log.clear();
        for _ in 0..3 { core.reconcile(&host).await; }
        assert!(host.spotify.lock().writes().is_empty(), "nothing starts long after it was chosen");
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:new0");
        assert!(!state.playing);
        remote(&core, |remote| {
            assert!(remote.start_intent.is_none());
            assert!(matches!(&remote.mode, Mode::Owned(window) if window.stale && window.expired));
        });
        core.run(&host, Action::Play).await.unwrap();
        assert_eq!(uris(&host.spotify.lock().last_play().unwrap()), ["spotify:track:new0", "spotify:track:new1"]);
    }

    #[tokio::test]
    async fn under_repeat_a_short_queue_fills_the_window_with_laps() {
        let (core, host) = fixture(3, true).await;
        host.engine.lock().repeat = "context".into();
        core.select(&host, Some("phone".into())).await.unwrap();
        let play = host.spotify.lock().last_play().unwrap();
        let sent = uris(&play);
        assert_eq!(sent.len(), WINDOW);
        assert_eq!(sent[..5], ["spotify:track:t0", "spotify:track:t1", "spotify:track:t2", "spotify:track:t0", "spotify:track:t1"]);
        host.spotify.lock().player = Some(reading("spotify:track:t0", true, 1000));
        core.sync(&host).await.unwrap();
        for (row, uri) in [(1, "spotify:track:t1"), (2, "spotify:track:t2"), (0, "spotify:track:t0")] {
            host.spotify.lock().player = Some(reading(uri, true, 500));
            core.sync(&host).await.unwrap();
            assert_eq!(core.snapshot().unwrap().current_index, Some(row));
        }
        let plays = host.spotify.lock().log.iter().filter(|(method, path, _)| method == "PUT" && path.starts_with("me/player/play?")).count();
        assert_eq!(plays, 1, "the device plays its laps without a new window");
    }

    #[tokio::test]
    async fn a_remote_start_publishes_once_with_what_spotify_answered() {
        let (core, host) = owned(3).await;
        host.events.lock().clear();
        core.run(&host, Action::Index(2)).await.unwrap();
        core.run(&host, Action::Queue(vec![track("a"), track("b")], 1, String::new(), false, false)).await.unwrap();
        let events = host.events.lock();
        assert_eq!(events.len(), 2, "one publish per start");
        assert!(events.iter().all(|event| event["playing"] == json!(true)), "the play button never flickers to paused");
        assert_eq!(events[1]["current_uri"], "spotify:track:b");
    }

    #[tokio::test]
    async fn pausing_a_failed_staged_start_settles_to_no_work() {
        let (core, host) = fixture(3, false).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        host.spotify.lock().write_failures.extend([502, 502]);
        assert!(core.run(&host, Action::Play).await.is_err());
        core.reconcile(&host).await;
        assert!(remote(&core, |remote| remote.failures) > 0);
        core.run(&host, Action::Pause).await.unwrap();
        assert_eq!(remote(&core, |remote| remote.kind()), Kind::Prepared);
        assert_eq!(next_read(&core), None, "nothing is left to watch");
    }

    #[tokio::test]
    async fn a_failed_window_write_after_an_exclusion_is_reported_and_retried() {
        let (core, host) = owned(3).await;
        host.spotify.lock().write_failures.push_back(502);
        host.engine.lock().excluded.insert("t1".into());
        core.eligibility_changed(&host).await;
        assert!(!core.snapshot().unwrap().error.is_empty());
        assert!(remote(&core, |remote| matches!(&remote.mode, Mode::Owned(window) if window.stale)));
        core.reconcile(&host).await;
        assert_eq!(uris(&host.spotify.lock().last_play().unwrap()), ["spotify:track:t0", "spotify:track:t2"]);
        assert!(core.snapshot().unwrap().error.is_empty());
    }

    #[tokio::test]
    async fn soloist_backend_routes_transport_queue_and_gapless_advance() {
        let (core, host) = fixture(3, true).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        assert!(!host.engine.lock().playing, "switching to Soloist pauses the built-in engine");
        assert!(core.owns_playback());
        assert!(!core.snapshot().unwrap().playing);

        // Start playback: syncs shuffle=false, volume, repeat=off, play(uri).
        core.run(&host, Action::Play).await.unwrap();
        assert_eq!(
            *host.soloist_commands.lock(),
            vec![
                SoloistCommand::SetShuffle(false),
                SoloistCommand::SetVolume(50),
                SoloistCommand::SetRepeat("off".into()),
                SoloistCommand::PlayUri("spotify:track:t0".into()),
            ]
        );
        assert!(core.snapshot().unwrap().playing);
        assert!(core.snapshot().unwrap().buffering);

        // Soloist confirms playing + nears end of track (85s / 100s) -> prequeues t1.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        assert!(!core.snapshot().unwrap().buffering);
        core.handle_soloist_event(
            &host,
            SoloistEvent::PositionSync {
                position: crate::soloist::SoloistPosition { position_ms: 85_000, timestamp_ms: 0, speed: 1.0 },
            },
        ).await;
        core.soloist_tick(&host).await;
        assert_eq!(
            host.soloist_commands.lock().last(),
            Some(&SoloistCommand::AddToQueue("spotify:track:t1".into()))
        );

        // Soloist emits track_changed for prequeued t1 -> gapless cursor advance!
        core.handle_soloist_event(
            &host,
            SoloistEvent::TrackChanged {
                item: crate::soloist::SoloistEntity {
                    uri: "spotify:track:t1".into(),
                    duration_ms: 100_000,
                    ..Default::default()
                },
            },
        ).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t1");
        assert!(host.engine.lock().ops.contains(&"cursor 1 0".to_owned()));

        // Speed is rejected cleanly; PlayOnlyTrack and ResumePlaylistQueue work!
        assert!(core.run(&host, Action::Speed(1.5)).await.is_err());
        core.run(&host, Action::ResumePlaylistQueue("mix".into(), None)).await.unwrap();
        assert_eq!(core.snapshot().unwrap().position_ms, 12_000);
        // Deferred mid-track seek fires once Soloist confirms playing.
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Seek(12_000)));

        core.run(&host, Action::PlayOnlyTrack(track("solo"), "search:x".into())).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:solo");

        // Switching back to Built-in pauses Soloist and restores engine view.
        core.set_soloist_backend(&host, false, async { Ok(()) }).await.unwrap();
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Pause));
        assert!(!core.owns_playback());
        assert_eq!(*host.local_shown.lock(), 1);
    }

    #[tokio::test]
    async fn soloist_rejects_play_when_unpaired_without_leaving_buffering_stuck() {
        let (core, host) = fixture(2, false).await;
        *host.soloist_logged_in.lock() = Err("Pair once in Spotify".into());
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        let err = core.run(&host, Action::Play).await.unwrap_err();
        assert!(err.contains("Pair once"));
        let snap = core.snapshot().unwrap();
        assert!(!snap.playing);
        assert!(!snap.buffering);
        assert!(snap.error.contains("Pair once"));
    }

    #[tokio::test]
    async fn commands_given_before_the_startup_restore_wait_for_it_in_order() {
        for soloist in [true, false] {
            let (core, host) = fixture(2, false).await;
            if soloist {
                core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            }
            host.soloist_commands.lock().clear();
            host.engine.lock().ops.clear();
            host.startup_restored.send_replace(None);
            {
                let mut early = std::pin::pin!(async {
                    tokio::join!(biased; core.run(&host, Action::Play), core.run(&host, Action::Pause))
                });
                assert!(tokio::time::timeout(Duration::from_millis(20), &mut early).await.is_err());
                assert!(host.engine.lock().ops.is_empty() && !host.engine.lock().playing);
                assert!(host.soloist_commands.lock().is_empty());
                host.startup_restored.send_replace(Some(Ok(())));
                let (play, pause) = early.await;
                play.unwrap();
                pause.unwrap();
            }
            if soloist {
                let commands = host.soloist_commands.lock();
                assert!(commands.contains(&SoloistCommand::PlayUri("spotify:track:t0".into())));
                assert_eq!(commands.last(), Some(&SoloistCommand::Pause), "the later press wins");
            }

            // A sign-in that never finishes reports itself instead of a queue error.
            host.startup_restored.send_replace(Some(Err(SIGNING_IN.into())));
            assert_eq!(core.run(&host, Action::Play).await.unwrap_err(), SIGNING_IN);
        }
    }

    #[tokio::test]
    async fn soloist_backend_can_be_selected_before_any_track_is_queued() {
        let (core, host) = fixture(0, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        let state = core.snapshot().unwrap();
        assert!(state.queue.is_empty() && state.current_index.is_none() && !state.playing);
    }

    #[tokio::test]
    async fn soloist_backend_switch_failure_keeps_the_current_output_and_audio() {
        let (core, host) = fixture(2, true).await;
        *host.snapshot_error.lock() = Some("queue metadata is unavailable".into());
        let result = core.set_soloist_backend(&host, true, async { Err::<(), _>("settings were written too early".into()) }).await;
        assert_eq!(result.unwrap_err(), "queue metadata is unavailable");
        assert!(!core.owns_playback() && host.engine.lock().playing);

        let result = core.set_soloist_backend(&host, true, async { Err::<(), _>("settings are read-only".into()) }).await;
        assert_eq!(result.unwrap_err(), "settings are read-only");
        assert!(!core.owns_playback() && host.engine.lock().playing);

        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        host.soloist_commands.lock().clear();
        let result = core.set_soloist_backend(&host, false, async { Err::<(), _>("settings are read-only".into()) }).await;
        assert_eq!(result.unwrap_err(), "settings are read-only");
        assert!(core.snapshot().unwrap().playing);
        assert!(host.soloist_commands.lock().is_empty(), "a failed switch does not pause Soloist");
    }

    #[tokio::test]
    async fn soloist_restart_requires_reloading_the_same_row_before_a_delayed_disconnect() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        host.soloist_commands.lock().clear();

        // The replacement can accept commands before the watcher handles the
        // previous connection's disconnect.
        host.soloist_session.store(1, Ordering::Relaxed);
        core.run(&host, Action::Play).await.unwrap();
        assert_eq!(*host.soloist_commands.lock(), [
            SoloistCommand::SetShuffle(false),
            SoloistCommand::SetVolume(50),
            SoloistCommand::SetRepeat("off".into()),
            SoloistCommand::PlayUri("spotify:track:t0".into()),
        ]);
        core.handle_session_event(&host, Some(SessionEvent { session_id: 1, event: SoloistEvent::Disconnected })).await;
        assert!(core.snapshot().unwrap().playing, "the delayed disconnect cannot stop the replacement session");
        assert_eq!(core.snapshot().unwrap().queue.len(), 2);
    }

    fn soloist_item(id: &str) -> crate::soloist::SoloistEntity {
        crate::soloist::SoloistEntity { uri: format!("spotify:track:{id}"), duration_ms: 100_000, ..Default::default() }
    }

    fn soloist_snapshot(id: &str, position_ms: u32) -> SoloistEvent {
        SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot {
            item: soloist_item(id),
            status: "playing".into(),
            position: crate::soloist::SoloistPosition { position_ms, timestamp_ms: 0, speed: 1.0 },
            volume: 50,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn soloist_duplicate_rows_advance_only_when_the_next_occurrence_starts() {
        let (core, host) = fixture(2, false).await;
        host.engine.lock().rows[1] = track("t0");
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 96_000)).await;
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t0".into())));

        host.events.lock().clear();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 97_000)).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
        assert_eq!(host.events.lock().len(), 1, "one complete state per matching snapshot");
        core.handle_soloist_event(&host, soloist_snapshot("t0", 200)).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert!((200..5_000).contains(&core.snapshot().unwrap().position_ms));
    }

    fn expire_soloist_boundary(core: &Core) {
        let mut guard = core.soloist.lock();
        *guard.as_mut().unwrap().boundary_at.as_mut().expect("handoff is pending") -= SOLOIST_HANDOFF_GRACE;
    }

    fn soloist_position(position_ms: u32) -> SoloistEvent {
        SoloistEvent::PositionSync {
            position: crate::soloist::SoloistPosition { position_ms, timestamp_ms: 0, speed: 1.0 },
        }
    }

    #[tokio::test]
    async fn soloist_idle_and_position_reset_wait_for_the_pending_gapless_handoff() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 99_000)).await;
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t1".into())));
        host.soloist_commands.lock().clear();

        core.handle_soloist_event(&host, soloist_position(0)).await;
        core.handle_soloist_event(&host, SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot {
            status: "idle".into(), ..Default::default()
        })).await;
        core.soloist_tick(&host).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));

        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(host.engine.lock().current, Some(1));
        assert!(host.soloist_commands.lock().is_empty(), "the daemon already started t1");
    }

    #[tokio::test]
    async fn soloist_unexpected_same_song_restart_advances_after_handoff_grace() {
        for reset in [soloist_position(0), soloist_snapshot("t0", 0)] {
            let (core, host) = fixture(3, false).await;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_snapshot("t0", 100_000)).await;
            core.soloist_tick(&host).await;
            host.soloist_commands.lock().clear();

            core.handle_soloist_event(&host, reset).await;
            expire_soloist_boundary(&core);
            core.soloist_tick(&host).await;
            // A delayed idle for t0 must not consume t1 too.
            core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "idle".into() }).await;
            assert_eq!(core.snapshot().unwrap().current_index, Some(1));
            // t0 restarted instead of handing off, so t1 is still waiting.
            assert_eq!(host.soloist_commands.lock().as_slice(), [
                SoloistCommand::SkipNext, SoloistCommand::PlayUri("spotify:track:t1".into()),
            ]);
            assert!(core.snapshot().unwrap().playing);
        }
    }

    fn soloist_queue(ids: &[&str]) -> SoloistEvent {
        SoloistEvent::QueueChanged { queued: ids.iter().map(|id| format!("spotify:track:{id}")).collect() }
    }

    #[tokio::test]
    async fn soloist_skip_after_prequeueing_leaves_nothing_to_play_at_the_next_track_end() {
        let (core, host) = fixture(4, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 85_000)).await;
        core.soloist_tick(&host).await;
        host.soloist_commands.lock().clear();

        // t1 is waiting in Soloist when the user skips to it, before the daemon
        // has even confirmed the entry.
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(host.soloist_commands.lock().as_slice(), [
            SoloistCommand::SkipNext, SoloistCommand::PlayUri("spotify:track:t1".into()),
        ]);
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        core.handle_soloist_event(&host, soloist_queue(&[])).await;
        core.handle_soloist_event(&host, soloist_snapshot("t1", 85_000)).await;
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t2".into())));
        host.soloist_commands.lock().clear();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t2") }).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(2));
        assert!(host.soloist_commands.lock().is_empty(), "the handoff stays gapless");
    }

    #[tokio::test]
    async fn soloist_leftovers_from_an_earlier_session_are_skipped_before_a_start() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.handle_soloist_event(&host, soloist_queue(&["old1", "old2"])).await;
        core.run(&host, Action::Play).await.unwrap();
        let sent = std::mem::take(&mut *host.soloist_commands.lock());
        assert!(sent.ends_with(&[
            SoloistCommand::SkipNext, SoloistCommand::SkipNext, SoloistCommand::PlayUri("spotify:track:t0".into()),
        ]));
        // The skipped entries pass by without disturbing the pending start.
        for id in ["old1", "old2"] {
            core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item(id) }).await;
        }
        core.handle_soloist_event(&host, soloist_queue(&[])).await;
        assert!(core.snapshot().unwrap().buffering);
        core.handle_soloist_event(&host, soloist_snapshot("t0", 0)).await;
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t0");
        assert!(core.snapshot().unwrap().playing && !core.snapshot().unwrap().buffering);
        assert!(host.soloist_commands.lock().is_empty());
    }

    #[tokio::test]
    async fn soloist_never_queues_behind_an_entry_it_did_not_add() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 85_000)).await;
        core.handle_soloist_event(&host, soloist_queue(&["phone"])).await;
        host.soloist_commands.lock().clear();
        core.soloist_tick(&host).await;
        assert!(host.soloist_commands.lock().is_empty());

        // Whether the track ends or a phone skips it, our next track follows.
        core.handle_soloist_event(&host, soloist_position(40_000)).await;
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("phone") }).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(1));
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::PlayUri("spotify:track:t1".into())));
    }

    #[tokio::test]
    async fn soloist_skip_from_another_controller_moves_our_queue_but_a_transfer_away_does_not() {
        for active in [true, false] {
            let (core, host) = fixture(3, false).await;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_snapshot("t0", 40_000)).await;
            host.soloist_commands.lock().clear();

            let state = |status: &str| SoloistEvent::PlaybackState(crate::soloist::SoloistSnapshot {
                status: status.into(), item: soloist_item("t0"), volume: 50, is_active: active, ..Default::default()
            });
            core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "idle".into() }).await;
            core.handle_soloist_event(&host, state("idle")).await;
            core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
            core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "paused".into() }).await;
            core.handle_soloist_event(&host, state("paused")).await;
            let snapshot = core.snapshot().unwrap();
            assert_eq!((snapshot.current_index, snapshot.playing), if active { (Some(1), true) } else { (Some(0), false) });
            assert_eq!(host.soloist_commands.lock().len(), usize::from(active));
        }
    }

    #[tokio::test]
    async fn soloist_removed_prequeue_yields_to_the_current_engine_order() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 85_000)).await;
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t1".into())));
        host.soloist_commands.lock().clear();

        core.run(&host, Action::Remove(1)).await.unwrap();
        core.soloist_tick(&host).await;
        assert!(host.soloist_commands.lock().is_empty(), "do not append behind a stale daemon entry");
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;

        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:t2");
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::PlayUri("spotify:track:t2".into())]);
    }

    #[tokio::test]
    async fn soloist_seeking_back_near_the_end_is_not_an_eof() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 99_000)).await;
        core.run(&host, Action::Seek(0)).await.unwrap();
        core.handle_soloist_event(&host, soloist_position(0)).await;
        core.soloist_tick(&host).await;
        assert_eq!(core.snapshot().unwrap().current_index, Some(0));
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Seek(0)));
        assert_eq!(host.engine.lock().position_ms, 0);
    }

    #[tokio::test]
    async fn soloist_start_timeout_keeps_the_selected_row_and_playhead_retryable() {
        let (core, host) = fixture(2, false).await;
        host.engine.lock().position_ms = 24_000;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        host.soloist_commands.lock().clear();

        // A URI-less event and the previous track's position cannot confirm this start.
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        core.handle_soloist_event(&host, soloist_position(0)).await;
        core.handle_soloist_event(&host, soloist_snapshot("elsewhere", 80_000)).await;
        let pending = core.snapshot().unwrap();
        assert!(pending.playing && pending.buffering);
        assert_eq!(pending.position_ms, 24_000);
        assert!(host.soloist_commands.lock().is_empty());

        {
            let mut guard = core.soloist.lock();
            let soloist = guard.as_mut().unwrap();
            let start = soloist.start.as_mut().unwrap();
            assert!(start.deadline > Instant::now());
            start.deadline -= SOLOIST_START_TIMEOUT;
        }
        core.soloist_tick(&host).await;
        let stopped = core.snapshot().unwrap();
        assert!(!stopped.playing && !stopped.buffering);
        assert_eq!((stopped.current_index, stopped.position_ms), (Some(0), 24_000));
        assert!(stopped.error.contains("Press Play to retry"));
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::Pause]);

        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 0)).await;
        let playing = core.snapshot().unwrap();
        assert!(playing.playing && !playing.buffering && playing.error.is_empty());
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Seek(24_000)));
    }

    #[tokio::test]
    async fn soloist_pause_cancels_the_unconfirmed_start_and_preserves_a_deferred_seek() {
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.run(&host, Action::Seek(24_000)).await.unwrap();
        core.run(&host, Action::Pause).await.unwrap();
        host.soloist_commands.lock().clear();

        core.handle_soloist_event(&host, soloist_snapshot("t0", 0)).await;
        assert!(!core.snapshot().unwrap().playing);
        assert_eq!(core.snapshot().unwrap().position_ms, 24_000);
        assert!(host.soloist_commands.lock().is_empty());

        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        assert!(core.snapshot().unwrap().buffering);
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        assert!(!core.snapshot().unwrap().buffering);
        assert_eq!(host.soloist_commands.lock().as_slice(), [
            SoloistCommand::PlayUri("spotify:track:t0".into()), SoloistCommand::Seek(24_000)
        ]);
    }

    #[tokio::test]
    async fn soloist_foreign_snapshot_does_not_consume_a_seek_for_the_selected_track() {
        let (core, host) = fixture(1, false).await;
        host.engine.lock().position_ms = 16_000;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t0") }).await;
        host.soloist_commands.lock().clear();

        core.handle_soloist_event(&host, soloist_snapshot("elsewhere", 80_000)).await;
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:t0");
        assert_eq!(state.position_ms, 16_000);
        assert!(state.buffering);
        assert!(host.soloist_commands.lock().is_empty(), "never seek the unrelated item");

        core.handle_soloist_event(&host, soloist_snapshot("t0", 0)).await;
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::Seek(16_000)]);
        core.handle_soloist_event(&host, soloist_snapshot("elsewhere", 80_000)).await;
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:t0");
        assert!(!state.playing && !state.buffering, "yield to a foreign item after startup");
    }

    #[tokio::test]
    async fn soloist_singleton_repeat_uses_engine_eof_policy_not_manual_skip() {
        for repeat in [false, true] {
            let (core, host) = fixture(1, false).await;
            host.engine.lock().repeat_current_on_eof = repeat;
            core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
            core.run(&host, Action::Play).await.unwrap();
            core.handle_soloist_event(&host, soloist_snapshot("t0", 100_000)).await;
            host.soloist_commands.lock().clear();
            core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "idle".into() }).await;
            expire_soloist_boundary(&core);
            core.soloist_tick(&host).await;
            let expected = if repeat { SoloistCommand::PlayUri("spotify:track:t0".into()) } else { SoloistCommand::Pause };
            assert_eq!(host.soloist_commands.lock().as_slice(), [expected]);
            assert_eq!(core.snapshot().unwrap().playing, repeat);
            if repeat {
                core.run(&host, Action::Next).await.unwrap();
                assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Pause));
                assert!(!core.snapshot().unwrap().playing);
            }
        }
    }

    #[tokio::test]
    async fn soloist_playlist_resumes_from_live_playhead_after_an_only_track_detour() {
        let (core, host) = fixture(1, false).await;
        host.engine.lock().rows[0].context = "playlist:mix".into();
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 42_000)).await;
        core.run(&host, Action::PlayOnlyTrack(track("detour"), "search".into())).await.unwrap();
        core.run(&host, Action::ResumePlaylistQueue("mix".into(), None)).await.unwrap();
        let state = core.snapshot().unwrap();
        assert_eq!(state.current_uri, "spotify:track:t0");
        assert!((42_000..43_000).contains(&state.position_ms));
    }

    #[tokio::test]
    async fn soloist_last_row_removal_pauses_even_when_engine_publishes_first() {
        let (core, host) = fixture(1, false).await;
        let core = Arc::new(core);
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        *host.engine_observer.lock() = Some(core.clone());
        core.run(&host, Action::Remove(0)).await.unwrap();
        let state = core.snapshot().unwrap();
        assert!(state.queue.is_empty() && !state.playing);
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::Pause));
    }

    #[tokio::test]
    async fn soloist_records_start_pause_resume_gapless_advance_and_transitions() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();

        // Play sends PlayUri (buffering) — must not record before daemon confirms playback.
        core.run(&host, Action::Play).await.unwrap();
        assert!(host.soloist_history.lock().is_empty(), "unconfirmed start must not record");

        // Confirm start via PlaybackState(playing) -> StartOrResume(t0).
        core.handle_soloist_event(&host, soloist_snapshot("t0", 1_000)).await;
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [ExternalHistoryEvent::StartOrResume(track("t0"))]
        );

        // Seeking while playing must NOT finalize or duplicate the active play.
        core.run(&host, Action::Seek(30_000)).await.unwrap();
        assert_eq!(host.soloist_history.lock().len(), 1);

        // Pause -> Pause, Resume -> StartOrResume(t0), echoed playing -> no duplicate.
        core.run(&host, Action::Pause).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, SoloistEvent::PlaybackChanged { status: "playing".into() }).await;
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [
                ExternalHistoryEvent::StartOrResume(track("t0")),
                ExternalHistoryEvent::Pause,
                ExternalHistoryEvent::StartOrResume(track("t0")),
            ]
        );

        // Prequeue t1 and gapless advance -> Finalize(completed: true) + StartOrResume(t1).
        host.soloist_history.lock().clear();
        core.handle_soloist_event(&host, soloist_position(85_000)).await;
        core.soloist_tick(&host).await;
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [
                ExternalHistoryEvent::Finalize { completed: true },
                ExternalHistoryEvent::StartOrResume(track("t1")),
            ]
        );

        // Manual Next -> Finalize(completed: false), then confirm t2 -> StartOrResume(t2).
        host.soloist_history.lock().clear();
        core.run(&host, Action::Next).await.unwrap();
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [ExternalHistoryEvent::Finalize { completed: false }]
        );
        core.handle_soloist_event(&host, soloist_snapshot("t2", 0)).await;
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [
                ExternalHistoryEvent::Finalize { completed: false },
                ExternalHistoryEvent::StartOrResume(track("t2")),
            ]
        );

        // Exit checkpoint finalizes active play once (second call is a no-op).
        host.soloist_history.lock().clear();
        core.checkpoint_soloist_for_exit(&host).await.unwrap();
        core.checkpoint_soloist_for_exit(&host).await.unwrap();
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [ExternalHistoryEvent::Finalize { completed: false }]
        );
    }

    #[tokio::test]
    async fn soloist_finalizes_history_on_backend_switch_disconnect_and_repeat_one_wrap() {
        // Switching Soloist -> Built-in finalizes active play once.
        let (core, host) = fixture(2, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 10_000)).await;
        host.soloist_history.lock().clear();
        core.set_soloist_backend(&host, false, async { Ok(()) }).await.unwrap();
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [ExternalHistoryEvent::Finalize { completed: false }]
        );

        // Disconnect (logout) finalizes active play.
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 10_000)).await;
        host.soloist_history.lock().clear();
        core.disconnect(&host).await;
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [ExternalHistoryEvent::Finalize { completed: false }]
        );

        // Repeat-one natural wrap emits Finalize(completed: true) + StartOrResume(t0).
        core.run(&host, Action::Repeat("track".into())).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 10_000)).await;
        core.handle_soloist_event(&host, soloist_position(98_000)).await;
        host.soloist_history.lock().clear();
        core.handle_soloist_event(&host, soloist_position(500)).await;
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [
                ExternalHistoryEvent::Finalize { completed: true },
                ExternalHistoryEvent::StartOrResume(track("t0")),
            ]
        );

        // Switching from Soloist to a remote Connect device pauses then finalizes the active Soloist play.
        host.soloist_history.lock().clear();
        core.select(&host, Some("phone".into())).await.unwrap();
        assert_eq!(
            host.soloist_history.lock().as_slice(),
            [
                ExternalHistoryEvent::Pause,
                ExternalHistoryEvent::Finalize { completed: false },
            ]
        );
    }

    #[tokio::test]
    async fn remote_owned_queue_syncs_window_for_play_next_move_upcoming_remove_batch_and_clear() {
        let (core, host) = fixture(4, false).await;
        core.select(&host, Some("phone".into())).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        host.spotify.lock().log.clear();

        // PlayNext pushes p0 to the front of priority tier and immediately updates the Connect window.
        core.run(&host, Action::PlayNext(track("p0"), "search".into())).await.unwrap();
        let play_uris = |host: &TestHost| -> Vec<String> {
            let spotify = host.spotify.lock();
            let (_, _, body) = spotify.log.iter().rev()
                .find(|(m, p, _)| m == "PUT" && p.starts_with("me/player/play"))
                .expect("expected PUT me/player/play");
            body.as_ref().unwrap()["uris"].as_array().unwrap()
                .iter().map(|v| v.as_str().unwrap().to_owned()).collect()
        };
        assert_eq!(
            play_uris(&host),
            vec!["spotify:track:t0", "spotify:track:p0", "spotify:track:t1", "spotify:track:t2", "spotify:track:t3"]
        );
        assert_eq!(core.snapshot().unwrap().priority_count, 1);

        // PlayNextBatch prepends [p1, p2] ahead of p0.
        host.spotify.lock().log.clear();
        core.run(&host, Action::PlayNextBatch(vec![track("p1"), track("p2")], "search".into())).await.unwrap();
        assert_eq!(
            play_uris(&host),
            vec![
                "spotify:track:t0",
                "spotify:track:p1",
                "spotify:track:p2",
                "spotify:track:p0",
                "spotify:track:t1",
                "spotify:track:t2",
                "spotify:track:t3",
            ]
        );
        assert_eq!(core.snapshot().unwrap().priority_count, 3);

        // MoveUpcoming reorders p0 (upcoming pos 2) to pos 0 in priority and resends Connect window.
        host.spotify.lock().log.clear();
        core.run(&host, Action::MoveUpcoming(2, 0, Some(true))).await.unwrap();
        assert_eq!(
            play_uris(&host),
            vec![
                "spotify:track:t0",
                "spotify:track:p0",
                "spotify:track:p1",
                "spotify:track:p2",
                "spotify:track:t1",
                "spotify:track:t2",
                "spotify:track:t3",
            ]
        );

        // RemoveBatch removes p1 (row 5) and t2 (row 2) atomically.
        host.spotify.lock().log.clear();
        core.run(&host, Action::RemoveBatch(vec![5, 2])).await.unwrap();
        assert_eq!(
            play_uris(&host),
            vec![
                "spotify:track:t0",
                "spotify:track:p0",
                "spotify:track:p2",
                "spotify:track:t1",
                "spotify:track:t3",
            ]
        );
        assert_eq!(core.snapshot().unwrap().priority_count, 2);

        // ClearUpcoming(priority_only = true) drops p0 and p2 while keeping t1 and t3.
        host.spotify.lock().log.clear();
        core.run(&host, Action::ClearUpcoming(true)).await.unwrap();
        assert_eq!(
            play_uris(&host),
            vec!["spotify:track:t0", "spotify:track:t1", "spotify:track:t3"]
        );
        assert_eq!(core.snapshot().unwrap().priority_count, 0);

        // ClearUpcoming(priority_only = false) leaves only current t0 playing.
        host.spotify.lock().log.clear();
        core.run(&host, Action::ClearUpcoming(false)).await.unwrap();
        assert_eq!(play_uris(&host), vec!["spotify:track:t0"]);
        assert!(core.snapshot().unwrap().upcoming.is_empty());
    }

    #[tokio::test]
    async fn soloist_two_tier_queue_updates_order_and_supersedes_prequeued_track() {
        let (core, host) = fixture(3, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Play).await.unwrap();
        core.handle_soloist_event(&host, soloist_snapshot("t0", 85_000)).await;
        core.soloist_tick(&host).await;
        assert_eq!(host.soloist_commands.lock().last(), Some(&SoloistCommand::AddToQueue("spotify:track:t1".into())));
        host.soloist_commands.lock().clear();

        // PlayNext inserts p0 ahead of already-prequeued t1.
        core.run(&host, Action::PlayNext(track("p0"), "search".into())).await.unwrap();
        let snap = core.snapshot().unwrap();
        assert_eq!(snap.priority_count, 1);
        assert_eq!(snap.queue[snap.upcoming[0]].id, "p0");

        // When the daemon enters stale t1, Soloist immediately takes over and plays p0.
        core.handle_soloist_event(&host, SoloistEvent::TrackChanged { item: soloist_item("t1") }).await;
        assert_eq!(core.snapshot().unwrap().current_uri, "spotify:track:p0");
        assert_eq!(host.soloist_commands.lock().as_slice(), [SoloistCommand::PlayUri("spotify:track:p0".into())]);

        // Add priority tracks, reorder via MoveUpcoming, and clear priority via ClearUpcoming(true).
        core.run(&host, Action::PlayNextBatch(vec![track("p1"), track("p2")], "search".into())).await.unwrap();
        core.run(&host, Action::MoveUpcoming(1, 0, Some(true))).await.unwrap();
        let reordered = core.snapshot().unwrap();
        assert_eq!(reordered.priority_count, 2);
        assert_eq!(reordered.queue[reordered.upcoming[0]].id, "p2");
        assert_eq!(reordered.queue[reordered.upcoming[1]].id, "p1");

        core.run(&host, Action::ClearUpcoming(true)).await.unwrap();
        let cleared = core.snapshot().unwrap();
        assert_eq!(cleared.priority_count, 0);
        assert_eq!(cleared.queue[cleared.upcoming[0]].id, "t1");
    }

    #[tokio::test]
    async fn soloist_play_promotes_priority_track_when_idle_and_order_from_preserves_removed_current() {
        // 1. Soloist play() with no current_index promotes from upcoming at position 0.
        let (core, host) = fixture(0, false).await;
        core.set_soloist_backend(&host, true, async { Ok(()) }).await.unwrap();
        core.run(&host, Action::Add(track("p0"), "search".into())).await.unwrap();
        assert_eq!(core.snapshot().unwrap().current_index, None);
        core.run(&host, Action::Play).await.unwrap();
        let snap = core.snapshot().unwrap();
        assert_eq!(snap.current_uri, "spotify:track:p0");
        assert_eq!(snap.position_ms, 0);
        assert_eq!(
            host.soloist_commands.lock().last(),
            Some(&SoloistCommand::PlayUri("spotify:track:p0".into()))
        );

        // 2. order_from with priority_count > 0 and current == None retains anchor + plan.
        let order = order_from(Some(1), &[2, 3], 1, false, "off", None, 0, &HashSet::new());
        assert_eq!(order, Some(vec![1, 2, 3]));
    }
}
