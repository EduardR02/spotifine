use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::atomic::write_bytes_atomic;
use crate::types::{
    HistoryEntry as HistoryItem, HistoryPage, HistoryQuery, HistoryRow, HistorySort,
    Track as TrackRef,
};
use serde::{Deserialize, Serialize};

/// Append-only archive of finalized plays, one JSON line per row, oldest first.
const JOURNAL_FILE: &str = "listening_history.jsonl";
/// One-row sidecar for the in-progress play, replaced atomically per event.
const ACTIVE_FILE: &str = "listening_history_active.json";
/// In-memory and on-disk archive ceiling.
const MAX_HISTORY_ITEMS: usize = 50_000;
/// Slack above [`MAX_HISTORY_ITEMS`] before compacting via a full journal rewrite.
const COMPACT_SLACK: usize = 1_000;
/// Minimum heard time before a play qualifies (capped at half the track for <10s tracks;
/// completing a track always qualifies).
const QUALIFYING_MS: u64 = 5_000;
/// Lookback window for freshness-aware shuffle recency penalties (30 days).
pub(crate) const FRESHNESS_WINDOW_MS: i64 = 30 * 24 * 60 * 60 * 1_000;

/// Local listening lifecycle events forwarded from an external local playback
/// backend (Spotify Soloist) into the shared [`ListeningHistory`] archive.
#[derive(Clone, Debug, PartialEq)]
pub enum ExternalHistoryEvent {
    StartOrResume(TrackRef),
    Pause,
    Finalize { completed: bool },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PersistedActive {
    item: HistoryItem,
    duration_ms: u32,
}

#[derive(Serialize)]
struct PersistedActiveRef<'a> {
    item: &'a HistoryItem,
    duration_ms: u32,
}

struct ActivePlay {
    row: ArchivedRow,
    duration_ms: u32,
    playing_since: Option<Instant>,
}

impl ActivePlay {
    fn new(item: HistoryItem, duration_ms: u32, playing_since: Option<Instant>) -> Self {
        Self {
            row: ArchivedRow::new(item),
            duration_ms,
            playing_since,
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.row
            .item
            .row
            .ms_played
            .saturating_add(elapsed_ms(self.playing_since))
            .min(u64::from(self.duration_ms))
    }
}

/// Case-folded title and artists, populated lazily on the first filtered or
/// name-ordered query so chronological startup loads allocate nothing.
struct SearchKeys {
    title: Box<str>,
    /// Folded artist names joined by [`ARTIST_SEPARATOR`] so queries never span two artists.
    artists: Box<str>,
}

const ARTIST_SEPARATOR: char = '\u{1f}';

impl SearchKeys {
    fn of(item: &HistoryItem) -> Self {
        let mut artists = String::new();
        for (index, artist) in item.track.artist_names.iter().enumerate() {
            if index > 0 {
                artists.push(ARTIST_SEPARATOR);
            }
            artists.push_str(&artist.to_lowercase());
        }
        Self {
            title: item.track.name.to_lowercase().into_boxed_str(),
            artists: artists.into_boxed_str(),
        }
    }

    fn matches(&self, needle: &str) -> bool {
        needle.is_empty()
            || self.title.contains(needle)
            || self
                .artists
                .split(ARTIST_SEPARATOR)
                .any(|artist| artist.contains(needle))
    }
}

/// A history row paired with its lazily folded search keys.
struct ArchivedRow {
    item: HistoryItem,
    keys: Option<SearchKeys>,
}

impl ArchivedRow {
    fn new(item: HistoryItem) -> Self {
        Self { item, keys: None }
    }

    fn ensure_keys(&mut self) {
        if self.keys.is_none() {
            self.keys = Some(SearchKeys::of(&self.item));
        }
    }
}

enum LoadState {
    Pending,
    Loading,
    Ready,
    /// Archive failed to load; store stays read-only to protect existing data.
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Active,
    Finalized(u32),
}

/// Cached filtered/ordered projection reused across consecutive page requests.
struct CachedOrdering {
    query: String,
    sort: HistorySort,
    mutation: u64,
    active_qualified: bool,
    slots: Vec<Slot>,
}

/// Durable, paged listening archive: append-only journal + one-row active sidecar.
/// Loaded once at startup and queried from memory; single-flight background writes
/// coalesce sidecar updates while preserving every appended row. Unreadable archives
/// fail closed (read-only).
pub struct ListeningHistory {
    root: PathBuf,
    core: Arc<Mutex<HistoryCore>>,
    load_done: Arc<Condvar>,
}

/// Thread-safe reader handle for off-loop history paging.
#[derive(Clone)]
pub struct HistoryReader {
    root: PathBuf,
    core: Arc<Mutex<HistoryCore>>,
    load_done: Arc<Condvar>,
}

struct HistoryCore {
    load_state: LoadState,
    finalized: VecDeque<ArchivedRow>,
    active: Option<ActivePlay>,
    /// Finalized rows not yet confirmed on disk; kept across failed writes for retry.
    pending: VecDeque<HistoryItem>,
    /// Incremented whenever the journal must be rewritten whole (trim/clear/torn tail).
    rewrite_requested: u64,
    rewrite_written: u64,
    requested_generation: u64,
    written_generation: u64,
    /// Parked on failure so the writer exits until the next playback event triggers a retry.
    attempted_generation: u64,
    worker_running: bool,
    mutation: u64,
    ordering: Option<CachedOrdering>,
}

impl HistoryCore {
    fn is_writable(&self) -> bool {
        if let LoadState::Failed(error) = &self.load_state {
            eprintln!("listening history mutation rejected: {error}");
            false
        } else {
            true
        }
    }

    fn ensure_writable(&self) -> Result<(), String> {
        match &self.load_state {
            LoadState::Failed(error) => Err(format!("listening history is read-only: {error}")),
            _ => Ok(()),
        }
    }

    fn accrue_active(&mut self) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.playing_since.is_none() {
            return;
        }
        active.row.item.row.ms_played = active.elapsed_ms();
        active.playing_since = None;
    }

