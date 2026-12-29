//! In-process playback engine host: owns the `renderer_engine::EngineHandle`,
//! startup `playback_state.json` + `playback_transport.json` restore & preview,
//! cache-mark fencing, playlist-row reuse receipts, and the coalesced background
//! persistence writer thread.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use renderer_engine::{EngineCommand, EngineConfig, EngineEvent, EngineHandle, ExternalHistoryEvent, Session};
use tokio::sync::{broadcast, mpsc as tokio_mpsc, oneshot, watch, Notify};

use crate::app::{
    clear_playback_snapshot, engine_state_dir, load_app_settings, load_playback_snapshot,
    save_playback_snapshot, save_playback_transport, unmark_cached_rows, PlaybackSnapshot,
    TransportFields, TransportSnapshot,
};
use crate::log;
use crate::presentation;
use crate::types::{
    ConnectDevice, HistoryPage, HistoryQuery, LoopRange, PlaybackState, PlaylistRows,
    PositionHeartbeat, QueueMetadata, QueueReceipt, RepeatMode, TimeRange, Track,
    TrackEditDefinition, TrackEditStatus,
};

const PERSIST_MIN_INTERVAL: Duration = Duration::from_secs(2);
const PERSIST_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const PERSIST_POSITION_DRIFT_MS: u32 = 15_000;
const NO_PERSISTED_POSITION: u64 = u64::MAX;

/// Playback/cache events fanned out to the UI consumer, media keys, and router.
#[derive(Clone, Debug)]
pub enum StateLine {
    State(PlaybackState),
    Position(PositionHeartbeat),
    Volume(u8),
    AudioOutputChanged(Option<String>),
    CachedIds(Vec<String>),
    UncachedIds(Vec<String>),
    CacheMarksReset,
}

/// Snapshot restored at startup (paused) or after an editor preview closes.
#[derive(Debug, Clone)]
pub struct RestoreSnapshot {
    pub queue: Arc<[Track]>,
    pub transport: TransportFields,
    pub resume_playing: bool,
}

impl RestoreSnapshot {
    pub fn from_playback(state: &PlaybackState, resume_playing: bool) -> Self {
        Self {
            queue: Arc::clone(&state.queue),
            transport: TransportFields::from_playback(state),
            resume_playing,
        }
        .normalized()
    }

    pub fn from_durable(snapshot: PlaybackSnapshot) -> Self {
        Self {
            queue: snapshot.queue,
            transport: snapshot.transport,
            resume_playing: false,
        }
        .normalized()
    }

    fn normalized(mut self) -> Self {
        unmark_cached_rows(&mut self.queue);
        let requested = self.transport.current_index.unwrap_or(0);
        self.transport.current_index = if self.queue.is_empty() {
            None
        } else {
            (requested..self.queue.len())
                .chain(0..requested.min(self.queue.len()))
                .find(|index| !self.queue[*index].unavailable)
        };
        if self.transport.current_index != Some(requested) {
            self.transport.position_ms = 0;
        } else if let Some(index) = self.transport.current_index {
            self.transport.position_ms = self
                .transport
                .position_ms
                .min(self.queue[index].duration_ms);
        }
        self
    }

    fn durable(&self) -> PlaybackSnapshot {
        PlaybackSnapshot::from_parts(Arc::clone(&self.queue), self.transport.clone())
    }
}

#[derive(Debug, Clone)]
struct RestorePlan {
    snapshot: RestoreSnapshot,
    sent: bool,
    preview_lease_id: Option<u64>,
}

/// Gate for the async startup `playback_state.json` disk load.
struct StartupRestoreLoad {
    done: AtomicBool,
    ready_tx: watch::Sender<bool>,
}

impl StartupRestoreLoad {
    fn pending() -> Self {
        let (ready_tx, _) = watch::channel(false);
        Self {
            done: AtomicBool::new(false),
            ready_tx,
        }
    }

    #[cfg(test)]
    fn already_done() -> Self {
        let (ready_tx, _) = watch::channel(true);
        Self {
            done: AtomicBool::new(true),
            ready_tx,
        }
    }

    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    fn finish(&self) {
        self.done.store(true, Ordering::Release);
        self.ready_tx.send_replace(true);
    }

    async fn wait(&self) {
        if self.is_done() {
            return;
        }
        let mut rx = self.ready_tx.subscribe();
        let _ = rx.wait_for(|ready| *ready).await;
    }

    fn wait_blocking(&self) {
        while !self.is_done() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[derive(Default)]
struct CacheMarkBook {
    cached_ids: HashSet<String>,
    invalidated_ids: HashSet<String>,
}

#[derive(Clone)]
struct PlaylistInstall {
    receipt: QueueReceipt,
    context: String,
    output: String,
    auth_generation: u64,
    edit_generation: u64,
}

#[derive(Default)]
pub(crate) struct PlaylistRowStart {
    pub automatic: bool,
    pub force_shuffle: bool,
    pub occurrences: Option<Vec<usize>>,
}

#[derive(serde::Serialize)]
pub struct PlayedPlaylistRow {
    pub receipt: Option<QueueReceipt>,
    /// The selected output's revision, which may be different from the engine's on Connect.
    pub queue_revision: u64,
}

#[derive(Debug)]
struct PersistedSnapshot {
    written_at: Instant,
    snapshot: PlaybackSnapshot,
    queue_identity: u64,
    queue_generation: u64,
    queue_revision: u64,
    transport_durable: bool,
}

impl PersistedSnapshot {
    fn new(
        snapshot: PlaybackSnapshot,
        queue_generation: u64,
        queue_revision: u64,
        written_at: Instant,
        transport_durable: bool,
    ) -> Self {
        let queue_identity = snapshot.queue_identity();
        Self {
            written_at,
            snapshot,
            queue_identity,
            queue_generation,
            queue_revision,
            transport_durable,
        }
    }

    fn queue_differs_from(&self, next: &PlaybackState, queue_generation: u64) -> bool {
        if self.queue_generation == queue_generation {
            return false;
        }
        if self.queue_revision != 0 && self.queue_revision == next.queue_revision {
            return false;
        }
        !normalized_rows_match(&self.snapshot.queue, &next.queue)
    }

    fn transport_scalars_differ_from(&self, next: &PlaybackState) -> bool {
        let t = &self.snapshot.transport;
        t.volume != next.volume
            || t.shuffle != next.shuffle
            || t.repeat != next.repeat
            || t.track_speed != next.track_speed
            || t.episode_speed != next.episode_speed
            || t.current_index != next.current_index
            || match (&t.queue_navigation, &next.queue_navigation) {
                (Some(old), Some(new)) => !Arc::ptr_eq(old, new) && old != new,
                (None, None) => false,
                _ => true,
            }
    }

    fn position_drifted_from(&self, next: &PlaybackState) -> bool {
        next.position_ms.abs_diff(self.snapshot.transport.position_ms) >= PERSIST_POSITION_DRIFT_MS
    }

    fn transport_exact_differs_from_state(&self, next: &PlaybackState) -> bool {
        !self.transport_durable
            || self.transport_scalars_differ_from(next)
            || self.snapshot.transport.position_ms != next.position_ms
    }

    fn transport_exact_differs_from_snapshot(&self, next: &PlaybackSnapshot) -> bool {
        !self.transport_durable || self.snapshot.transport != next.transport
    }
}

fn normalized_rows_match(a: &[Track], b: &[Track]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x == y || (x.cached != y.cached && same_row_ignoring_cached(x, y))
        })
}

fn same_row_ignoring_cached(x: &Track, y: &Track) -> bool {
    let Track {
        id, uri, name, artist_names, artist_ids, artist_id, album_id, album_name, cover_url,
        duration_ms, play_count, added_at, unavailable, unavailable_reason, cached: _, context,
        effective_edit,
    } = x;
    id == &y.id
        && uri == &y.uri
        && name == &y.name
        && artist_names == &y.artist_names
        && artist_ids == &y.artist_ids
        && artist_id == &y.artist_id
        && album_id == &y.album_id
        && album_name == &y.album_name
        && cover_url == &y.cover_url
        && duration_ms == &y.duration_ms
        && play_count == &y.play_count
        && added_at == &y.added_at
        && unavailable == &y.unavailable
        && unavailable_reason == &y.unavailable_reason
        && context == &y.context
        && effective_edit == &y.effective_edit
}

