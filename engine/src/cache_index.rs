//! Persistent track-id -> cached `FileId` hint index across restarts.
//!
//! Only vouches for cached marks when every file in the audio cache is accounted
//! for (`unmapped` is empty); otherwise returns `None` so callers fall back to
//! metadata resolution. Every positive hint is still verified against disk.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use librespot_core::FileId;
use librespot_core::cache::Cache;
use serde::{Deserialize, Serialize};

struct Index {
    path: PathBuf,
    tracks: HashMap<String, Arc<Vec<FileId>>>,
    /// Files on disk that no track is known for.
    unmapped: HashSet<FileId>,
    dirty: bool,
    revision: u64,
}

static INDEX: Mutex<Option<Index>> = Mutex::new(None);
static REVISION: AtomicU64 = AtomicU64::new(0);
/// Serializes disk writes (`WRITE_LOCK -> INDEX`).
static WRITE_LOCK: Mutex<()> = Mutex::new(());
static SAVE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Stored {
    tracks: HashMap<String, Vec<String>>,
}

fn file_hex(file_id: FileId) -> Option<String> {
    file_id.to_base16().ok()
}

fn file_from_hex(hex: &str) -> Option<FileId> {
    if hex.len() != 40 {
        return None;
    }
    let mut bytes = [0u8; 20];
    for (index, pair) in hex.as_bytes().chunks_exact(2).enumerate() {
        bytes[index] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(FileId::from_raw(&bytes))
}

pub(crate) fn on_disk_fs(cache: &Cache, file_id: FileId) -> bool {
    cache
        .file_path(file_id)
        .is_some_and(|path| std::fs::exists(path).unwrap_or(false))
}

pub(crate) fn on_disk(cache: &Cache, file_id: FileId) -> bool {
    librespot_audio::with_cached_files(cache, |cached| match cached {
        Some(files) => files.contains(&file_id),
        None => on_disk_fs(cache, file_id),
    })
}

fn is_dirty() -> bool {
    INDEX
        .lock()
        .expect("cache index mutex poisoned")
        .as_ref()
        .is_some_and(|index| index.dirty)
}

fn next_revision() -> u64 {
    REVISION.fetch_add(1, Ordering::Relaxed)
}

/// Opens the index against the known files on disk.
pub fn install(path: PathBuf, mut unmapped: HashSet<FileId>) {
    let stored: Stored = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let present = unmapped.clone();
    let mut dirty = false;
    let mut tracks = HashMap::with_capacity(stored.tracks.len());
    for (track, files) in stored.tracks {
        let total = files.len();
        let files: Vec<FileId> = files
            .iter()
            .filter_map(|hex| file_from_hex(hex))
            .filter(|file_id| present.contains(file_id))
            .collect();
        dirty |= files.len() != total;
        for file_id in &files {
            unmapped.remove(file_id);
        }
        if !files.is_empty() {
            tracks.insert(track, Arc::new(files));
        }
    }
    *INDEX.lock().expect("cache index mutex poisoned") = Some(Index {
        path,
        tracks,
        unmapped,
        dirty,
        revision: next_revision(),
    });
    save_if_dirty_sync();
}

pub fn record(track_id: &str, file_id: FileId) {
    let mut guard = INDEX.lock().expect("cache index mutex poisoned");
    let Some(index) = guard.as_mut() else { return };
    index.record(track_id, file_id);
}

impl Index {
    fn record(&mut self, track_id: &str, file_id: FileId) {
        // A re-record can mean the same file was rewritten while a lookup
        // was probing it, even when the mapping itself is unchanged.
        self.revision = next_revision();
        self.unmapped.remove(&file_id);
        if let Some(files) = self.tracks.get_mut(track_id) {
            if files.contains(&file_id) {
                return;
            }
            Arc::make_mut(files).push(file_id);
        } else {
            self.tracks.insert(track_id.to_owned(), Arc::new(vec![file_id]));
        }
        self.dirty = true;
    }

    fn prune(&mut self, unmapped: &[FileId], hints: &[(FileId, &str)]) {
        for file in unmapped {
            self.unmapped.remove(file);
        }
        for &(file, track) in hints {
            if let Some(files) = self.tracks.get_mut(track) {
                Arc::make_mut(files).retain(|held| *held != file);
                if files.is_empty() {
                    self.tracks.remove(track);
                }
            }
        }
        self.dirty |= !hints.is_empty();
        self.revision = next_revision();
    }
}

pub fn forget_file(file_id: FileId) {
    let mut guard = INDEX.lock().expect("cache index mutex poisoned");
    let Some(index) = guard.as_mut() else { return };
    index.revision = next_revision();
    index.unmapped.remove(&file_id);
    index.tracks.retain(|_, files| {
        if files.contains(&file_id) {
            Arc::make_mut(files).retain(|held| *held != file_id);
            index.dirty = true;
        }
        !files.is_empty()
    });
}

pub fn clear() {
    let mut guard = INDEX.lock().expect("cache index mutex poisoned");
    let Some(index) = guard.as_mut() else { return };
    index.revision = next_revision();
    index.dirty |= !index.tracks.is_empty();
    index.tracks.clear();
    index.unmapped.clear();
}

/// Returns which `ids` have audio on disk, or `None` while any cached file is unmapped.
pub fn cached_among<'a>(
    ids: impl IntoIterator<Item = &'a str>,
    cache: &Cache,
) -> Option<Vec<String>> {
    librespot_audio::with_cached_files(cache, |cached| match cached {
        Some(files) => cached_among_by(&INDEX, ids, |file_id| files.contains(&file_id)),
        None => cached_among_by(&INDEX, ids, |file_id| on_disk_fs(cache, file_id)),
    })
}

