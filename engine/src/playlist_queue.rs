use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

use crate::customization::EditTimeline;
use crate::types::{RepeatMode, Track};

const MAX_SAVED_PLAYLISTS: usize = 10;

#[derive(Clone)]
enum CheckpointEntry {
    Unloaded { id: String },
    Loaded { run: Arc<PlaylistRun>, on_disk: bool },
}

impl CheckpointEntry {
    fn id(&self) -> &str {
        match self {
            Self::Unloaded { id } => id.as_str(),
            Self::Loaded { run, .. } => run.origins.id.as_str(),
        }
    }

    fn same_snapshot(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unloaded { id: left }, Self::Unloaded { id: right }) => left == right,
            (
                Self::Loaded {
                    run: left,
                    on_disk: left_on_disk,
                },
                Self::Loaded {
                    run: right,
                    on_disk: right_on_disk,
                },
            ) => Arc::ptr_eq(left, right) && left_on_disk == right_on_disk,
            _ => false,
        }
    }
}

type Bookmarks = VecDeque<CheckpointEntry>;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct PlaylistOrigins {
    pub id: String,
    // The rank at install, not the current rank after a queue move or removal.
    // None marks an independently queued row, not subject to playlist membership.
    pub ranks: Vec<Option<usize>>,
}

impl PlaylistOrigins {
    pub fn new(
        id: String,
        context: &str,
        rows: &[Track],
        occurrences: Option<&[usize]>,
    ) -> Result<Self, String> {
        let ranks = if let Some(occurrences) = occurrences {
            if occurrences.len() != rows.len() {
                return Err("playlist occurrence count does not match queue rows".to_owned());
            }
            rows.iter()
                .zip(occurrences)
                .map(|(row, &rank)| (row.context == context).then_some(rank))
                .collect()
        } else {
            let mut counts = HashMap::new();
            rows.iter().map(|row| {
                if row.context != context {
                    return None;
                }
                let count = counts.entry((&row.uri, row.added_at)).or_insert(0);
                let rank = *count;
                *count += 1;
                Some(rank)
            }).collect()
        };
        Ok(Self { id, ranks })
    }

    pub fn find(&self, rows: &[Track], track: &Track, occurrence: usize) -> Option<usize> {
        rows.iter().zip(&self.ranks).position(|(row, rank)| {
            *rank == Some(occurrence) && row.uri == track.uri && row.added_at == track.added_at
        })
    }
}

pub(super) struct PlaylistRun {
    pub origins: PlaylistOrigins,
    pub rows: Arc<[Track]>,
    pub current: usize,
    pub position_ms: u32,
    pub loop_pass: u32,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub shuffle_pool: Vec<usize>,
    pub history: VecDeque<usize>,
    pub priority_queue: VecDeque<usize>,
    pub priority_rows: Vec<usize>,
    pub context_anchor: Option<usize>,
}


#[derive(Serialize)]
struct PlaylistStateRef<'a> {
    origins: &'a PlaylistOrigins,
    current: usize,
    position_ms: u32,
    loop_pass: u32,
    shuffle: bool,
    repeat: RepeatMode,
    shuffle_pool: &'a [usize],
    history: &'a VecDeque<usize>,
    priority_queue: &'a VecDeque<usize>,
    priority_rows: &'a [usize],
    context_anchor: Option<usize>,
}

#[derive(Deserialize)]
struct PlaylistState {
    origins: PlaylistOrigins,
    current: usize,
    position_ms: u32,
    loop_pass: u32,
    shuffle: bool,
    repeat: RepeatMode,
    shuffle_pool: Vec<usize>,
    history: VecDeque<usize>,
    #[serde(default)]
    priority_queue: VecDeque<usize>,
    #[serde(default)]
    priority_rows: Vec<usize>,
    #[serde(default)]
    context_anchor: Option<usize>,
}

pub(super) struct ResolvedRun {
    pub origins: PlaylistOrigins,
    pub rows: Vec<Track>,
    pub current: usize,
    pub position_ms: u32,
    pub loop_pass: u32,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub shuffle_pool: Vec<usize>,
    pub history: VecDeque<usize>,
    pub priority_queue: VecDeque<usize>,
    pub priority_rows: Vec<usize>,
    pub context_anchor: Option<usize>,
}

impl PlaylistRun {
    fn valid(&self) -> bool {
        let len = self.rows.len();
        !self.origins.id.is_empty() && len == self.origins.ranks.len() && self.current < len
            && self.shuffle_pool.iter().chain(&self.history).chain(&self.priority_queue).chain(&self.priority_rows).all(|&index| index < len)
            && self.context_anchor.is_none_or(|anchor| anchor <= len)
    }