    fn live_active(&self) -> Option<HistoryItem> {
        let active = self.active.as_ref()?;
        let mut item = active.row.item.clone();
        item.row.ms_played = active.elapsed_ms();
        Some(item)
    }

    fn active_qualified(&self) -> bool {
        self.active.as_ref().is_some_and(|active| {
            play_qualifies(
                active.elapsed_ms(),
                active.row.item.row.completed,
                active.duration_ms,
            )
        })
    }

    /// Retires the active play into the archive if it qualifies, or discards it.
    fn retire_active(&mut self, completed: bool) {
        self.accrue_active();
        let Some(mut active) = self.active.take() else {
            return;
        };
        if completed {
            active.row.item.row.completed = true;
            active.row.item.row.ms_played = u64::from(active.duration_ms);
        }
        let row = &active.row.item.row;
        if !play_qualifies(row.ms_played, row.completed, active.duration_ms) {
            return;
        }
        self.pending.push_back(active.row.item.clone());
        self.finalized.push_back(active.row);
        self.enforce_bound(COMPACT_SLACK);
        self.invalidate();
    }

    /// Trims from the front once `finalized` exceeds `MAX_HISTORY_ITEMS + slack`.
    fn enforce_bound(&mut self, slack: usize) {
        if trim_to_ceiling(&mut self.finalized, slack) {
            self.rewrite_requested = self.rewrite_requested.wrapping_add(1);
        }
    }

    fn invalidate(&mut self) {
        self.mutation = self.mutation.wrapping_add(1);
        self.ordering = None;
    }
}

fn trim_to_ceiling<T>(items: &mut VecDeque<T>, slack: usize) -> bool {
    if items.len() <= MAX_HISTORY_ITEMS + slack {
        return false;
    }
    while items.len() > MAX_HISTORY_ITEMS {
        items.pop_front();
    }
    true
}

fn play_qualifies(ms_played: u64, completed: bool, duration_ms: u32) -> bool {
    if completed {
        return true;
    }
    let duration = u64::from(duration_ms);
    let threshold = if duration == 0 {
        QUALIFYING_MS
    } else {
        QUALIFYING_MS.min(duration / 2)
    };
    ms_played >= threshold
}

impl ListeningHistory {
    /// Creates a store whose archive loads asynchronously on [`Self::start_loading`]
    /// when inside a Tokio runtime, or synchronously outside one (sync unit tests).
    pub fn new_deferred(root: PathBuf) -> Self {
        if root.as_os_str().is_empty() {
            return Self::from_parts(root, VecDeque::new(), None, false, LoadState::Ready);
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            return Self::from_parts(root, VecDeque::new(), None, false, LoadState::Pending);
        }
        match load_archive(&root) {
            Ok(loaded) => Self::from_parts(
                root,
                loaded.finalized,
                loaded.active,
                loaded.needs_rewrite,
                LoadState::Ready,
            ),
            Err(error) => {
                eprintln!("listening history persistence disabled: {error}");
                Self::from_parts(root, VecDeque::new(), None, false, LoadState::Failed(error))
            }
        }
    }