fn cached_among_by<'a>(
    state: &Mutex<Option<Index>>,
    ids: impl IntoIterator<Item = &'a str>,
    file_exists: impl Fn(FileId) -> bool,
) -> Option<Vec<String>> {
    // Filesystem latency must not block playback events that write the index.
    let (revision, unmapped, known) = {
        let guard = state.lock().expect("cache index mutex poisoned");
        let index = guard.as_ref()?;
        let mut seen = HashSet::new();
        let known: Vec<_> = ids.into_iter().filter_map(|id| {
            let files = index.tracks.get(id)?;
            seen.insert(id).then(|| (id, Arc::clone(files)))
        }).collect();
        (index.revision, index.unmapped.clone(), known)
    };

    let missing_unmapped: Vec<_> = unmapped.iter().copied()
        .filter(|file| !file_exists(*file)).collect();
    let mut missing_hints = Vec::new();
    let cached = (missing_unmapped.len() == unmapped.len()).then(|| {
        let mut cached = Vec::new();
        for (id, files) in known {
            let mut found = false;
            for &file in files.iter() {
                if file_exists(file) {
                    found = true;
                } else {
                    missing_hints.push((file, id));
                }
            }
            if found {
                cached.push(id.to_owned());
            }
        }
        cached
    });

    if !missing_unmapped.is_empty() || !missing_hints.is_empty() {
        // If a concurrent mutation raced these probes, don't discard its
        // hints. A subsequent lookup can still prune any stale mappings.
        let mut guard = state.lock().expect("cache index mutex poisoned");
        if let Some(index) = guard.as_mut().filter(|index| index.revision == revision) {
            index.prune(&missing_unmapped, &missing_hints);
        }
    }
    cached
}

fn write_pending_now() -> bool {
    let _write = WRITE_LOCK.lock().expect("cache index write mutex poisoned");
    loop {
        let (path, snapshot) = {
            let mut guard = INDEX.lock().expect("cache index mutex poisoned");
            let Some(index) = guard.as_mut().filter(|index| index.dirty) else {
                return true;
            };
            let snapshot: Vec<(String, Arc<Vec<FileId>>)> = index
                .tracks
                .iter()
                .map(|(track, files)| (track.clone(), Arc::clone(files)))
                .collect();
            index.dirty = false;
            (index.path.clone(), snapshot)
        };
        let stored = Stored {
            tracks: snapshot
                .into_iter()
                .map(|(track, files)| {
                    (
                        track,
                        files.iter().copied().filter_map(file_hex).collect(),
                    )
                })
                .collect(),
        };
        let Ok(bytes) = serde_json::to_vec(&stored) else {
            return true;
        };
        if let Err(error) = crate::atomic::write_bytes_atomic(&path, &bytes, false) {
            eprintln!("could not save the audio cache index: {error}");
            if let Some(index) = INDEX.lock().expect("cache index mutex poisoned").as_mut() {
                index.dirty = true;
            }
            return false;
        }
    }
}

/// Synchronously flushes dirty state to disk (used at startup and shutdown).
pub fn save_if_dirty_sync() {
    let _ = write_pending_now();
}

/// Coalesces dirty writes onto a single-flight `spawn_blocking` worker inside Tokio.
pub fn save_if_dirty() {
    if !is_dirty() {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if SAVE_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        handle.spawn_blocking(|| {
            struct FlightGuard(bool);
            impl Drop for FlightGuard {
                fn drop(&mut self) {
                    if self.0 {
                        SAVE_IN_FLIGHT.store(false, Ordering::Release);
                    }
                }
            }
            let mut guard = FlightGuard(true);
            loop {
                let flushed = write_pending_now();
                guard.0 = false;
                SAVE_IN_FLIGHT.store(false, Ordering::Release);
                if !flushed || !is_dirty() {
                    return;
                }
                if SAVE_IN_FLIGHT
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    return;
                }
                guard.0 = true;
            }
        });
    } else {
        let _ = write_pending_now();
    }
}