    pub fn resolve(
        &self,
        members: Option<&[(String, Option<i64>)]>,
        preview_restore: bool,
        resolve_edits: impl FnOnce(&mut [Track]),
        eligible: impl Fn(&Track) -> bool,
        random_state: &mut u64,
    ) -> Option<ResolvedRun> {
        let (mut rows, ranks, remap) = if let Some(members) = members {
            let mut counts = HashMap::new();
            for (uri, added_at) in members {
                *counts.entry((uri.as_str(), *added_at)).or_insert(0) += 1;
            }
            let mut rows = Vec::new();
            let mut ranks = Vec::new();
            let remap = self.rows.iter().zip(&self.origins.ranks).map(|(row, rank)| {
                if rank.is_some_and(|rank| {
                    rank >= counts.get(&(row.uri.as_str(), row.added_at)).copied().unwrap_or(0)
                }) {
                    return None;
                }
                let index = rows.len();
                rows.push(row.clone());
                ranks.push(*rank);
                Some(index)
            }).collect::<Vec<_>>();
            (rows, ranks, Some(remap))
        } else {
            (self.rows.to_vec(), self.origins.ranks.clone(), None)
        };
        let map = |index: usize| remap.as_ref().map_or(Some(index), |remap| remap[index]);
        resolve_edits(&mut rows);
        let mut pool: Vec<_> = self.shuffle_pool.iter().copied().filter_map(map)
            .filter(|&index| !rows[index].unavailable).collect();
        let mut priority_queue: VecDeque<usize> = self.priority_queue.iter().copied().filter_map(map)
            .filter(|&index| !rows[index].unavailable).collect();
        let priority_rows: Vec<usize> = self.priority_rows.iter().copied().filter_map(map).collect();
        let priority_set: std::collections::HashSet<usize> = priority_rows.iter().copied().collect();
        let mut context_anchor = self.context_anchor.map(|anchor| {
            let clamped = anchor.min(self.rows.len());
            remap.as_ref().map_or(clamped, |remap| {
                remap[..clamped].iter().filter(|slot| slot.is_some()).count()
            })
        });
        let old_loop = self.rows[self.current].effective_edit.as_ref().and_then(|edit| edit.loop_range);
        let mapped_current = map(self.current);
        let retained_current = mapped_current.filter(|&index| preview_restore || eligible(&rows[index]));
        let continuation = retained_current.and_then(|index| {
            let row = &rows[index];
            let cuts = row.effective_edit.as_ref().map_or(&[][..], |edit| edit.cuts.as_slice());
            let timeline = EditTimeline::new(row.duration_ms, cuts);
            let compiled = timeline.source_to_compiled(self.position_ms.min(row.duration_ms));
            if !preview_restore && row.duration_ms != 0 && compiled >= timeline.compiled_duration_ms() {
                return (self.repeat == RepeatMode::Track).then_some((index, None));
            }
            let new_loop = row.effective_edit.as_ref().and_then(|edit| edit.loop_range);
            let position = timeline.compiled_to_source(compiled);
            let pass = new_loop.map_or(1, |range| {
                if position >= range.end_ms {
                    range.play_count
                } else if old_loop.is_some_and(|old| old.start_ms == range.start_ms && old.end_ms == range.end_ms) {
                    self.loop_pass.clamp(1, range.play_count)
                } else {
                    1
                }
            });
            Some((index, Some((position, pass))))
        });
        let retained_bg_current = retained_current.filter(|index| !priority_set.contains(index));
        let (current, position) = if let Some(continuation) = continuation {
            if !priority_set.contains(&continuation.0) {
                context_anchor = None;
            }
            continuation
        } else if let Some(pos) = priority_queue.iter().position(|&index| eligible(&rows[index])) {
            let next = priority_queue[pos];
            priority_queue.drain(..=pos);
            if context_anchor.is_none() && !self.priority_rows.contains(&self.current) {
                let next_after = self.current + 1;
                context_anchor = Some(remap.as_ref().map_or(next_after, |remap| {
                    remap[..next_after.min(remap.len())].iter().filter(|slot| slot.is_some()).count()
                }));
            }
            (next, None)
        } else if self.shuffle {
            context_anchor = None;
            let mut offset = pool.iter().rposition(|&index| eligible(&rows[index]));
            if offset.is_none() && self.repeat == RepeatMode::Context {
                // Match a live fresh lap: keep skipped rows, but don't immediately repeat the incumbent.
                pool.clear();
                pool.extend((0..rows.len()).filter(|&index| {
                    Some(index) != mapped_current && !rows[index].unavailable && !priority_set.contains(&index)
                }));
                for index in (1..pool.len()).rev() {
                    pool.swap(index, next_random(random_state) as usize % (index + 1));
                }
                offset = pool.iter().rposition(|&index| eligible(&rows[index]));
            }
            let next = match offset {
                Some(offset) => pool.remove(offset),
                None if self.repeat == RepeatMode::Context => retained_bg_current?,
                None => return None,
            };
            (next, None)
        } else {
            let start = context_anchor.take().unwrap_or_else(|| {
                let next_after = self.current + 1;
                remap.as_ref().map_or(next_after, |remap| {
                    remap[..next_after.min(remap.len())].iter().filter(|slot| slot.is_some()).count()
                })
            }).min(rows.len());
            let next = (start..rows.len())
                .chain((0..start).take(if self.repeat == RepeatMode::Context { start } else { 0 }))
                .find(|&index| !priority_set.contains(&index) && eligible(&rows[index]))
                .or_else(|| if self.repeat == RepeatMode::Context { retained_bg_current } else { None })?;
            (next, None)
        };
        priority_queue.retain(|&index| index != current);
        let history = self.history.iter().copied().filter_map(map).collect();
        let (position_ms, loop_pass) = position.unwrap_or_else(|| {
            let row = &rows[current];
            let cuts = row.effective_edit.as_ref().map_or(&[][..], |edit| edit.cuts.as_slice());
            (EditTimeline::new(row.duration_ms, cuts).compiled_to_source(0), 1)
        });
        Some(ResolvedRun {
            origins: PlaylistOrigins { id: self.origins.id.clone(), ranks },
            rows,
            current,
            position_ms,
            loop_pass,
            shuffle: self.shuffle,
            repeat: self.repeat,
            shuffle_pool: pool,
            history,
            priority_queue,
            priority_rows,
            context_anchor,
        })
    }
}