    /// Kicks off the background `spawn_blocking` archive load if pending. Idempotent.
    pub fn start_loading(&self) {
        if self.root.as_os_str().is_empty() {
            return;
        }
        let should_start = {
            let mut core = lock_core(&self.core);
            if matches!(core.load_state, LoadState::Pending) {
                core.load_state = LoadState::Loading;
                true
            } else {
                false
            }
        };
        if !should_start {
            return;
        }
        let core = Arc::clone(&self.core);
        let load_done = Arc::clone(&self.load_done);
        let root = self.root.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(move || finish_async_load(core, load_done, root));
            }
            Err(_) => finish_async_load(core, load_done, root),
        }
    }

    fn from_parts(
        root: PathBuf,
        finalized: VecDeque<ArchivedRow>,
        active: Option<ActivePlay>,
        needs_rewrite: bool,
        load_state: LoadState,
    ) -> Self {
        let store = Self {
            root,
            core: Arc::new(Mutex::new(HistoryCore {
                load_state,
                finalized,
                active,
                pending: VecDeque::new(),
                rewrite_requested: u64::from(needs_rewrite),
                rewrite_written: 0,
                requested_generation: 0,
                written_generation: 0,
                attempted_generation: 0,
                worker_running: false,
                mutation: 0,
                ordering: None,
            })),
            load_done: Arc::new(Condvar::new()),
        };
        if needs_rewrite {
            store.persist();
        }
        store
    }

    /// Begins a logical play after `Playing`, retiring any prior active play first.
    pub fn start(&mut self, track: &TrackRef) {
        if self.root.as_os_str().is_empty() {
            return;
        }
        {
            let mut core = lock_core(&self.core);
            if !core.is_writable() {
                return;
            }
            core.retire_active(false);
            core.active = Some(ActivePlay::new(
                HistoryItem {
                    row: HistoryRow {
                        track_id: track.id.clone(),
                        started_at: now_millis(),
                        ms_played: 0,
                        completed: false,
                        context: compact_context(&track.context),
                    },
                    track: sanitize_track(track),
                },
                track.duration_ms,
                Some(Instant::now()),
            ));
        }
        self.persist();
    }

    pub fn resume(&mut self) {
        {
            let mut core = lock_core(&self.core);
            let Some(active) = core.active.as_mut() else {
                return;
            };
            if active.playing_since.is_some() {
                return;
            }
            active.playing_since = Some(Instant::now());
        }
        self.persist();
    }

    pub fn start_or_resume(&mut self, track: &TrackRef) {
        let same_track = lock_core(&self.core)
            .active
            .as_ref()
            .is_some_and(|active| active.row.item.row.track_id == track.id);
        if same_track {
            self.resume();
        } else {
            self.start(track);
        }
    }

    pub fn pause(&mut self) {
        let has_active = {
            let mut core = lock_core(&self.core);
            if !core.is_writable() {
                return;
            }
            core.accrue_active();
            core.active.is_some()
        };
        if has_active {
            self.persist();
        }
    }

    pub fn finalize(&mut self, completed: bool) -> bool {
        {
            let mut core = lock_core(&self.core);
            if !core.is_writable() {
                return false;
            }
            if core.active.is_none() {
                return true;
            }
            core.retire_active(completed);
        }
        self.persist();
        true
    }

    /// Test seam: credit the active play with enough heard time to qualify.
    #[cfg(test)]
    pub fn pretend_listened(&mut self) {
        {
            let mut core = lock_core(&self.core);
            if let Some(active) = core.active.as_mut() {
                let row = &mut active.row.item.row;
                row.ms_played = row.ms_played.max(QUALIFYING_MS);
            }
        }
        self.persist();
    }

    /// Test seam: record a finalized play at a specific timestamp without disk I/O.
    #[cfg(test)]
    pub(crate) fn insert_played_at(&mut self, track: &TrackRef, started_at: i64) {
        let mut core = lock_core(&self.core);
        core.finalized.push_back(ArchivedRow::new(HistoryItem {
            row: HistoryRow {
                track_id: track.id.clone(),
                started_at,
                ms_played: u64::from(track.duration_ms),
                completed: true,
                context: compact_context(&track.context),
            },
            track: sanitize_track(track),
        }));
        core.invalidate();
    }

    /// Returns the most recent `started_at` (ms since epoch) for each track played
    /// within the last 30 days relative to `now_ms`, reading solely from the in-memory
    /// archive (no disk I/O).
    pub(crate) fn recent_play_timestamps(&self, now_ms: i64) -> HashMap<String, i64> {
        let cutoff = now_ms.saturating_sub(FRESHNESS_WINDOW_MS);
        let core = lock_core(&self.core);
        if matches!(core.load_state, LoadState::Failed(_)) {
            return HashMap::new();
        }
        let mut recent: HashMap<String, i64> = HashMap::new();
        if let Some(active) = core.active.as_ref() {
            let row = &active.row.item.row;
            if !row.track_id.is_empty() && row.started_at >= cutoff {
                recent.insert(row.track_id.clone(), row.started_at);
            }
        }
        for entry in core.finalized.iter().rev() {
            let row = &entry.item.row;
            if row.started_at < cutoff {
                continue;
            }
            if row.track_id.is_empty() {
                continue;
            }
            if let Some(ts) = recent.get_mut(&row.track_id) {
                *ts = (*ts).max(row.started_at);
            } else {
                recent.insert(row.track_id.clone(), row.started_at);
            }
        }
        recent
    }

    pub fn reader(&self) -> HistoryReader {
        HistoryReader {
            root: self.root.clone(),
            core: Arc::clone(&self.core),
            load_done: Arc::clone(&self.load_done),
        }
    }

    pub fn clear(&mut self) -> Result<(), String> {
        ensure_loaded(&self.root, &self.core, &self.load_done);
        {
            let mut core = lock_core(&self.core);
            core.ensure_writable()?;
            if self.root.as_os_str().is_empty() {
                return Ok(());
            }
            core.finalized.clear();
            core.pending.clear();
            core.active = None;
            core.rewrite_requested = core.rewrite_requested.wrapping_add(1);
            core.invalidate();
        }
        self.persist();
        Ok(())
    }

    /// Schedules the single-flight writer on Tokio's blocking pool (or inline outside Tokio).
    fn persist(&self) {
        if self.root.as_os_str().is_empty() {
            return;
        }
        let start_worker = {
            let mut core = lock_core(&self.core);
            match &core.load_state {
                LoadState::Failed(_) => return,
                LoadState::Pending | LoadState::Loading => {
                    core.requested_generation = core.requested_generation.wrapping_add(1).max(1);
                    return;
                }
                LoadState::Ready => {}
            }
            core.requested_generation = core.requested_generation.wrapping_add(1).max(1);
            let start_worker = !core.worker_running;
            core.worker_running = true;
            start_worker
        };
        if start_worker {
            let core = Arc::clone(&self.core);
            let root = self.root.clone();
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn_blocking(move || drain_persistence(core, root));
                }
                Err(_) => drain_persistence(core, root),
            }
        }
    }
}

impl HistoryReader {
    /// Returns one filtered, ordered page; waits if startup load is still in flight.
    pub fn page(&self, request: &HistoryQuery) -> Result<HistoryPage, String> {
        ensure_loaded(&self.root, &self.core, &self.load_done);
        let mut core = lock_core(&self.core);
        core.ensure_writable()?;

        let active_qualified = core.active_qualified();
        let recorded = core.finalized.len() + usize::from(active_qualified);
        let needle = request.query.trim().to_lowercase();

        let (total, slots): (usize, Vec<Slot>) = if needle.is_empty()
            && matches!(request.sort, HistorySort::Recent | HistorySort::Oldest)
        {
            let end = request.offset.saturating_add(request.limit).min(recorded);
            let range = request.offset.min(end)..end;
            (
                recorded,
                range
                    .map(|index| {
                        chronological_slot(index, core.finalized.len(), active_qualified, request.sort)
                    })
                    .collect(),
            )
        } else {
            ensure_ordering(&mut core, &needle, request.sort, active_qualified);
            let cached = core.ordering.as_ref().expect("ordering built above");
            let total = cached.slots.len();
            let end = request.offset.saturating_add(request.limit).min(total);
            let range = request.offset.min(end)..end;
            (total, cached.slots[range].to_vec())
        };

        let live_active = core.live_active();
        let entries = slots
            .iter()
            .filter_map(|slot| match slot {
                Slot::Active => live_active.clone(),
                Slot::Finalized(index) => {
                    core.finalized.get(*index as usize).map(|row| row.item.clone())
                }
            })
            .collect::<Vec<_>>();
        let next = request.offset.saturating_add(entries.len());
        Ok(HistoryPage {
            entries,
            total,
            recorded,
            offset: request.offset,
            next_offset: (next < total).then_some(next),
        })
    }
}