#[derive(Debug)]
enum PersistWrite {
    Snapshot(PlaybackSnapshot),
    Transport {
        transport: TransportSnapshot,
        durable: bool,
    },
}

impl PersistWrite {
    fn position_ms(&self) -> u32 {
        match self {
            PersistWrite::Snapshot(snapshot) => snapshot.transport.position_ms,
            PersistWrite::Transport { transport, .. } => transport.transport.position_ms,
        }
    }
}

#[derive(Debug)]
struct PersistDecision {
    compared: Option<(u64, u64)>,
    write: Option<PersistWrite>,
}

#[derive(Debug, Default)]
struct PersistenceSchedule {
    committed: Option<PersistedSnapshot>,
    committed_generation: u64,
    pending_generation: Option<u64>,
    last_checked_at: Option<Instant>,
    retry_at: Option<Instant>,
}

impl PersistenceSchedule {
    fn mark_dirty(&mut self, generation: u64) {
        if generation > self.committed_generation {
            self.pending_generation = Some(
                self.pending_generation
                    .map_or(generation, |pending| pending.max(generation)),
            );
        }
    }

    fn wait_for(&self, now: Instant) -> Option<Duration> {
        self.pending_generation.map(|_| {
            let deadline = self.retry_at.unwrap_or_else(|| {
                self.last_checked_at
                    .or_else(|| self.committed.as_ref().map(|c| c.written_at))
                    .map_or(now, |at| at + PERSIST_MIN_INTERVAL)
            });
            deadline.saturating_duration_since(now)
        })
    }

    fn record_unchanged(
        &mut self,
        attempted_generation: u64,
        latest_generation: u64,
        compared: Option<(u64, u64)>,
        checked_at: Instant,
    ) {
        if let (Some(committed), Some((queue_generation, queue_revision))) =
            (self.committed.as_mut(), compared)
        {
            committed.queue_generation = queue_generation;
            if queue_revision != 0 {
                committed.queue_revision = queue_revision;
            }
        }
        self.committed_generation = self.committed_generation.max(attempted_generation);
        self.pending_generation =
            (latest_generation > self.committed_generation).then_some(latest_generation);
        self.last_checked_at = Some(checked_at);
        self.retry_at = None;
    }

    fn record_success(
        &mut self,
        write: PersistWrite,
        attempted_generation: u64,
        latest_generation: u64,
        queue_generation: u64,
        queue_revision: u64,
        written_at: Instant,
    ) {
        match write {
            PersistWrite::Snapshot(snapshot) => {
                self.committed = Some(PersistedSnapshot::new(
                    snapshot,
                    queue_generation,
                    queue_revision,
                    written_at,
                    true,
                ));
            }
            PersistWrite::Transport { transport, durable } => {
                if let Some(committed) = self.committed.as_mut() {
                    committed.written_at = written_at;
                    committed.snapshot.transport = transport.transport;
                    committed.queue_generation = queue_generation;
                    if queue_revision != 0 {
                        committed.queue_revision = queue_revision;
                    }
                    committed.transport_durable = durable;
                }
            }
        }
        self.committed_generation = attempted_generation;
        self.pending_generation =
            (latest_generation > attempted_generation).then_some(latest_generation);
        self.last_checked_at = Some(written_at);
        self.retry_at = None;
    }

    fn record_failure(&mut self, latest_generation: u64, now: Instant) {
        self.mark_dirty(latest_generation);
        self.retry_at = Some(now + PERSIST_RETRY_INTERVAL);
    }
}

enum PersistCommand {
    SeedCommitted(PlaybackSnapshot),
    Dirty(u64),
    Clear(mpsc::Sender<Result<(), String>>),
    Checkpoint(mpsc::Sender<Result<(), String>>),
    Shutdown {
        generation: u64,
        result_tx: mpsc::Sender<Result<(), String>>,
    },
}

pub struct EngineHost {
    handle: EngineHandle,
    state_tx: broadcast::Sender<StateLine>,
    event_drain_tx: tokio_mpsc::UnboundedSender<oneshot::Sender<()>>,
    last_state: Mutex<Option<PlaybackState>>,
    observed_state: Mutex<Option<PlaybackState>>,
    has_authenticated_state: AtomicBool,
    cache_generation: AtomicU64,
    cache_marks: Mutex<CacheMarkBook>,
    account_identity: Mutex<Option<String>>,
    preview_active: AtomicBool,
    restore_pending: Mutex<Option<RestorePlan>>,
    startup_restore_load: Arc<StartupRestoreLoad>,
    startup_restore_settled: Notify,
    playlist_install: Mutex<Option<PlaylistInstall>>,
    next_install_id: AtomicU64,
    edit_generation: AtomicU64,
    persist_tx: mpsc::SyncSender<PersistCommand>,
    persist_generation: AtomicU64,
    last_persisted_position_ms: AtomicU64,
    queue_generation: AtomicU64,
    persist_thread: Mutex<Option<JoinHandle<()>>>,
    shutting_down: AtomicBool,
    shutdown_lock: Mutex<()>,
}