pub(super) fn next_random(state: &mut u64) -> u64 {
    let mut value = *state;
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    *state = value;
    value
}

/// The actor owns the current account's index. A watch channel coalesces rapid
/// updates; a single ordered worker serializes immutable snapshots off the actor.
pub(super) struct PlaylistCheckpoints {
    root: PathBuf,
    account: Option<String>,
    loaded: bool,
    entries: Bookmarks,
    writer: Option<CheckpointWriter>,
}

struct CheckpointWriter {
    snapshots: watch::Sender<Bookmarks>,
    flushes: mpsc::UnboundedSender<oneshot::Sender<Result<(), String>>>,
}

impl CheckpointWriter {
    fn start(path: PathBuf, mut stored: Bookmarks) -> Self {
        let (snapshots, mut updates) = watch::channel(stored.clone());
        let (flushes, mut barriers) = mpsc::unbounded_channel::<oneshot::Sender<Result<(), String>>>();
        tokio::spawn(async move {
            loop {
                let barrier = tokio::select! {
                    changed = updates.changed() => {
                        if changed.is_err() { break; }
                        None
                    }
                    Some(reply) = barriers.recv() => Some(reply),
                };
                let snapshot = updates.borrow_and_update().clone();
                let result = if stored.len() == snapshot.len()
                    && stored
                        .iter()
                        .zip(&snapshot)
                        .all(|(stored, latest)| stored.same_snapshot(latest))
                {
                    Ok(())
                } else {
                    let path = path.clone();
                    let previous = stored.clone();
                    let latest = snapshot.clone();
                    tokio::task::spawn_blocking(move || write_bookmarks(&path, &previous, &latest))
                        .await.map_err(|error| error.to_string()).and_then(|result| result)
                };
                if result.is_ok() {
                    stored = snapshot;
                } else if let Err(error) = &result {
                    log::warn!("could not save playlist checkpoints: {error}");
                }
                if let Some(reply) = barrier {
                    let _ = reply.send(result);
                }
            }
        });
        Self { snapshots, flushes }
    }

    async fn flush(&self) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        let closed = || "playlist checkpoint worker stopped".to_owned();
        self.flushes.send(tx).map_err(|_| closed())?;
        rx.await.map_err(|_| closed())?
    }
}

impl PlaylistCheckpoints {
    pub fn new(root: PathBuf) -> Self {
        Self { root, account: None, loaded: false, entries: VecDeque::new(), writer: None }
    }