fn chronological_slot(
    index: usize,
    finalized_len: usize,
    active_qualified: bool,
    sort: HistorySort,
) -> Slot {
    match sort {
        HistorySort::Oldest => {
            if index < finalized_len {
                Slot::Finalized(index as u32)
            } else {
                Slot::Active
            }
        }
        _ => {
            if active_qualified {
                if index == 0 {
                    Slot::Active
                } else {
                    Slot::Finalized((finalized_len - index) as u32)
                }
            } else {
                Slot::Finalized((finalized_len - 1 - index) as u32)
            }
        }
    }
}

fn ensure_ordering(
    core: &mut HistoryCore,
    needle: &str,
    sort: HistorySort,
    active_qualified: bool,
) {
    let fresh = core.ordering.as_ref().is_some_and(|cached| {
        cached.mutation == core.mutation
            && cached.sort == sort
            && cached.query == needle
            && cached.active_qualified == active_qualified
    });
    if fresh {
        return;
    }

    if let Some(active) = core.active.as_mut() {
        active.row.ensure_keys();
    }
    for row in &mut core.finalized {
        row.ensure_keys();
    }

    let slots = {
        let core = &*core;
        let active = core
            .active
            .as_ref()
            .filter(|_| active_qualified)
            .map(|active| {
                (
                    Slot::Active,
                    active.row.keys.as_ref().expect("active keys populated above"),
                    active.row.item.row.started_at,
                )
            });
        let rows = core.finalized.iter().enumerate().map(|(index, row)| {
            (
                Slot::Finalized(index as u32),
                row.keys.as_ref().expect("row keys populated above"),
                row.item.row.started_at,
            )
        });
        let matching = active
            .into_iter()
            .chain(rows)
            .filter(|(_, keys, _)| keys.matches(needle));
        match sort {
            HistorySort::Recent | HistorySort::Oldest => {
                let mut slots: Vec<Slot> = matching.map(|(slot, ..)| slot).collect();
                let active_first = slots.first() == Some(&Slot::Active);
                if sort == HistorySort::Recent {
                    slots[usize::from(active_first)..].reverse();
                } else if active_first {
                    slots.rotate_left(1);
                }
                slots
            }
            HistorySort::Title | HistorySort::Artist => {
                let mut keyed: Vec<_> = matching.collect();
                keyed.sort_by(|(_, left, left_started), (_, right, right_started)| {
                    let primary = if sort == HistorySort::Artist {
                        left.artists.cmp(&right.artists)
                    } else {
                        std::cmp::Ordering::Equal
                    };
                    primary
                        .then_with(|| left.title.cmp(&right.title))
                        .then_with(|| right_started.cmp(left_started))
                });
                keyed.into_iter().map(|(slot, ..)| slot).collect()
            }
        }
    };

    core.ordering = Some(CachedOrdering {
        query: needle.to_owned(),
        sort,
        mutation: core.mutation,
        active_qualified,
        slots,
    });
}

fn ensure_loaded(root: &Path, core: &Arc<Mutex<HistoryCore>>, load_done: &Arc<Condvar>) {
    let run_inline = {
        let mut guard = lock_core(core);
        match guard.load_state {
            LoadState::Ready | LoadState::Failed(_) => return,
            LoadState::Pending => {
                guard.load_state = LoadState::Loading;
                true
            }
            LoadState::Loading => {
                let _guard = load_done
                    .wait_while(guard, |c| matches!(c.load_state, LoadState::Loading))
                    .unwrap_or_else(PoisonError::into_inner);
                return;
            }
        }
    };
    if run_inline {
        finish_async_load(Arc::clone(core), Arc::clone(load_done), root.to_path_buf());
    }
}

fn finish_async_load(core: Arc<Mutex<HistoryCore>>, load_done: Arc<Condvar>, root: PathBuf) {
    let loaded = load_archive(&root);
    let drain_now = {
        let mut guard = lock_core(&core);
        match loaded {
            Ok(mut loaded) => {
                let buffered_finalized = std::mem::take(&mut guard.finalized);
                let buffered_active = guard.active.take();
                let buffered_pending = std::mem::take(&mut guard.pending);

                let mut merged_pending = VecDeque::new();
                if buffered_active.is_some() || !buffered_finalized.is_empty() {
                    if let Some(recovered) = loaded.active.take() {
                        let row = &recovered.row.item.row;
                        if play_qualifies(row.ms_played, row.completed, recovered.duration_ms) {
                            merged_pending.push_back(recovered.row.item.clone());
                            loaded.finalized.push_back(recovered.row);
                        }
                    }
                    guard.active = buffered_active;
                } else {
                    guard.active = loaded.active;
                }

                loaded.finalized.extend(buffered_finalized);
                guard.finalized = loaded.finalized;
                merged_pending.extend(buffered_pending);
                guard.pending = merged_pending;

                if loaded.needs_rewrite {
                    guard.rewrite_requested = guard.rewrite_requested.wrapping_add(1);
                    guard.requested_generation = guard.requested_generation.wrapping_add(1).max(1);
                }
                guard.enforce_bound(COMPACT_SLACK);
                guard.invalidate();
                guard.load_state = LoadState::Ready;

                let needs_drain = guard.requested_generation > guard.attempted_generation
                    && !guard.worker_running;
                if needs_drain {
                    guard.worker_running = true;
                }
                needs_drain
            }
            Err(error) => {
                eprintln!("listening history persistence disabled: {error}");
                guard.finalized.clear();
                guard.active = None;
                guard.pending.clear();
                guard.invalidate();
                guard.load_state = LoadState::Failed(error);
                false
            }
        }
    };
    load_done.notify_all();
    if drain_now {
        drain_persistence(core, root);
    }
}

fn lock_core(core: &Mutex<HistoryCore>) -> MutexGuard<'_, HistoryCore> {
    core.lock().unwrap_or_else(PoisonError::into_inner)
}