impl EngineHost {
    /// Starts the in-process playback engine on `runtime` and begins loading the
    /// persisted playback snapshot in parallel.
    pub fn start(
        runtime: &tokio::runtime::Handle,
    ) -> Result<(Arc<Self>, broadcast::Receiver<StateLine>), String> {
        let settings = load_app_settings();
        let state_dir = engine_state_dir();
        let presentation_mode = presentation::active();
        let audio_cache_limit_bytes = if settings.audio_cache_limit_mb == 0 {
            None
        } else {
            settings.audio_cache_limit_mb.checked_mul(1024 * 1024)
        };
        let (handle, mut events_rx) = renderer_engine::start(
            runtime,
            EngineConfig {
                state_directory: state_dir.clone(),
                audio_cache_limit_bytes,
                normalisation: settings.normalisation,
                spotify_listening_enabled: settings.spotify_listening_enabled && !presentation_mode,
                freshness_shuffle: settings.freshness_shuffle,
                audio_output_device: settings.audio_output_device.clone(),
                presentation: presentation_mode,
            },
        )?;

        let (state_tx, _) = broadcast::channel(64);
        let (event_drain_tx, mut event_drain_rx) = tokio_mpsc::unbounded_channel::<oneshot::Sender<()>>();
        let (persist_tx, persist_rx) = mpsc::sync_channel(4);
        let startup_restore_load = Arc::new(StartupRestoreLoad::pending());

        let host = Arc::new(Self {
            handle,
            state_tx,
            event_drain_tx,
            last_state: Mutex::new(None),
            observed_state: Mutex::new(None),
            has_authenticated_state: AtomicBool::new(false),
            cache_generation: AtomicU64::new(0),
            cache_marks: Mutex::new(CacheMarkBook::default()),
            account_identity: Mutex::new(None),
            preview_active: AtomicBool::new(false),
            restore_pending: Mutex::new(None),
            startup_restore_load: Arc::clone(&startup_restore_load),
            startup_restore_settled: Notify::new(),
            playlist_install: Mutex::new(None),
            next_install_id: AtomicU64::new(1),
            edit_generation: AtomicU64::new(0),
            persist_tx,
            persist_generation: AtomicU64::new(0),
            last_persisted_position_ms: AtomicU64::new(NO_PERSISTED_POSITION),
            queue_generation: AtomicU64::new(0),
            persist_thread: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            shutdown_lock: Mutex::new(()),
        });
        *host.persist_thread.lock() = Some(spawn_persistence_writer(&host, persist_rx));
        let lines = host.subscribe_lines();

        // Forward in-process engine events to state cache, persistence, and subscribers.
        let event_host = Arc::clone(&host);
        runtime.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    event = events_rx.recv() => match event {
                        Some(EngineEvent::State {
                            state,
                            cached_ids,
                            uncached_ids,
                        }) => event_host.on_state(state, cached_ids, uncached_ids).await,
                        Some(EngineEvent::Position(heartbeat)) => event_host.on_position(heartbeat),
                        Some(EngineEvent::Volume(volume)) => event_host.on_volume(volume),
                        Some(EngineEvent::AudioOutputChanged(endpoint)) => {
                            let _ = event_host.state_tx.send(StateLine::AudioOutputChanged(endpoint));
                        }
                        None => break,
                    },
                    Some(done) = event_drain_rx.recv() => {
                        let _ = done.send(());
                    }
                }
            }
        });

        // Load persisted playback_state.json + playback_transport.json in parallel.
        let loader_host = Arc::clone(&host);
        runtime.spawn_blocking(move || {
            struct Guard(Arc<StartupRestoreLoad>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.finish();
                }
            }
            let _guard = Guard(Arc::clone(&loader_host.startup_restore_load));
            if let Some(snapshot) = load_playback_snapshot() {
                let mut pending = loader_host.restore_pending.lock();
                if !loader_host.shutting_down.load(Ordering::Acquire) && pending.is_none() {
                    let position_ms = snapshot.transport.position_ms;
                    *pending = Some(RestorePlan {
                        snapshot: RestoreSnapshot::from_durable(snapshot.clone()),
                        sent: false,
                        preview_lease_id: None,
                    });
                    drop(pending);
                    loader_host
                        .last_persisted_position_ms
                        .store(u64::from(position_ms), Ordering::Release);
                    let _ = loader_host
                        .persist_tx
                        .send(PersistCommand::SeedCommitted(snapshot));
                }
            }
        });

        Ok((host, lines))
    }

    pub fn subscribe_lines(&self) -> broadcast::Receiver<StateLine> {
        self.state_tx.subscribe()
    }

    pub fn current_state(&self) -> Option<PlaybackState> {
        self.last_state.lock().clone()
    }

    /// Waits until every engine event already queued before this call has been
    /// applied to `last_state` and broadcast to subscribers.
    pub(crate) async fn drain_events(&self) {
        let (tx, rx) = oneshot::channel();
        if self.event_drain_tx.send(tx).is_ok() {
            let _ = rx.await;
        }
    }

    pub(crate) fn is_playing(&self) -> bool {
        self.observed_state
            .lock()
            .as_ref()
            .is_some_and(|state| state.playing)
    }

    pub async fn wait_for_startup_restore(&self) {
        self.startup_restore_load.wait().await;
    }

    /// Overlays the pending startup snapshot onto an empty authenticating state so
    /// frame 1 shows the last track, queue, position, and transport settings.
    pub fn apply_startup_playback_preview(&self, target: &mut PlaybackState) -> bool {
        if target.auth_state != "authenticating" || !target.queue.is_empty() {
            return false;
        }
        let pending = self.restore_pending.lock();
        let Some(plan) = pending.as_ref().filter(|plan| plan.preview_lease_id.is_none()) else {
            return false;
        };
        let snapshot = &plan.snapshot;
        let t = &snapshot.transport;
        target.playing = false;
        target.volume = t.volume;
        target.shuffle = t.shuffle;
        target.repeat = t.repeat.clone();
        target.track_speed = t.track_speed;
        target.episode_speed = t.episode_speed;
        target.current_index = t.current_index;
        target.queue = Arc::clone(&snapshot.queue);
        if let Some(track) = t.current_index.and_then(|idx| snapshot.queue.get(idx)) {
            target.current_uri = track.uri.clone();
            target.context = track.context.clone();
            target.duration_ms = track.duration_ms;
            let speed = if track.uri.starts_with("spotify:episode:") {
                t.episode_speed
            } else {
                t.track_speed
            };
            target.playback_speed = speed;
            target.audible_playback_speed = speed;
            target.position_ms = if track.duration_ms > 0 {
                t.position_ms.min(track.duration_ms)
            } else {
                t.position_ms
            };
            if !t.shuffle {
                if let Some(idx) = t.current_index {
                    let next: Vec<usize> = ((idx + 1)..snapshot.queue.len())
                        .filter(|&i| !snapshot.queue[i].unavailable)
                        .collect();
                    target.upcoming = Arc::from(next);
                }
            }
        } else {
            target.playback_speed = t.track_speed;
            target.audible_playback_speed = t.track_speed;
            target.position_ms = t.position_ms;
        }
        true
    }

    pub fn restore_is_pending(&self) -> bool {
        self.restore_pending
            .lock()
            .as_ref()
            .is_some_and(|plan| plan.preview_lease_id.is_none())
    }

    /// Waits until the engine holds the queue the startup preview shows, or
    /// there is none to restore. Before that the engine's queue is empty, and
    /// the restore would replace anything installed in it.
    pub async fn startup_restore_settled(&self) {
        self.wait_for_startup_restore().await;
        loop {
            let settled = self.startup_restore_settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if !self.restore_is_pending() {
                return;
            }
            settled.await;
        }
    }

    /// Claims the one-shot startup restore on the first `ready` state.
    pub fn begin_startup_restore(&self, state: &PlaybackState) -> Option<RestoreSnapshot> {
        if state.auth_state != "ready" {
            return None;
        }
        let mut pending = self.restore_pending.lock();
        let plan = pending
            .as_mut()
            .filter(|plan| plan.preview_lease_id.is_none() && !plan.sent)?;
        plan.sent = true;
        Some(plan.snapshot.clone())
    }

    /// Drains all already-queued engine events, clears the startup restore gate,
    /// and adopts the settled post-restore state.
    pub async fn finish_startup_restore(&self) -> Option<PlaybackState> {
        let (tx, rx) = oneshot::channel();
        if self.event_drain_tx.send(tx).is_ok() {
            let _ = rx.await;
        }
        let mut pending = self.restore_pending.lock();
        if pending.as_ref().is_some_and(|plan| plan.preview_lease_id.is_some()) {
            return None;
        }
        *pending = None;
        self.startup_restore_settled.notify_waiters();
        let state = self
            .observed_state
            .lock()
            .clone()
            .filter(|s| s.auth_state == "ready" && !s.preview)?;
        self.store_persistable_state(&state);
        drop(pending);
        self.mark_persistence_dirty();
        Some(state)
    }

    fn store_persistable_state(&self, state: &PlaybackState) {
        let mut last = self.last_state.lock();
        if last.as_ref().is_none_or(|old| {
            !Arc::ptr_eq(&old.queue, &state.queue)
                && (old.queue_revision == 0 || old.queue_revision != state.queue_revision)
        }) {
            self.queue_generation.fetch_add(1, Ordering::AcqRel);
        }
        *last = Some(state.clone());
    }

    // ------------------------------------------------------------------
    // Cache mark fencing
    // ------------------------------------------------------------------

    pub fn cache_generation(&self) -> u64 {
        self.cache_generation.load(Ordering::Acquire)
    }

    pub fn reconcile_cached_rows(&self, rows: &mut Arc<[Track]>, generation: u64) {
        let book = self.cache_marks.lock();
        let stale = generation != self.cache_generation();
        if !stale && book.cached_ids.is_empty() && book.invalidated_ids.is_empty() {
            return;
        }
        let target_cached = |row: &Track| {
            if book.cached_ids.contains(&row.id) {
                true
            } else if stale || book.invalidated_ids.contains(&row.id) {
                false
            } else {
                row.cached
            }
        };
        if !rows.iter().any(|row| row.cached != target_cached(row)) {
            return;
        }
        for row in Arc::make_mut(rows) {
            row.cached = target_cached(row);
        }
    }

    pub fn reconcile_cached_ids(&self, ids: &mut Vec<String>, generation: u64) {
        let book = self.cache_marks.lock();
        if generation != self.cache_generation() {
            ids.clear();
        }
        ids.retain(|id| !book.invalidated_ids.contains(id));
    }

    pub fn clear_cache_marks(&self) {
        self.cache_generation.fetch_add(1, Ordering::AcqRel);
        {
            let mut book = self.cache_marks.lock();
            book.cached_ids.clear();
            book.invalidated_ids.clear();
        }
        for state in [&self.last_state, &self.observed_state] {
            if let Some(state) = state.lock().as_mut() {
                state.cached_ids = None;
                state.uncached_ids = None;
                unmark_cached_rows(&mut state.queue);
            }
        }
        let _ = self.state_tx.send(StateLine::CacheMarksReset);
    }

    // ------------------------------------------------------------------
    // Direct in-process engine operations
    // ------------------------------------------------------------------

    pub async fn session(&self) -> Result<Session, String> {
        self.handle.session().await
    }

    pub async fn session_and_exclusions(
        &self,
        playlist_id: &str,
    ) -> Result<(Session, Vec<String>), String> {
        self.handle
            .session_and_exclusions(playlist_id.to_owned())
            .await
    }

    async fn send_command(&self, command: EngineCommand) -> Result<renderer_engine::CommandOutcome, String> {
        self.handle.command(command).await
    }

    pub async fn status(&self) -> Result<(), String> {
        self.send_command(EngineCommand::Status).await.map(|_| ())
    }

    pub async fn clear_audio_cache(&self) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::ClearAudioCache)
            .await
            .map(|_| ())
    }

    pub async fn play(&self) -> Result<(), String> {
        self.send_command(EngineCommand::Play).await.map(|_| ())
    }

    pub async fn pause(&self) -> Result<(), String> {
        self.send_command(EngineCommand::Pause).await.map(|_| ())
    }

    pub async fn next(&self) -> Result<(), String> {
        self.send_command(EngineCommand::Next).await.map(|_| ())
    }

    pub async fn previous(&self) -> Result<(), String> {
        self.send_command(EngineCommand::Previous).await.map(|_| ())
    }

    pub async fn seek(&self, position_ms: u32) -> Result<(), String> {
        self.send_command(EngineCommand::Seek { position_ms })
            .await
            .map(|_| ())
    }

    pub async fn set_volume(&self, percent: u8) -> Result<(), String> {
        self.send_command(EngineCommand::SetVolume {
            percent: percent.min(100),
        })
        .await
        .map(|_| ())
    }

    pub async fn set_shuffle(&self, enabled: bool) -> Result<(), String> {
        self.send_command(EngineCommand::SetShuffle { enabled })
            .await
            .map(|_| ())
    }

    pub async fn set_repeat(&self, mode: &str) -> Result<(), String> {
        let mode = RepeatMode::parse(mode)?;
        self.send_command(EngineCommand::SetRepeat { mode })
            .await
            .map(|_| ())
    }

    pub async fn set_playback_speed(&self, speed: f32) -> Result<(), String> {
        self.send_command(EngineCommand::SetPlaybackSpeed { speed })
            .await
            .map(|_| ())
    }

    pub async fn set_playback_speeds(
        &self,
        track_speed: f32,
        episode_speed: f32,
    ) -> Result<(), String> {
        self.send_command(EngineCommand::SetPlaybackSpeeds {
            track_speed,
            episode_speed,
        })
        .await
        .map(|_| ())
    }

    pub async fn play_queue(
        &self,
        queue: Vec<Track>,
        index: usize,
        position_ms: u32,
        context: &str,
        automatic_start: bool,
        start_paused: bool,
    ) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::PlayQueue {
            queue,
            index,
            position_ms,
            context: context.to_owned(),
            automatic_start,
            start_paused,
        })
        .await?;
        self.clear_preview_restore_pending();
        Ok(())
    }

    pub(crate) async fn play_playlist_row(
        &self,
        selection: PlaylistRows<Vec<Track>>,
        index: usize,
        context: &str,
        output: &str,
        start: PlaylistRowStart,
    ) -> Result<Option<PlayedPlaylistRow>, String> {
        let local = output.is_empty() || output == "soloist";
        let start_playing = output.is_empty();
        match selection {
            PlaylistRows::Reuse(receipt) => {
                // A fresh local start must register a new playlist run.
                if local && start.automatic { return Ok(None); }
                let edit_gen = self.edit_generation.load(Ordering::Acquire);
                let held = self.playlist_install.lock().clone();
                let Some(install) = held.filter(|install| {
                    install.receipt == receipt
                        && install.context == context
                        && install.output == output
                        && install.edit_generation == edit_gen
                }) else {
                    return Ok(None);
                };
                let outcome = self
                    .send_command(EngineCommand::PlayExistingQueueRow {
                        expected_revision: install.receipt.revision,
                        index,
                        local,
                        start_playing,
                        automatic_start: start.automatic,
                    })
                    .await?;
                if !outcome.changed || outcome.auth_generation != install.auth_generation {
                    return Ok(None);
                }
                self.clear_preview_restore_pending();
                Ok(Some(PlayedPlaylistRow {
                    queue_revision: install.receipt.revision,
                    receipt: Some(install.receipt),
                }))
            }
            PlaylistRows::Rows(rows) => {
                let edit_gen = self.edit_generation.load(Ordering::Acquire);
                if start.occurrences.as_ref().is_some_and(|ranks| ranks.len() != rows.len()) {
                    return Err("playlist occurrence count does not match queue rows".into());
                }
                let regenerated = self.observed_state.lock().as_ref().is_some_and(|playing| {
                    spotify_regenerated(playing, &rows, context, start.occurrences.is_none())
                });
                if local && !start.automatic && !start.force_shuffle && !regenerated {
                    let track = rows.get(index).ok_or("queue index is out of range")?;
                    let occurrence = start.occurrences.as_ref().map_or_else(
                        || rows[..index].iter().filter(|row| row.uri == track.uri && row.added_at == track.added_at).count(),
                        |ranks| ranks[index],
                    );
                    let outcome = self.send_command(EngineCommand::JumpPlaylistRow {
                        context: context.to_owned(), track: track.clone(), occurrence, start_playing,
                    }).await?;
                    if outcome.changed {
                        self.clear_preview_restore_pending();
                        // The stored rows need not match this view's sort or membership.
                        return Ok(Some(PlayedPlaylistRow {
                            receipt: None, queue_revision: outcome.rows_revision,
                        }));
                    }
                }
                let command = if local {
                    EngineCommand::PlayPlaylistQueue {
                        queue: rows,
                        index,
                        context: context.to_owned(),
                        automatic_start: start.automatic,
                        force_shuffle: start.force_shuffle,
                        occurrences: start.occurrences,
                        start_playing,
                    }
                } else {
                    EngineCommand::RestoreQueue {
                        queue: rows,
                        index,
                        position_ms: 0,
                        context: context.to_owned(),
                        preview_lease_id: 0,
                        only_if_preview: false,
                        resume_playing: false,
                        automatic_start: start.automatic,
                    }
                };
                let outcome = self.send_command(command).await?;
                if !outcome.changed {
                    return Ok(None);
                }
                let id = self.next_install_id.fetch_add(1, Ordering::Relaxed);
                let receipt = QueueReceipt {
                    install: format!("install-{id}"),
                    revision: outcome.rows_revision,
                };
                *self.playlist_install.lock() = Some(PlaylistInstall {
                    receipt: receipt.clone(),
                    context: context.to_owned(),
                    output: output.to_owned(),
                    auth_generation: outcome.auth_generation,
                    edit_generation: edit_gen,
                });
                self.clear_preview_restore_pending();
                Ok(Some(PlayedPlaylistRow {
                    queue_revision: receipt.revision,
                    receipt: Some(receipt),
                }))
            }
        }
    }

    pub(crate) async fn playlist_queue_status(&self, playlist_id: String) -> Result<&'static str, String> {
        self.handle.playlist_queue_status(playlist_id).await
    }

    pub(crate) async fn resume_playlist_queue(
        &self, playlist_id: String, members: Option<Vec<(String, Option<i64>)>>,
    ) -> Result<(), String> {
        self.resume_playlist_queue_mode(playlist_id, members, true).await
    }

    pub(crate) async fn resume_playlist_queue_mode(
        &self, playlist_id: String, members: Option<Vec<(String, Option<i64>)>>, start_playing: bool,
    ) -> Result<(), String> {
        if !self.send_command(EngineCommand::ResumePlaylistQueue { playlist_id, members, start_playing }).await?.changed {
            return Err("No playable songs remain in the saved queue".into());
        }
        *self.playlist_install.lock() = None;
        self.clear_preview_restore_pending();
        Ok(())
    }

    pub(crate) async fn play_only_track(&self, track: Track, context: String) -> Result<(), String> {
        self.play_only_track_mode(track, context, true).await
    }

    pub(crate) async fn play_only_track_mode(&self, track: Track, context: String, start_playing: bool) -> Result<(), String> {
        self.send_command(EngineCommand::PlayOnlyTrack { track, context, start_playing }).await?;
        *self.playlist_install.lock() = None;
        self.clear_preview_restore_pending();
        Ok(())
    }

    pub(crate) async fn restore_startup_queue(&self, snapshot: &RestoreSnapshot) -> Result<(), String> {
        self.send_command(EngineCommand::RestorePlayback {
            queue: snapshot.queue.to_vec(),
            index: snapshot.transport.current_index.unwrap_or(0),
            position_ms: snapshot.transport.position_ms,
            navigation: snapshot.transport.queue_navigation.clone(),
        }).await?;
        Ok(())
    }

    pub(crate) async fn select_paused_queue_row(&self, index: usize) -> Result<(), String> {
        self.send_command(EngineCommand::SelectPausedQueueRow { index }).await?;
        Ok(())
    }

    pub async fn restore_queue(
        &self,
        queue: &[Track],
        index: usize,
        position_ms: u32,
        context: &str,
        automatic_start: bool,
        resume_playing: bool,
    ) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::RestoreQueue {
            queue: queue.to_vec(),
            index,
            position_ms,
            context: context.to_owned(),
            preview_lease_id: 0,
            only_if_preview: false,
            resume_playing,
            automatic_start,
        })
        .await?;
        self.clear_preview_restore_pending();
        Ok(())
    }

    pub async fn preview_track_edit(
        &self,
        track: &Track,
        cuts: &[TimeRange],
        loop_range: Option<LoopRange>,
        position_ms: u32,
        preview_lease_id: u64,
    ) -> Result<(), String> {
        self.capture_preview_restore(preview_lease_id);
        self.send_command(EngineCommand::PreviewTrackEdit {
            track: track.clone(),
            cuts: cuts.to_vec(),
            loop_range,
            position_ms,
            preview_lease_id,
        })
        .await
        .map(|_| ())
    }

    pub async fn restore_preview(&self, preview_lease_id: u64) -> Result<(), String> {
        let snapshot = {
            let mut pending = self.restore_pending.lock();
            let Some(plan) = pending.as_mut().filter(|plan| {
                plan.preview_lease_id == Some(preview_lease_id)
            }) else {
                return Ok(());
            };
            if plan.sent {
                return Ok(());
            }
            plan.sent = true;
            plan.snapshot.clone()
        };
        let result = self
            .send_command(EngineCommand::RestoreQueue {
                queue: snapshot.queue.to_vec(),
                index: snapshot.transport.current_index.unwrap_or(0),
                position_ms: snapshot.transport.position_ms,
                context: String::new(),
                preview_lease_id,
                only_if_preview: true,
                resume_playing: snapshot.resume_playing,
                automatic_start: false,
            })
            .await
            .map(|_| ());
        self.finish_preview_restore(preview_lease_id, result.is_ok());
        result
    }

    pub async fn play_queue_index(&self, index: usize) -> Result<(), String> {
        self.send_command(EngineCommand::PlayQueueIndex { index })
            .await
            .map(|_| ())
    }

    pub async fn set_queue_cursor(&self, index: usize, position_ms: u32, preserve_playlist: bool) -> Result<(), String> {
        self.send_command(EngineCommand::SetQueueCursor { index, position_ms, preserve_playlist })
            .await
            .map(|_| ())
    }

    pub async fn add_queue(&self, track: &Track, context: &str) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::AddQueue {
            track: track.clone(),
            context: context.to_owned(),
        })
        .await
        .map(|_| ())
    }

    pub async fn add_queue_batch(&self, tracks: &[Track], context: &str, background: bool) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::AddQueueBatch {
            tracks: tracks.to_vec(),
            context: context.to_owned(),
            background,
        })
        .await
        .map(|_| ())
    }

    pub async fn play_next(&self, track: &Track, context: &str) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::PlayNext {
            track: track.clone(),
            context: context.to_owned(),
        })
        .await
        .map(|_| ())
    }

    pub async fn play_next_batch(&self, tracks: &[Track], context: &str) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::PlayNextBatch {
            tracks: tracks.to_vec(),
            context: context.to_owned(),
        })
        .await
        .map(|_| ())
    }

    pub async fn remove_queue(&self, index: usize) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::RemoveQueue { index })
            .await
            .map(|_| ())
    }

    pub async fn remove_queue_batch(&self, indices: Vec<usize>) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::RemoveQueueBatch { indices })
            .await
            .map(|_| ())
    }

    pub async fn move_queue(&self, from: usize, to: usize) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::MoveQueue { from, to })
            .await
            .map(|_| ())
    }

    pub async fn move_upcoming(
        &self,
        from: usize,
        to: usize,
        target_priority: Option<bool>,
    ) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::MoveUpcoming {
            from,
            to,
            target_priority,
        })
        .await
        .map(|_| ())
    }

    pub async fn clear_upcoming(&self, priority_only: bool) -> Result<(), String> {
        *self.playlist_install.lock() = None;
        self.send_command(EngineCommand::ClearUpcoming { priority_only })
            .await
            .map(|_| ())
    }

    pub async fn login(&self) -> Result<(), String> {
        self.send_command(EngineCommand::Login).await.map(|_| ())
    }

    pub async fn set_normalisation(&self, enabled: bool) -> Result<(), String> {
        self.send_command(EngineCommand::SetNormalisation { enabled })
            .await
            .map(|_| ())
    }

    pub async fn set_spotify_listening_enabled(&self, enabled: bool) -> Result<(), String> {
        self.send_command(EngineCommand::SetSpotifyListeningEnabled { enabled })
            .await
            .map(|_| ())
    }

    pub async fn set_freshness_shuffle(&self, enabled: bool) -> Result<(), String> {
        self.send_command(EngineCommand::SetFreshnessShuffle { enabled })
            .await
            .map(|_| ())
    }

    pub async fn set_output_device(&self, device: Option<String>) -> Result<(), String> {
        self.send_command(EngineCommand::SetOutputDevice { device })
            .await
            .map(|_| ())
    }

    pub fn record_external_history(&self, event: ExternalHistoryEvent) {
        self.handle.record_external_history(event);
    }

    pub async fn logout(&self) -> Result<(), String> {
        self.send_command(EngineCommand::Logout).await?;
        self.wait_for_startup_restore().await;
        self.clear_session_restore();
        self.clear_persisted_playback_state().await
    }

    pub async fn get_history(&self, query: HistoryQuery) -> Result<HistoryPage, String> {
        self.handle.get_history(query).await
    }

    pub async fn clear_history(&self) -> Result<(), String> {
        self.handle.clear_history().await.map(|_| ())
    }

    pub async fn get_track_waveform_sfwf(&self, track_id: &str) -> Result<Vec<u8>, String> {
        self.handle
            .get_track_waveform_sfwf(track_id.to_owned())
            .await
    }

    pub async fn cancel_track_waveform(&self, track_id: &str) -> Result<(), String> {
        self.handle.cancel_track_waveform(track_id.to_owned()).await
    }

    pub async fn discover_connect_devices(&self) -> Result<Vec<ConnectDevice>, String> {
        self.handle.discover_connect_devices().await
    }

    pub async fn activate_connect_device(&self, device_id: &str) -> Result<(), String> {
        self.handle
            .activate_connect_device(device_id.to_owned())
            .await
    }

    pub async fn track_edit_status(
        &self,
        track_id: &str,
        playlist_id: Option<&str>,
    ) -> Result<TrackEditStatus, String> {
        self.handle
            .track_edit_status(track_id.to_owned(), playlist_id.map(str::to_owned))
            .await
    }

    pub async fn save_track_edit(
        &self,
        track_id: &str,
        duration_ms: u32,
        cuts: &[TimeRange],
        loop_range: Option<LoopRange>,
    ) -> Result<TrackEditDefinition, String> {
        self.edit_generation.fetch_add(1, Ordering::AcqRel);
        *self.playlist_install.lock() = None;
        self.handle
            .save_track_edit(track_id.to_owned(), duration_ms, cuts.to_vec(), loop_range)
            .await
    }

    pub async fn delete_track_edit(&self, track_id: &str) -> Result<(), String> {
        self.edit_generation.fetch_add(1, Ordering::AcqRel);
        *self.playlist_install.lock() = None;
        self.handle.delete_track_edit(track_id.to_owned()).await
    }

    pub async fn set_playlist_track_edit_enabled(
        &self,
        playlist_id: &str,
        track_id: &str,
        enabled: bool,
    ) -> Result<(), String> {
        self.edit_generation.fetch_add(1, Ordering::AcqRel);
        *self.playlist_install.lock() = None;
        self.handle
            .set_playlist_track_edit_enabled(playlist_id.to_owned(), track_id.to_owned(), enabled)
            .await
    }

    pub async fn set_playlist_track_excluded(
        &self,
        playlist_id: &str,
        track_id: &str,
        excluded: bool,
    ) -> Result<(), String> {
        self.handle
            .set_playlist_track_excluded(playlist_id.to_owned(), track_id.to_owned(), excluded)
            .await
    }

    pub async fn queue_metadata(&self, context: Option<&str>) -> Result<QueueMetadata, String> {
        self.handle
            .queue_metadata(context.map(str::to_owned))
            .await
    }

    // ------------------------------------------------------------------
    // Lifecycle, persistence & event ingestion
    // ------------------------------------------------------------------

    pub(crate) fn checkpoint_for_update(&self) {
        let (playlist_tx, playlist_rx) = mpsc::channel();
        let handle = self.handle.clone();
        tauri::async_runtime::spawn(async move {
            let _ = playlist_tx.send(handle.checkpoint_playlist_queue().await);
        });
        let (tx, rx) = mpsc::channel();
        let result = self
            .persist_tx
            .send(PersistCommand::Checkpoint(tx))
            .map_err(|_| "playback-state writer is unavailable".to_owned())
            .and_then(|()| {
                rx.recv()
                    .map_err(|error| format!("playback-state writer stopped: {error}"))?
            });
        if let Err(error) = result {
            log::warn(&format!("could not checkpoint playback state before update: {error}"));
        }
        if let Err(error) = playlist_rx.recv_timeout(Duration::from_secs(4))
            .map_err(|error| error.to_string())
            .and_then(|result| result)
        {
            log::warn(&format!("could not checkpoint the playlist queue before update: {error}"));
        }
    }

    pub fn shutdown_engine(&self) {
        let _shutdown = self.shutdown_lock.lock();
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        log::info("engine shutdown requested");

        // Drain Spotify listening & stop audio cleanly on the engine actor.
        let handle = self.handle.clone();
        let _ = std::thread::Builder::new()
            .name("engine-shutdown".to_owned())
            .spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                {
                    rt.block_on(async {
                        let _ = tokio::time::timeout(Duration::from_secs(4), handle.shutdown()).await;
                    });
                }
            })
            .and_then(|t| t.join().map_err(|_| std::io::Error::other("shutdown panicked")));

        self.startup_restore_load.wait_blocking();

        let generation = self.persist_generation.load(Ordering::Acquire);
        let (result_tx, result_rx) = mpsc::channel();
        if self
            .persist_tx
            .send(PersistCommand::Shutdown {
                generation,
                result_tx,
            })
            .is_ok()
        {
            match result_rx.recv() {
                Ok(Err(error)) => log::warn(&format!("could not persist playback state: {error}")),
                Err(error) => log::warn(&format!(
                    "playback-state writer stopped before shutdown flush: {error}"
                )),
                Ok(Ok(())) => {}
            }
        }
        if let Some(writer) = self.persist_thread.lock().take() {
            let _ = writer.join();
        }
    }

    fn clear_preview_restore_pending(&self) {
        let mut pending = self.restore_pending.lock();
        if pending.as_ref().is_some_and(|plan| plan.preview_lease_id.is_some()) {
            *pending = None;
        }
    }

    fn capture_preview_restore(&self, preview_lease_id: u64) {
        let mut pending = self.restore_pending.lock();
        if let Some(plan) = pending.as_mut() {
            plan.preview_lease_id = Some(preview_lease_id);
            plan.sent = false;
            return;
        }
        let Some(state) = self
            .last_state
            .lock()
            .as_ref()
            .filter(|state| state.auth_state == "ready")
            .cloned()
        else {
            return;
        };
        *pending = Some(RestorePlan {
            snapshot: RestoreSnapshot::from_playback(&state, state.playing),
            sent: false,
            preview_lease_id: Some(preview_lease_id),
        });
    }

    fn finish_preview_restore(&self, preview_lease_id: u64, success: bool) {
        let mut pending = self.restore_pending.lock();
        let Some(plan) = pending
            .as_mut()
            .filter(|plan| plan.preview_lease_id == Some(preview_lease_id))
        else {
            return;
        };
        if success {
            *pending = None;
        } else {
            plan.sent = false;
        }
    }

    fn clear_session_restore(&self) {
        *self.account_identity.lock() = None;
        *self.playlist_install.lock() = None;
        {
            let mut pending = self.restore_pending.lock();
            let mut last_state = self.last_state.lock();
            *pending = None;
            self.startup_restore_settled.notify_waiters();
            *last_state = None;
            *self.observed_state.lock() = None;
            self.has_authenticated_state.store(false, Ordering::Release);
        }
        self.preview_active.store(false, Ordering::Release);
        self.clear_cache_marks();
    }

    async fn clear_persisted_playback_state(&self) -> Result<(), String> {
        self.persist_generation.fetch_add(1, Ordering::AcqRel);
        let persist_tx = self.persist_tx.clone();
        tokio::task::spawn_blocking(move || {
            let (result_tx, result_rx) = mpsc::channel();
            let result = persist_tx
                .send(PersistCommand::Clear(result_tx))
                .map_err(|_| "playback-state writer is unavailable".to_owned())
                .and_then(|()| {
                    result_rx.recv().map_err(|error| {
                        format!("playback-state writer stopped during clear: {error}")
                    })?
                });
            match result {
                Ok(()) => Ok(()),
                Err(error) => clear_playback_snapshot().map_err(|fallback| {
                    format!("{error}; direct playback-state clear failed: {fallback}")
                }),
            }
        })
        .await
        .map_err(|error| format!("playback-state clear did not finish: {error}"))?
    }

    async fn on_state(
        &self,
        state: PlaybackState,
        cached_ids: Vec<String>,
        uncached_ids: Vec<String>,
    ) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let account_changed = {
            let mut identity = self.account_identity.lock();
            let next = if state.auth_state == "ready" {
                Some(state.username.clone())
            } else if matches!(state.auth_state.as_str(), "logged_out" | "needs_login") {
                None
            } else {
                identity.clone()
            };
            let changed = identity.is_some() && *identity != next;
            *identity = next;
            changed
        };
        if account_changed {
            *self.playlist_install.lock() = None;
            self.clear_cache_marks();
        }
        {
            let mut book = self.cache_marks.lock();
            for id in &uncached_ids {
                book.cached_ids.remove(id);
                book.invalidated_ids.insert(id.clone());
            }
            for id in &cached_ids {
                book.invalidated_ids.remove(id);
                book.cached_ids.insert(id.clone());
            }
        }
        let was_preview = self.preview_active.swap(state.preview, Ordering::AcqRel);
        if state.auth_state == "ready" && !self.startup_restore_load.is_done() {
            self.startup_restore_load.wait().await;
        }
        let mut pending = self.restore_pending.lock();
        *self.observed_state.lock() = Some(state.clone());
        if state.auth_state == "ready" && !state.preview {
            self.has_authenticated_state.store(true, Ordering::Release);
        }
        if was_preview
            && !state.preview
            && pending.as_ref().is_some_and(|plan| plan.preview_lease_id.is_some())
        {
            *pending = None;
        }
        let suppress_broadcast = pending
            .as_ref()
            .is_some_and(|plan| plan.preview_lease_id.is_none() && plan.sent && state.auth_state == "ready");
        let suppress_snapshot = state.preview
            || pending
                .as_ref()
                .is_some_and(|plan| plan.preview_lease_id.is_none() && state.auth_state == "ready");
        if !suppress_snapshot {
            self.store_persistable_state(&state);
            drop(pending);
            self.mark_persistence_dirty();
        } else {
            drop(pending);
        }
        if suppress_broadcast {
            if !uncached_ids.is_empty() {
                let _ = self.state_tx.send(StateLine::UncachedIds(uncached_ids));
            }
            if !cached_ids.is_empty() {
                let _ = self.state_tx.send(StateLine::CachedIds(cached_ids));
            }
        } else {
            let _ = self.state_tx.send(StateLine::State(state));
        }
    }

    fn on_position(&self, heartbeat: PositionHeartbeat) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if let Some(observed) = self.observed_state.lock().as_mut() {
            observed.position_ms = heartbeat.position_ms;
            observed.duration_ms = heartbeat.duration_ms;
        }
        let changed = if self.preview_active.load(Ordering::Acquire) {
            false
        } else if let Some(last) = self.last_state.lock().as_mut() {
            last.position_ms = heartbeat.position_ms;
            last.duration_ms = heartbeat.duration_ms;
            true
        } else {
            false
        };
        if changed {
            let last_persisted = self.last_persisted_position_ms.load(Ordering::Acquire);
            let drifted = u32::try_from(last_persisted).map_or(true, |persisted| {
                heartbeat.position_ms.abs_diff(persisted) >= PERSIST_POSITION_DRIFT_MS
            });
            if drifted {
                self.mark_persistence_dirty();
            }
        }
        let _ = self.state_tx.send(StateLine::Position(heartbeat));
    }

    fn on_volume(&self, volume: u8) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if let Some(observed) = self.observed_state.lock().as_mut() {
            observed.volume = volume;
        }
        if let Some(last) = self.last_state.lock().as_mut() {
            last.volume = volume;
            self.mark_persistence_dirty();
        }
        let _ = self.state_tx.send(StateLine::Volume(volume));
    }

    fn mark_persistence_dirty(&self) {
        let generation = self.persist_generation.fetch_add(1, Ordering::AcqRel) + 1;
        match self.persist_tx.try_send(PersistCommand::Dirty(generation)) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) if self.shutting_down.load(Ordering::Relaxed) => {}
            Err(TrySendError::Disconnected(_)) => log::warn("playback-state writer is unavailable"),
        }
    }

    fn shutdown_write(
        &self,
        committed: Option<&PersistedSnapshot>,
    ) -> Option<(PersistWrite, u64, u64)> {
        let pending = self.restore_pending.lock();
        let last_state = self.last_state.lock();
        let queue_generation = self.queue_generation.load(Ordering::Acquire);
        if let Some(plan) = pending.as_ref() {
            let snapshot = plan.snapshot.durable();
            if let Some(committed) = committed {
                if normalized_rows_match(&committed.snapshot.queue, &snapshot.queue) {
                    return committed
                        .transport_exact_differs_from_snapshot(&snapshot)
                        .then(|| {
                            (
                                PersistWrite::Transport {
                                    transport: TransportSnapshot::from_snapshot(
                                        &snapshot,
                                        committed.queue_identity,
                                    ),
                                    durable: true,
                                },
                                committed.queue_generation,
                                committed.queue_revision,
                            )
                        });
                }
            }
            return Some((PersistWrite::Snapshot(snapshot), queue_generation, 0));
        }
        let state = last_state.as_ref().filter(|state| {
            self.has_authenticated_state.load(Ordering::Acquire)
                && !matches!(state.auth_state.as_str(), "needs_login" | "logged_out")
        })?;
        if let Some(committed) = committed {
            if !committed.queue_differs_from(state, queue_generation) {
                return committed
                    .transport_exact_differs_from_state(state)
                    .then(|| {
                        (
                            PersistWrite::Transport {
                                transport: TransportSnapshot::from_playback(
                                    state,
                                    committed.queue_identity,
                                ),
                                durable: true,
                            },
                            queue_generation,
                            state.queue_revision,
                        )
                    });
            }
        }
        Some((
            PersistWrite::Snapshot(PlaybackSnapshot::from_playback(state)),
            queue_generation,
            state.queue_revision,
        ))
    }

    fn due_write(&self, committed: Option<&PersistedSnapshot>) -> PersistDecision {
        if !self.startup_restore_load.is_done() || self.restore_pending.lock().is_some() {
            return PersistDecision {
                compared: None,
                write: None,
            };
        }
        let last_state = self.last_state.lock();
        let Some(state) = last_state
            .as_ref()
            .filter(|state| state.auth_state == "ready")
        else {
            return PersistDecision {
                compared: None,
                write: None,
            };
        };
        let queue_generation = self.queue_generation.load(Ordering::Acquire);
        let write = match committed {
            None => Some(PersistWrite::Snapshot(PlaybackSnapshot::from_playback(state))),
            Some(committed) if committed.queue_differs_from(state, queue_generation) => {
                Some(PersistWrite::Snapshot(PlaybackSnapshot::from_playback(state)))
            }
            Some(committed) if committed.transport_scalars_differ_from(state) => {
                Some(PersistWrite::Transport {
                    transport: TransportSnapshot::from_playback(state, committed.queue_identity),
                    durable: true,
                })
            }
            Some(committed) if committed.position_drifted_from(state) => {
                Some(PersistWrite::Transport {
                    transport: TransportSnapshot::from_playback(state, committed.queue_identity),
                    durable: false,
                })
            }
            Some(_) => None,
        };
        PersistDecision {
            compared: Some((queue_generation, state.queue_revision)),
            write,
        }
    }
}