    pub fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }

    pub fn set_account(&mut self, account: Option<String>) {
        if self.account != account || account.is_none() {
            self.account = account;
            self.loaded = false;
            self.entries.clear();
        }
    }

    /// Reads only `index.json` so `playlist_queue_status` is instant on login
    /// without parsing or pinning large playlists in memory.
    pub async fn load(&mut self) {
        if self.loaded {
            return;
        }
        let _ = self.flush().await;
        self.writer = None;
        self.loaded = true;
        let Some(account) = &self.account else { return; };
        if self.root.as_os_str().is_empty() {
            return;
        }
        let path = self.root.join(encoded_key(account));
        let read_path = path.clone();
        self.entries = match tokio::task::spawn_blocking(move || read_index(&read_path)).await {
            Ok(Ok(bookmarks)) => bookmarks,
            Ok(Err(error)) => {
                log::warn!("could not load playlist checkpoints: {error}");
                VecDeque::new()
            }
            Err(error) => {
                log::warn!("playlist checkpoint reader failed: {error}");
                VecDeque::new()
            }
        };
        self.writer = Some(CheckpointWriter::start(path, self.entries.clone()));
    }

    pub async fn flush(&self) -> Result<(), String> {
        match &self.writer {
            Some(writer) => writer.flush().await,
            None => Ok(()),
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.entries.iter().any(|saved| saved.id() == id)
    }

    #[cfg(test)]
    pub fn get_loaded(&self, id: &str) -> Option<&Arc<PlaylistRun>> {
        self.entries.iter().find_map(|saved| match saved {
            CheckpointEntry::Loaded { run, .. } if run.origins.id == id => Some(run),
            _ => None,
        })
    }

    /// Returns a checkpoint by id, lazily reading its split `.state.json` and
    /// `.rows.json` off disk on `spawn_blocking` if it has not been loaded yet.
    pub async fn load_entry(&mut self, id: &str) -> Option<Arc<PlaylistRun>> {
        let position = self.entries.iter().position(|saved| saved.id() == id)?;
        if let CheckpointEntry::Loaded { run, .. } = &self.entries[position] {
            return Some(Arc::clone(run));
        }
        let Some(account) = &self.account else {
            return None;
        };
        if self.root.as_os_str().is_empty() {
            return None;
        }
        let account_dir = self.root.join(encoded_key(account));
        let owned_id = id.to_owned();
        match tokio::task::spawn_blocking(move || read_run(&account_dir, &owned_id)).await {
            Ok(Ok(run)) => {
                let run = Arc::new(run);
                if let Some(entry) = self.entries.iter_mut().find(|saved| saved.id() == id) {
                    if let CheckpointEntry::Loaded { run: existing, .. } = entry {
                        return Some(Arc::clone(existing));
                    }
                    *entry = CheckpointEntry::Loaded {
                        run: Arc::clone(&run),
                        on_disk: true,
                    };
                }
                Some(run)
            }
            Ok(Err(error)) => {
                log::warn!("could not read playlist checkpoint for {id}: {error}");
                self.remove(id);
                None
            }
            Err(error) => {
                log::warn!("playlist checkpoint reader failed for {id}: {error}");
                None
            }
        }
    }

    pub fn put(&mut self, run: Arc<PlaylistRun>) {
        self.entries.retain(|saved| saved.id() != run.origins.id);
        self.entries.push_front(CheckpointEntry::Loaded {
            run,
            on_disk: false,
        });
        self.entries.truncate(MAX_SAVED_PLAYLISTS);
        self.publish();
    }

    pub fn remove(&mut self, id: &str) {
        if let Some(index) = self.entries.iter().position(|saved| saved.id() == id) {
            self.entries.remove(index);
            self.publish();
        }
    }

    fn publish(&self) {
        if let Some(writer) = &self.writer {
            writer.snapshots.send_replace(self.entries.clone());
        }
    }
}

fn encoded_key(value: &str) -> String {
    let mut name = String::with_capacity(value.len() * 2);
    for byte in value.as_bytes() {
        write!(name, "{byte:02x}").expect("writing a String cannot fail");
    }
    name
}

fn state_path(root: &Path, id: &str) -> PathBuf {
    let mut name = encoded_key(id);
    name.push_str(".state.json");
    root.join(name)
}

fn rows_path(root: &Path, id: &str) -> PathBuf {
    let mut name = encoded_key(id);
    name.push_str(".rows.json");
    root.join(name)
}