struct WriteTask {
    journal: Option<JournalWrite>,
    covered: usize,
    rewrite: Option<u64>,
    active: Option<Vec<u8>>,
}

enum JournalWrite {
    Append(Vec<u8>),
    Rewrite(Vec<u8>),
}

/// Drains persistence generations off-loop. Writes the journal before the sidecar
/// so a crash between them duplicates (deduplicated on load) rather than loses a play.
fn drain_persistence(core: Arc<Mutex<HistoryCore>>, root: PathBuf) {
    let journal_path = root.join(JOURNAL_FILE);
    let active_path = root.join(ACTIVE_FILE);
    loop {
        let (target, task) = {
            let mut core = lock_core(&core);
            if core.requested_generation <= core.attempted_generation {
                core.worker_running = false;
                return;
            }
            core.attempted_generation = core.requested_generation;
            (core.requested_generation, serialize_task(&core))
        };

        let Ok(task) = task.map_err(|error: String| {
            eprintln!("could not persist listening history: {error}");
        }) else {
            continue;
        };

        match apply_task(&journal_path, &active_path, &task) {
            Ok(()) => {
                let mut core = lock_core(&core);
                core.written_generation = target;
                for _ in 0..task.covered {
                    core.pending.pop_front();
                }
                if let Some(rewrite) = task.rewrite {
                    core.rewrite_written = rewrite;
                }
            }
            Err(error) => eprintln!("could not persist listening history: {error}"),
        }
    }
}

fn serialize_task(core: &HistoryCore) -> Result<WriteTask, String> {
    let (journal, rewrite) = if core.rewrite_requested != core.rewrite_written {
        let mut bytes = Vec::new();
        for row in &core.finalized {
            write_line(&mut bytes, &row.item)?;
        }
        (
            Some(JournalWrite::Rewrite(bytes)),
            Some(core.rewrite_requested),
        )
    } else if core.pending.is_empty() {
        (None, None)
    } else {
        let mut bytes = Vec::new();
        for item in &core.pending {
            write_line(&mut bytes, item)?;
        }
        (Some(JournalWrite::Append(bytes)), None)
    };
    let covered = if journal.is_some() {
        core.pending.len()
    } else {
        0
    };

    let active = core
        .active
        .as_ref()
        .map(|active| {
            serde_json::to_vec(&PersistedActiveRef {
                item: &active.row.item,
                duration_ms: active.duration_ms,
            })
            .map_err(|error| format!("could not serialize the in-progress play: {error}"))
        })
        .transpose()?;
    Ok(WriteTask {
        journal,
        covered,
        rewrite,
        active,
    })
}

/// Flat shadow of `HistoryItem` on read: avoids `#[serde(flatten)]`'s intermediate
/// `serde::Content` allocations across 50k rows (unknown fields like old `"format"` are ignored).
#[derive(Deserialize)]
struct FlatJournalLine {
    #[serde(default)]
    track_id: String,
    #[serde(default)]
    started_at: i64,
    #[serde(default)]
    ms_played: u64,
    #[serde(default)]
    completed: bool,
    #[serde(default)]
    context: String,
    #[serde(default)]
    track: TrackRef,
}

impl FlatJournalLine {
    fn into_item(self) -> HistoryItem {
        HistoryItem {
            row: HistoryRow {
                track_id: self.track_id,
                started_at: self.started_at,
                ms_played: self.ms_played,
                completed: self.completed,
                context: self.context,
            },
            track: self.track,
        }
    }
}

/// Flat shadow of `HistoryItem` on write (zero `#[serde(flatten)]`).
#[derive(Serialize)]
struct FlatJournalRow<'a> {
    track_id: &'a str,
    started_at: i64,
    ms_played: u64,
    completed: bool,
    context: &'a str,
    track: &'a TrackRef,
}

fn write_line(bytes: &mut Vec<u8>, item: &HistoryItem) -> Result<(), String> {
    let line = FlatJournalRow {
        track_id: &item.row.track_id,
        started_at: item.row.started_at,
        ms_played: item.row.ms_played,
        completed: item.row.completed,
        context: &item.row.context,
        track: &item.track,
    };
    serde_json::to_writer(&mut *bytes, &line)
        .map_err(|error| format!("could not serialize a history row: {error}"))?;
    bytes.push(b'\n');
    Ok(())
}

fn apply_task(journal_path: &Path, active_path: &Path, task: &WriteTask) -> Result<(), String> {
    if let Some(parent) = journal_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    match &task.journal {
        Some(JournalWrite::Append(bytes)) => append_journal(journal_path, bytes)?,
        Some(JournalWrite::Rewrite(bytes)) => write_bytes_atomic(journal_path, bytes, true)
            .map_err(|error| format!("could not write {}: {error}", journal_path.display()))?,
        None => {}
    }
    match &task.active {
        Some(bytes) => write_bytes_atomic(active_path, bytes, true)
            .map_err(|error| format!("could not write {}: {error}", active_path.display())),
        None => match fs::remove_file(active_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "could not remove {}: {error}",
                active_path.display()
            )),
        },
    }
}