fn spawn_persistence_writer(
    host: &Arc<EngineHost>,
    commands: mpsc::Receiver<PersistCommand>,
) -> JoinHandle<()> {
    let weak = Arc::downgrade(host);
    std::thread::Builder::new()
        .name("playback-state-writer".to_owned())
        .spawn(move || run_persistence_writer(weak, commands))
        .expect("playback-state writer thread")
}

fn run_persistence_writer(
    host: std::sync::Weak<EngineHost>,
    commands: mpsc::Receiver<PersistCommand>,
) {
    let mut schedule = PersistenceSchedule::default();
    let flush_write = |write: &PersistWrite| match write {
        PersistWrite::Snapshot(snapshot) => save_playback_snapshot(snapshot),
        PersistWrite::Transport { transport, durable } => {
            save_playback_transport(transport, *durable)
        }
    };

    loop {
        let now = Instant::now();
        let command = match schedule.wait_for(now) {
            Some(delay) if delay.is_zero() => match commands.try_recv() {
                Ok(command) => Some(command),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => break,
            },
            Some(delay) => match commands.recv_timeout(delay) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match commands.recv() {
                Ok(command) => Some(command),
                Err(_) => break,
            },
        };
        let Some(host) = host.upgrade() else {
            break;
        };
        match command {
            Some(PersistCommand::SeedCommitted(snapshot)) => {
                let pos = snapshot.transport.position_ms;
                schedule.committed = Some(PersistedSnapshot::new(
                    snapshot,
                    host.queue_generation.load(Ordering::Acquire),
                    0,
                    Instant::now(),
                    true,
                ));
                host.last_persisted_position_ms
                    .store(u64::from(pos), Ordering::Release);
            }
            Some(PersistCommand::Dirty(generation)) => {
                schedule.mark_dirty(generation);
            }
            Some(PersistCommand::Clear(result_tx)) => {
                let result = clear_playback_snapshot();
                if result.is_ok() {
                    schedule.committed = None;
                    schedule.committed_generation =
                        host.persist_generation.load(Ordering::Acquire);
                    schedule.pending_generation = None;
                    schedule.retry_at = None;
                    host.last_persisted_position_ms
                        .store(NO_PERSISTED_POSITION, Ordering::Release);
                }
                let _ = result_tx.send(result);
            }
            Some(PersistCommand::Checkpoint(result_tx)) => {
                let result = match host.shutdown_write(schedule.committed.as_ref()) {
                    Some((write, queue_gen, queue_rev)) => {
                        let res = flush_write(&write);
                        if res.is_ok() {
                            let pos = write.position_ms();
                            let latest = host.persist_generation.load(Ordering::Acquire);
                            schedule.record_success(
                                write,
                                latest,
                                latest,
                                queue_gen,
                                queue_rev,
                                Instant::now(),
                            );
                            host.last_persisted_position_ms
                                .store(u64::from(pos), Ordering::Release);
                        }
                        res
                    }
                    None => Ok(()),
                };
                let _ = result_tx.send(result);
            }
            Some(PersistCommand::Shutdown {
                generation,
                result_tx,
            }) => {
                let result = match host.shutdown_write(schedule.committed.as_ref()) {
                    Some((write, queue_gen, queue_rev)) => {
                        let res = flush_write(&write);
                        if res.is_ok() {
                            let pos = write.position_ms();
                            schedule.record_success(
                                write,
                                generation,
                                generation,
                                queue_gen,
                                queue_rev,
                                Instant::now(),
                            );
                            host.last_persisted_position_ms
                                .store(u64::from(pos), Ordering::Release);
                        }
                        res
                    }
                    None => Ok(()),
                };
                let _ = result_tx.send(result);
                break;
            }
            None => {
                let attempted = host.persist_generation.load(Ordering::Acquire);
                let decision = host.due_write(schedule.committed.as_ref());
                match decision.write {
                    None => {
                        let latest = host.persist_generation.load(Ordering::Acquire);
                        schedule.record_unchanged(
                            attempted,
                            latest,
                            decision.compared,
                            Instant::now(),
                        );
                    }
                    Some(write) => {
                        let (queue_gen, queue_rev) = decision.compared.unwrap_or((0, 0));
                        match flush_write(&write) {
                            Ok(()) => {
                                let pos = write.position_ms();
                                let latest = host.persist_generation.load(Ordering::Acquire);
                                schedule.record_success(
                                    write,
                                    attempted,
                                    latest,
                                    queue_gen,
                                    queue_rev,
                                    Instant::now(),
                                );
                                host.last_persisted_position_ms
                                    .store(u64::from(pos), Ordering::Release);
                            }
                            Err(error) => {
                                log::warn(&format!("could not persist playback state: {error}"));
                                let latest = host.persist_generation.load(Ordering::Acquire);
                                schedule.record_failure(latest, Instant::now());
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Whether Spotify replaced its own playlist (a Daily Mix, Discover Weekly)
/// since it was queued. Picking a row normally moves within the queue, which
/// keeps its order through the listener's edits; here that queue is an old
/// list, and what follows the picked song would not be what the page shows.
/// `source_order` is false for a sorted view, whose order says nothing.
fn spotify_regenerated(playing: &PlaybackState, rows: &[Track], context: &str, source_order: bool) -> bool {
    if !context.starts_with("playlist:37i9dQZ") {
        return false;
    }
    let queued: Vec<_> = playing.queue.iter().filter(|row| row.context == context)
        .map(|row| (row.uri.as_str(), row.added_at)).collect();
    if queued.is_empty() {
        return false;
    }
    let shown: Vec<_> = rows.iter().map(|row| (row.uri.as_str(), row.added_at)).collect();
    let known: HashSet<_> = queued.iter().copied().collect();
    if shown.iter().any(|row| !known.contains(row)) {
        return true;
    }
    let kept: HashSet<_> = shown.iter().copied().collect();
    source_order && !playing.shuffle && queued.into_iter().filter(|row| kept.contains(row)).ne(shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, unavailable: bool) -> Track {
        Track {
            id: id.to_owned(),
            uri: format!("spotify:track:{id}"),
            duration_ms: 180_000,
            unavailable,
            ..Track::default()
        }
    }

    #[test]
    fn restore_snapshot_normalizes_unavailable_rows_and_clears_cached_marks() {
        let mut t0 = track("a", true);
        t0.cached = true;
        let mut t1 = track("b", false);
        t1.cached = true;
        let snapshot = RestoreSnapshot {
            queue: Arc::from([t0, t1]),
            transport: TransportFields {
                current_index: Some(0),
                position_ms: 90_000,
                volume: 60,
                shuffle: true,
                repeat: "context".to_owned(),
                track_speed: 1.25,
                episode_speed: 1.5,
                queue_navigation: None,
            },
            resume_playing: false,
        }
        .normalized();
        assert_eq!(snapshot.transport.current_index, Some(1));
        assert_eq!(snapshot.transport.position_ms, 0);
        assert!(snapshot.queue.iter().all(|t| !t.cached));
    }

    #[test]
    fn a_row_of_a_regenerated_spotify_playlist_does_not_jump_into_the_old_queue() {
        const MIX: &str = "playlist:37i9dQZF1E394WLKzbBmdD";
        let rows = |ids: &[&str], context: &str| ids.iter().map(|id| Track {
            context: context.into(), ..track(id, false)
        }).collect::<Vec<_>>();
        let playing = |ids: &[&str], context: &str, shuffle| PlaybackState {
            queue: rows(ids, context).into(), shuffle, ..PlaybackState::default()
        };
        let old = playing(&["tokyo", "lying", "levitate", "asleep"], MIX, false);
        let regenerated = |shown: &[&str], source_order| spotify_regenerated(&old, &rows(shown, MIX), MIX, source_order);
        assert!(regenerated(&["lying", "asleep", "salt", "tokyo", "levitate"], true));
        assert!(regenerated(&["salt", "lying"], false), "a new song shows it in any sort");
        assert!(regenerated(&["lying", "asleep", "tokyo", "levitate"], true));
        assert!(!regenerated(&["tokyo", "lying", "levitate", "asleep"], true));
        assert!(!regenerated(&["asleep", "levitate", "lying", "tokyo"], false), "only sorted by the listener");

        // A shuffled queue keeps its order while the songs are the same.
        let shuffled = playing(&["tokyo", "lying"], MIX, true);
        assert!(!spotify_regenerated(&shuffled, &rows(&["lying", "tokyo"], MIX), MIX, true));
        // The listener's own playlists keep their queue through edits.
        let own = playing(&["a", "b"], "playlist:mine", false);
        assert!(!spotify_regenerated(&own, &rows(&["b", "c", "a"], "playlist:mine"), "playlist:mine", true));
        // Another list is playing: there is no old queue to leave.
        assert!(!spotify_regenerated(&own, &rows(&["b"], MIX), MIX, true));
    }

    #[test]
    fn normalized_rows_match_ignores_cached_bit_only() {
        let a = vec![track("a", false), track("b", false)];
        let mut b = a.clone();
        b[0].cached = true;
        assert!(normalized_rows_match(&a, &b));
        b[1].name = "renamed".to_owned();
        assert!(!normalized_rows_match(&a, &b));
    }

    #[test]
    fn startup_preview_populates_empty_authenticating_state_only() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "spotifine-host-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (handle, _events) = renderer_engine::start(
            rt.handle(),
            EngineConfig {
                state_directory: dir.clone(),
                audio_cache_limit_bytes: Some(1024 * 1024),
                normalisation: false,
                spotify_listening_enabled: false,
                freshness_shuffle: false,
                audio_output_device: None,
                presentation: true,
            },
        )
        .unwrap();
        let (state_tx, _) = broadcast::channel(8);
        let (event_drain_tx, _event_drain_rx) = tokio_mpsc::unbounded_channel();
        let (persist_tx, _persist_rx) = mpsc::sync_channel(4);
        let host = EngineHost {
            handle,
            state_tx,
            event_drain_tx,
            last_state: Mutex::new(None),
            observed_state: Mutex::new(None),
            has_authenticated_state: AtomicBool::new(false),
            cache_generation: AtomicU64::new(0),
            cache_marks: Mutex::new(CacheMarkBook::default()),
            account_identity: Mutex::new(None),
            preview_active: AtomicBool::new(false),
            restore_pending: Mutex::new(Some(RestorePlan {
                snapshot: RestoreSnapshot {
                    queue: Arc::from([track("a", false), track("b", false)]),
                    transport: TransportFields {
                        current_index: Some(0),
                        position_ms: 42_000,
                        volume: 75,
                        shuffle: false,
                        repeat: "off".to_owned(),
                        track_speed: 1.0,
                        episode_speed: 1.5,
                        queue_navigation: None,
                    },
                    resume_playing: false,
                },
                sent: false,
                preview_lease_id: None,
            })),
            startup_restore_load: Arc::new(StartupRestoreLoad::already_done()),
            startup_restore_settled: Notify::new(),
            playlist_install: Mutex::new(None),
            next_install_id: AtomicU64::new(1),
            edit_generation: AtomicU64::new(0),
            persist_tx,
            persist_generation: AtomicU64::new(0),
            last_persisted_position_ms: AtomicU64::new(NO_PERSISTED_POSITION),
            queue_generation: AtomicU64::new(0),
            persist_thread: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            shutdown_lock: Mutex::new(()),
        };
        let mut target = PlaybackState {
            auth_state: "authenticating".to_owned(),
            ..PlaybackState::default()
        };
        assert!(host.apply_startup_playback_preview(&mut target));
        assert_eq!(target.queue.len(), 2);
        assert_eq!(target.current_index, Some(0));
        assert_eq!(target.position_ms, 42_000);
        assert_eq!(target.volume, 75);
        assert_eq!(target.upcoming.as_ref(), &[1]);
        // Does not overwrite an already-populated or ready state.
        assert!(!host.apply_startup_playback_preview(&mut target));
        // The preview is only on screen until the restore settles.
        rt.block_on(async {
            let mut settled = std::pin::pin!(host.startup_restore_settled());
            assert!(tokio::time::timeout(Duration::from_millis(20), &mut settled).await.is_err());
            host.clear_session_restore();
            tokio::time::timeout(Duration::from_secs(5), settled).await.expect("settling wakes the waiter");
            host.startup_restore_settled().await;
        });
        rt.block_on(host.handle.shutdown());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