fn read_index(root: &Path) -> Result<Bookmarks, String> {
    let bytes = match std::fs::read(root.join("index.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        Err(error) => return Err(error.to_string()),
    };
    let ids: Vec<String> = serde_json::from_slice(&bytes)
        .map_err(|error| error.to_string())?;
    let mut entries = VecDeque::new();
    for id in ids {
        if entries.len() == MAX_SAVED_PLAYLISTS {
            break;
        }
        if id.is_empty() || entries.iter().any(|entry: &CheckpointEntry| entry.id() == id) {
            continue;
        }
        entries.push_back(CheckpointEntry::Unloaded { id });
    }
    Ok(entries)
}

fn read_run(root: &Path, id: &str) -> Result<PlaylistRun, String> {
    let state_bytes = std::fs::read(state_path(root, id))
        .map_err(|error| error.to_string())?;
    let state: PlaylistState = serde_json::from_slice(&state_bytes)
        .map_err(|error| error.to_string())?;
    let rows_bytes = std::fs::read(rows_path(root, id))
        .map_err(|error| error.to_string())?;
    let rows: Arc<[Track]> = serde_json::from_slice(&rows_bytes)
        .map_err(|error| error.to_string())?;
    let run = PlaylistRun {
        origins: state.origins,
        rows,
        current: state.current,
        position_ms: state.position_ms,
        loop_pass: state.loop_pass,
        shuffle: state.shuffle,
        repeat: state.repeat,
        shuffle_pool: state.shuffle_pool,
        history: state.history,
        priority_queue: state.priority_queue,
        priority_rows: state.priority_rows,
        context_anchor: state.context_anchor,
    };
    if run.origins.id != id || !run.valid() {
        return Err(format!("invalid playlist checkpoint for {id}"));
    }
    Ok(run)
}

fn write_bookmarks(root: &Path, previous: &Bookmarks, latest: &Bookmarks) -> Result<(), String> {
    fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
        let json = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        crate::atomic::write_bytes_atomic(path, &json, true).map_err(|error| error.to_string())
    }
    for entry in latest {
        let CheckpointEntry::Loaded { run, on_disk } = entry else {
            continue;
        };
        if *on_disk {
            continue;
        }
        if previous.iter().any(|saved| {
            matches!(saved, CheckpointEntry::Loaded { run: prev, .. } if Arc::ptr_eq(prev, run))
        }) {
            continue;
        }
        let rows_unchanged = previous.iter().any(|saved| {
            matches!(
                saved,
                CheckpointEntry::Loaded { run: prev, .. }
                    if prev.origins.id == run.origins.id && Arc::ptr_eq(&prev.rows, &run.rows)
            )
        });
        if !rows_unchanged {
            write_json(&rows_path(root, &run.origins.id), &run.rows)?;
        }
        let state = PlaylistStateRef {
            origins: &run.origins,
            current: run.current,
            position_ms: run.position_ms,
            loop_pass: run.loop_pass,
            shuffle: run.shuffle,
            repeat: run.repeat,
            shuffle_pool: &run.shuffle_pool,
            history: &run.history,
            priority_queue: &run.priority_queue,
            priority_rows: &run.priority_rows,
            context_anchor: run.context_anchor,
        };
        write_json(&state_path(root, &run.origins.id), &state)?;
    }
    let ids = latest.iter().map(CheckpointEntry::id).collect::<Vec<_>>();
    if !previous.iter().map(CheckpointEntry::id).eq(ids.iter().copied()) {
        write_json(&root.join("index.json"), &ids)?;
    }
    // The durable index must stop referencing evicted files before they are deleted.
    for entry in previous {
        let id = entry.id();
        if !ids.contains(&id) {
            for path in [state_path(root, id), rows_path(root, id)] {
                if let Err(error) = std::fs::remove_file(path) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        log::warn!("could not delete evicted playlist checkpoint: {error}");
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track {
            id: id.to_owned(),
            uri: format!("spotify:track:{id}"),
            name: id.to_owned(),
            duration_ms: 100_000,
            ..Track::default()
        }
    }

    #[test]
    fn resolve_under_context_repeat_never_repeats_finished_priority_row() {
        for shuffle in [false, true] {
            let run = PlaylistRun {
                origins: PlaylistOrigins {
                    id: "pl".to_owned(),
                    ranks: vec![None],
                },
                rows: Arc::from(vec![track("prio")]),
                current: 0,
                position_ms: 100_000, // finished
                loop_pass: 1,
                shuffle,
                repeat: RepeatMode::Context,
                shuffle_pool: Vec::new(),
                history: VecDeque::new(),
                priority_queue: VecDeque::new(),
                priority_rows: vec![0],
                context_anchor: Some(0),
            };
            let mut rng = 42u64;
            let resolved = run.resolve(None, false, |_| {}, |t| !t.unavailable, &mut rng);
            assert!(
                resolved.is_none(),
                "finished priority row must not repeat as playlist context (shuffle={shuffle})"
            );
        }
    }
}