fn append_journal(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

struct LoadedArchive {
    finalized: VecDeque<ArchivedRow>,
    active: Option<ActivePlay>,
    needs_rewrite: bool,
}

fn load_archive(root: &Path) -> Result<LoadedArchive, String> {
    let journal_path = root.join(JOURNAL_FILE);
    let (mut finalized, mut needs_rewrite) = match fs::read(&journal_path) {
        Ok(bytes) => parse_journal(&journal_path, &bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (VecDeque::new(), false),
        Err(error) => {
            return Err(format!(
                "could not read {}: {error}",
                journal_path.display()
            ));
        }
    };

    let active = read_active_sidecar(&root.join(ACTIVE_FILE), &finalized)?;
    needs_rewrite |= trim_to_ceiling(&mut finalized, 0);

    Ok(LoadedArchive {
        finalized: finalized.into_iter().map(ArchivedRow::new).collect(),
        active,
        needs_rewrite,
    })
}

fn read_active_sidecar(
    path: &Path,
    finalized: &VecDeque<HistoryItem>,
) -> Result<Option<ActivePlay>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    let persisted: PersistedActive = serde_json::from_slice(&bytes)
        .map_err(|error| format!("could not parse {}: {error}", path.display()))?;
    validate_item(&persisted.item)?;
    let duplicated = finalized.back().is_some_and(|last| {
        last.row.track_id == persisted.item.row.track_id
            && last.row.started_at == persisted.item.row.started_at
    });
    Ok((!duplicated).then(|| ActivePlay::new(persisted.item, persisted.duration_ms, None)))
}

/// Parses the journal in a single pass, tolerating only a torn final line (crash mid-append).
/// Any earlier parse or validation error fails closed so corruption is never overwritten.
fn parse_journal(path: &Path, bytes: &[u8]) -> Result<(VecDeque<HistoryItem>, bool), String> {
    let lines: Vec<&[u8]> = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        .collect();
    let mut finalized = VecDeque::with_capacity(lines.len());
    let mut torn_tail = false;
    for (index, line) in lines.iter().enumerate() {
        match serde_json::from_slice::<FlatJournalLine>(line).map(FlatJournalLine::into_item) {
            Ok(item) => {
                validate_item(&item)?;
                finalized.push_back(item);
            }
            Err(_) if index + 1 == lines.len() => torn_tail = true,
            Err(error) => {
                return Err(format!(
                    "could not parse line {} of {}: {error}",
                    index + 1,
                    path.display()
                ));
            }
        }
    }
    Ok((finalized, torn_tail))
}

fn validate_item(item: &HistoryItem) -> Result<(), String> {
    if item.row.track_id.is_empty() {
        return Err("invalid listening history: empty track id".to_owned());
    }
    let track = &item.track;
    if track.id != item.row.track_id {
        return Err("invalid listening history: row and track ids differ".to_owned());
    }
    if track.play_count.is_some()
        || track.added_at.is_some()
        || track.unavailable
        || track.unavailable_reason.is_some()
        || track.cached
        || !track.context.is_empty()
        || track.effective_edit.is_some()
    {
        return Err("invalid listening history: track contains volatile playback data".to_owned());
    }
    Ok(())
}

/// Retains identity and display metadata only so replay never revives stale queue state.
fn sanitize_track(track: &TrackRef) -> TrackRef {
    let mut track = track.clone();
    track.play_count = None;
    track.added_at = None;
    track.unavailable = false;
    track.unavailable_reason = None;
    track.cached = false;
    track.context.clear();
    track.effective_edit = None;
    track
}

fn compact_context(context: &str) -> String {
    let context = context.trim();
    if context.len() <= 128 {
        return context.to_owned();
    }
    context.chars().take(128).collect()
}

pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn elapsed_ms(since: Option<Instant>) -> u64 {
    since
        .and_then(|since| u64::try_from(since.elapsed().as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{TimeRange, TrackEdit};
    use std::time::Duration;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let ordinal = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Self(std::env::temp_dir().join(format!(
                "renderer-history-test-{}-{}-{ordinal}",
                std::process::id(),
                now_millis()
            )))
        }

        fn path(&self) -> PathBuf {
            self.0.clone()
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open_history(root: PathBuf) -> ListeningHistory {
        let history = ListeningHistory::new_deferred(root);
        ensure_loaded(&history.root, &history.core, &history.load_done);
        history
    }

    fn track(id: &str) -> TrackRef {
        TrackRef {
            id: id.to_owned(),
            uri: format!("spotify:track:{id}"),
            name: format!("Track {id}"),
            artist_names: vec!["Artist".to_owned()],
            duration_ms: 180_000,
            play_count: Some(42),
            added_at: Some(123),
            unavailable: true,
            unavailable_reason: Some("country".to_owned()),
            cached: true,
            context: " playlist:source ".to_owned(),
            effective_edit: Some(TrackEdit {
                cuts: vec![TimeRange {
                    start_ms: 1,
                    end_ms: 2,
                }],
                loop_range: None,
            }),
            ..TrackRef::default()
        }
    }

    fn everything(history: &ListeningHistory) -> Vec<HistoryItem> {
        history
            .reader()
            .page(&HistoryQuery {
                limit: usize::MAX,
                ..HistoryQuery::default()
            })
            .unwrap()
            .entries
    }

    fn credit_active(history: &ListeningHistory, ms: u64) {
        let mut core = lock_core(&history.core);
        let active = core.active.as_mut().expect("start installs an active play");
        active.playing_since = None;
        active.row.item.row.ms_played = ms;
    }

    fn record(history: &mut ListeningHistory, id: &str) {
        history.start(&track(id));
        credit_active(history, QUALIFYING_MS);
        history.finalize(false);
    }

    fn push_row(core: &mut HistoryCore, id: &str, title: &str, artists: &[&str], started_at: i64) {
        let mut t = track(id);
        t.name = title.to_owned();
        t.artist_names = artists.iter().map(|s| (*s).to_owned()).collect();
        core.finalized.push_back(ArchivedRow::new(HistoryItem {
            row: HistoryRow {
                track_id: id.to_owned(),
                started_at,
                ..HistoryRow::default()
            },
            track: sanitize_track(&t),
        }));
    }

    #[test]
    fn play_qualification_and_active_visibility() {
        for (ms, completed, dur, expected) in [
            (4_999, false, 180_000, false),
            (5_000, false, 180_000, true),
            (10_000, false, 180_000, true),
            (4_999, false, 45_000, false),
            (5_000, false, 45_000, true),
            (4_999, false, 20_000, false),
            (4_499, false, 9_000, false),
            (4_500, false, 9_000, true),
            (1, true, 9_000, true),
            (4_999, false, 0, false),
            (5_000, false, 0, true),
        ] {
            assert_eq!(play_qualifies(ms, completed, dur), expected);
        }

        let dir = TempDir::new();
        let mut history = open_history(dir.path());
        for id in ["spam-1", "spam-2", "spam-3"] {
            history.start(&track(id));
        }
        history.finalize(false);
        assert!(everything(&history).is_empty());

        history.start(&track("heard-briefly"));
        assert_eq!(history.reader().page(&HistoryQuery::default()).unwrap().recorded, 0);
        credit_active(&history, 10_000);
        let page = history.reader().page(&HistoryQuery::default()).unwrap();
        assert_eq!(page.recorded, 1);
        assert_eq!(page.entries[0].row.track_id, "heard-briefly");
        history.finalize(false);
        let page = history.reader().page(&HistoryQuery::default()).unwrap();
        assert_eq!(page.recorded, 1);
        assert_eq!(page.entries[0].row.track_id, "heard-briefly");

        record(&mut history, "listened");
        let items = everything(&history);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].row.track_id, "listened");
        assert_eq!(items[1].row.track_id, "heard-briefly");
        assert_eq!(everything(&open_history(dir.path())).len(), 2);
    }

    #[test]
    fn paging_chronological_sorts_and_filters() {
        let dir = TempDir::new();
        let history = open_history(dir.path());
        for index in 0..250 {
            let id = format!("track-{index:03}");
            push_row(&mut lock_core(&history.core), &id, &id, &["Artist"], index);
        }

        let reader = history.reader();
        let page = |offset: usize, limit: usize, sort: HistorySort| {
            reader
                .page(&HistoryQuery {
                    offset,
                    limit,
                    sort,
                    ..HistoryQuery::default()
                })
                .unwrap()
        };

        let first = page(0, 50, HistorySort::Recent);
        assert_eq!((first.entries.len(), first.total, first.recorded), (50, 250, 250));
        assert_eq!(first.entries[0].row.track_id, "track-249");
        assert_eq!(first.next_offset, Some(50));

        let middle = page(100, 50, HistorySort::Recent);
        assert_eq!((middle.entries.len(), middle.next_offset), (50, Some(150)));
        assert_eq!(middle.entries[0].row.track_id, "track-149");

        let last = page(200, 50, HistorySort::Recent);
        assert_eq!((last.entries.len(), last.next_offset), (50, None));
        assert_eq!(last.entries.last().unwrap().row.track_id, "track-000");

        let past = page(250, 50, HistorySort::Recent);
        assert!(past.entries.is_empty());
        assert_eq!((past.total, past.next_offset), (250, None));

        let oldest = page(0, 3, HistorySort::Oldest);
        assert_eq!(oldest.entries[0].row.track_id, "track-000");
        assert_eq!(oldest.entries[2].row.track_id, "track-002");
        assert_eq!(oldest.next_offset, Some(3));
    }

    #[test]
    fn filter_name_orders_and_artist_folding() {
        let dir = TempDir::new();
        let mut history = open_history(dir.path());
        for id in ["beta", "alpha", "gamma", "alpaca"] {
            record(&mut history, id);
        }
        let filtered = history
            .reader()
            .page(&HistoryQuery {
                query: "  ALP  ".trim().to_owned(),
                ..HistoryQuery::default()
            })
            .unwrap();
        assert_eq!((filtered.total, filtered.recorded), (2, 4));
        let by_title: Vec<String> = history
            .reader()
            .page(&HistoryQuery {
                sort: HistorySort::Title,
                ..HistoryQuery::default()
            })
            .unwrap()
            .entries
            .into_iter()
            .map(|item| item.row.track_id)
            .collect();
        assert_eq!(by_title, ["alpaca", "alpha", "beta", "gamma"]);

        let mem = open_history(PathBuf::new());
        {
            let mut core = lock_core(&mem.core);
            push_row(&mut core, "same-old", "Same", &["Beta Band"], 1);
            push_row(&mut core, "same-new", "SAME", &["beta band"], 2);
            push_row(&mut core, "zzz", "zzz", &["Alpha"], 3);
            push_row(&mut core, "aaa", "aaa", &["Beta Band"], 4);
            push_row(&mut core, "duet", "Duet", &["Alpha", "Beta Band"], 5);
        }
        let reader = mem.reader();
        let artist_ids: Vec<String> = reader
            .page(&HistoryQuery {
                limit: usize::MAX,
                sort: HistorySort::Artist,
                ..HistoryQuery::default()
            })
            .unwrap()
            .entries
            .into_iter()
            .map(|item| item.row.track_id)
            .collect();
        assert_eq!(artist_ids, ["zzz", "duet", "aaa", "same-new", "same-old"]);

        let total = |q: &str| {
            reader
                .page(&HistoryQuery {
                    query: q.to_owned(),
                    ..HistoryQuery::default()
                })
                .unwrap()
                .total
        };
        assert_eq!(total("DUET"), 1);
        assert_eq!(total("band"), 4);
        assert_eq!(total("alpha"), 2);
        assert_eq!(total("alphabeta"), 0);
        assert_eq!(total("alpha, beta"), 0, "a match never spans two artists");
    }

    #[test]
    fn persistence_restart_resume_append_sanitization_and_clear() {
        let dir = TempDir::new();
        let mut history = open_history(dir.path());
        history.start(&track("finalized"));
        assert!(history.finalize(true));
        let after_one = fs::read(dir.join(JOURNAL_FILE)).unwrap();

        record(&mut history, "sanitized");
        let after_two = fs::read(dir.join(JOURNAL_FILE)).unwrap();
        assert!(after_two.starts_with(&after_one), "second play extends journal");
        assert_eq!(after_two.iter().filter(|b| **b == b'\n').count(), 2);

        history.start(&track("active"));
        history.pause();

        let mut recovered = open_history(dir.path());
        let items = everything(&recovered);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].row.track_id, "finalized");
        assert!(items[1].row.completed);
        let san = &items[0];
        assert_eq!(san.row.context, "playlist:source");
        assert_eq!(san.track.name, "Track sanitized");
        assert!(san.track.play_count.is_none());
        assert!(san.track.added_at.is_none());
        assert!(!san.track.unavailable);
        assert!(san.track.unavailable_reason.is_none());
        assert!(!san.track.cached);
        assert!(san.track.context.is_empty());
        assert!(san.track.effective_edit.is_none());
        assert!(lock_core(&recovered.core).active.is_some());

        // Resume rewrites the active sidecar if it was removed.
        fs::remove_file(dir.join(ACTIVE_FILE)).unwrap();
        recovered.resume();
        assert!(lock_core(&open_history(dir.path()).core).active.is_some());

        // Clear empties both files.
        recovered.clear().unwrap();
        let cleared = open_history(dir.path());
        assert!(everything(&cleared).is_empty());
        assert!(lock_core(&cleared.core).active.is_none());
        assert!(fs::read(dir.join(JOURNAL_FILE)).unwrap().is_empty());
    }

    #[test]
    fn recovery_dedups_sidecar_tolerates_torn_tail_and_protects_corrupt_journal() {
        let dir = TempDir::new();
        let mut history = open_history(dir.path());
        record(&mut history, "kept");
        record(&mut history, "also-kept");

        // Crash between journal append and sidecar removal must not duplicate.
        let last = everything(&history)[0].clone();
        fs::write(
            dir.join(ACTIVE_FILE),
            serde_json::to_vec(&PersistedActive {
                item: last,
                duration_ms: 180_000,
            })
            .unwrap(),
        )
        .unwrap();
        let deduped = open_history(dir.path());
        assert_eq!(everything(&deduped).len(), 2);
        assert!(lock_core(&deduped.core).active.is_none());

        // Existing lines carrying the old `"format"` tag and a torn final line load cleanly.
        let path = dir.join(JOURNAL_FILE);
        let mut bytes = fs::read(&path).unwrap();
        let mut tagged = serde_json::to_value(&everything(&deduped)[0]).unwrap();
        tagged["format"] = serde_json::json!("listening-history/1");
        bytes.extend_from_slice(&serde_json::to_vec(&tagged).unwrap());
        bytes.push(b'\n');
        bytes.extend_from_slice(br#"{"track_id":"torn","start"#);
        fs::write(&path, &bytes).unwrap();
        assert_eq!(everything(&open_history(dir.path())).len(), 3);

        // Mid-file corruption puts the store into read-only mode without overwriting.
        let mut lines: Vec<String> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        lines.insert(0, "{not json".to_owned());
        fs::write(&path, lines.join("\n")).unwrap();

        let mut broken = open_history(dir.path());
        assert!(broken.reader().page(&HistoryQuery::default()).unwrap_err().contains("read-only"));
        broken.start(&track("new"));
        assert!(!broken.finalize(true));
        assert!(broken.clear().unwrap_err().contains("read-only"));
        assert!(fs::read_to_string(&path).unwrap().starts_with("{not json"));
    }

    #[test]
    fn archive_trims_in_batches_past_ceiling() {
        let dir = TempDir::new();
        let history = open_history(dir.path());
        {
            let mut core = lock_core(&history.core);
            for index in 0..MAX_HISTORY_ITEMS + COMPACT_SLACK {
                let id = format!("track-{index}");
                push_row(&mut core, &id, &format!("Track {id}"), &["Artist"], index as i64);
            }
            core.enforce_bound(COMPACT_SLACK);
            assert_eq!(core.finalized.len(), MAX_HISTORY_ITEMS + COMPACT_SLACK);
            assert_eq!(core.rewrite_requested, core.rewrite_written);

            push_row(&mut core, "overflow", "Track overflow", &["Artist"], 0);
            core.enforce_bound(COMPACT_SLACK);
        }
        let core = lock_core(&history.core);
        assert_eq!(core.finalized.len(), MAX_HISTORY_ITEMS);
        assert_eq!(core.finalized.front().unwrap().item.row.track_id, "track-1001");
        assert_ne!(core.rewrite_requested, core.rewrite_written);
    }

    #[tokio::test]
    async fn background_writer_keeps_every_appended_row() {
        let dir = TempDir::new();
        let mut history = open_history(dir.path());
        record(&mut history, "first");
        record(&mut history, "second");
        history.start(&track("third"));
        history.pause();

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let caught_up = {
                    let core = lock_core(&history.core);
                    !core.worker_running
                        && core.written_generation == core.requested_generation
                        && core.pending.is_empty()
                };
                if caught_up {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("single-flight writer must drain every queued generation");

        let recovered = open_history(dir.path());
        let items = everything(&recovered);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].row.track_id, "second");
        assert_eq!(items[1].row.track_id, "first");
        assert_eq!(
            lock_core(&recovered.core)
                .active
                .as_ref()
                .map(|a| a.row.item.row.track_id.clone()),
            Some("third".to_owned())
        );
    }

    #[test]
    fn recent_play_timestamps_returns_latest_within_30_days_from_memory() {
        let dir = TempDir::new();
        let mut history = open_history(dir.path());
        let now = 10_000_000_000_i64;
        let hour = 3_600_000_i64;
        let day = 24 * hour;

        history.insert_played_at(&track("too-old"), now - 31 * day);
        history.insert_played_at(&track("repeated"), now - 10 * day);
        history.insert_played_at(&track("repeated"), now - 2 * hour);
        history.insert_played_at(&track("borderline"), now - 30 * day);
        history.start(&track("active-now"));

        let recent = history.recent_play_timestamps(now);
        assert!(!recent.contains_key("too-old"), "older than 30 days is excluded");
        assert_eq!(recent.get("repeated"), Some(&(now - 2 * hour)), "latest timestamp wins");
        assert_eq!(recent.get("borderline"), Some(&(now - 30 * day)), "exact 30-day boundary included");
        assert!(recent.contains_key("active-now"), "in-progress play is included");
    }
}