#[cfg(test)]
pub(crate) fn uninstall() {
    *INDEX.lock().expect("cache index mutex poisoned") = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Directory(PathBuf);

    impl Directory {
        fn path(&self) -> &std::path::Path { &self.0 }
    }

    impl Drop for Directory {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn fixture() -> (Directory, Cache) {
        let directory = Directory(std::env::temp_dir().join(format!(
            "renderer-cache-index-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        )));
        let cache = Cache::new(None::<PathBuf>, None::<PathBuf>, Some(directory.path().join("audio")), None).unwrap();
        (directory, cache)
    }

    fn write(cache: &Cache, file_id: FileId) {
        let path = cache.file_path(file_id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"audio").unwrap();
    }

    #[test]
    fn the_index_vouches_only_when_every_cached_file_is_accounted_for_and_survives_a_restart() {
        let (directory, cache) = fixture();
        let path = directory.path().join("audio-index.json");
        let [a, b, orphan] = [1u8, 2, 3].map(|byte| FileId::from_raw(&[byte; 20]));
        for file_id in [a, b, orphan] { write(&cache, file_id); }
        install(path.clone(), HashSet::from([a, b, orphan]));
        assert_eq!(cached_among(["track-a"], &cache), None, "three files, none mapped: cannot say");
        record("track-a", a);
        record("track-b", b);
        assert_eq!(cached_among(["track-a"], &cache), None, "one file still unaccounted for");
        std::fs::remove_file(cache.file_path(orphan).unwrap()).unwrap();
        assert_eq!(cached_among(["track-a", "track-a", "track-c"], &cache), Some(vec!["track-a".to_owned()]));
        save_if_dirty();

        std::fs::remove_file(cache.file_path(b).unwrap()).unwrap();
        install(path.clone(), HashSet::from([a]));
        assert_eq!(cached_among(["track-a", "track-b"], &cache), Some(vec!["track-a".to_owned()]));
        std::fs::remove_file(cache.file_path(a).unwrap()).unwrap();
        assert_eq!(cached_among(["track-a"], &cache), Some(Vec::new()));
        write(&cache, a);
        record("track-a", a);
        forget_file(a);
        assert_eq!(cached_among(["track-a"], &cache), Some(Vec::new()), "a reported removal unmaps the file");
        record("track-a", a);
        clear();
        assert_eq!(cached_among(["track-a"], &cache), Some(Vec::new()), "a clear unmaps everything");
        uninstall();
        assert_eq!(cached_among(["track-a"], &cache), None, "no index, no answer");
    }

    #[test]
    fn concurrent_saves_serialize_with_unique_temp_files_and_leave_no_tmp_behind() {
        let (directory, cache) = fixture();
        let path = directory.path().join("audio-index.json");
        let files: Vec<FileId> = (1u8..=16).map(|byte| FileId::from_raw(&[byte; 20])).collect();
        for &file_id in &files {
            write(&cache, file_id);
        }
        install(path.clone(), files.iter().copied().collect());

        let handles: Vec<_> = files
            .iter()
            .enumerate()
            .map(|(idx, &file_id)| {
                std::thread::spawn(move || {
                    record(&format!("track-{idx}"), file_id);
                    save_if_dirty_sync();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        save_if_dirty_sync();

        let tmp_leftovers: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "tmp"))
            .collect();
        assert!(tmp_leftovers.is_empty(), "no temp files left behind: {tmp_leftovers:?}");

        install(path, files.into_iter().collect());
        let ids: Vec<String> = (0..16).map(|idx| format!("track-{idx}")).collect();
        let cached = cached_among(ids.iter().map(String::as_str), &cache).unwrap();
        assert_eq!(cached.len(), 16);
        uninstall();
    }

    #[test]
    fn a_lookup_does_not_prune_a_concurrently_rerecorded_file() {
        let [file, fallback] = [1u8, 2].map(|byte| FileId::from_raw(&[byte; 20]));
        let mut index = Index {
            path: PathBuf::new(),
            tracks: HashMap::new(),
            unmapped: HashSet::new(),
            dirty: false,
            revision: next_revision(),
        };
        index.record("track", file);
        index.record("track", fallback);
        let state = Mutex::new(Some(index));
        let cached = cached_among_by(&state, ["track"], |candidate| {
            if candidate == file {
                // Simulate playback rewriting this file during its disk
                // probe: report the earlier miss after recording the hit.
                state.try_lock().expect("probe must not lock playback out")
                    .as_mut().unwrap().record("track", file);
                false
            } else {
                true
            }
        });
        assert_eq!(cached, Some(vec!["track".to_owned()]));
        assert_eq!(cached_among_by(&state, ["track"], |candidate| candidate == file),
            Some(vec!["track".to_owned()]));
    }
}
