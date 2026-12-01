use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::atomic::write_bytes_atomic;
use crate::types::{
    LoopRange, TimeRange, TrackEdit, TrackEditDefinition, TrackEditStatus,
};

const STORE_VERSION: u32 = 1;
const STORE_FILE: &str = "track_edits.json";

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct StoredEdits {
    version: u32,
    definitions: BTreeMap<String, StoredDefinition>,
    playlist_enablement: BTreeMap<String, BTreeSet<String>>,
    /// Track ids skipped by automatic playback per playlist (independent of edit definitions).
    excluded_track_ids: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StoredDefinition {
    duration_ms: u32,
    cuts: Vec<TimeRange>,
    loop_range: Option<LoopRange>,
}

impl StoredDefinition {
    fn into_definition(self, track_id: String) -> TrackEditDefinition {
        TrackEditDefinition {
            track_id,
            duration_ms: self.duration_ms,
            edit: TrackEdit {
                cuts: self.cuts,
                loop_range: self.loop_range,
            },
        }
    }

    fn edit(&self) -> TrackEdit {
        TrackEdit {
            cuts: self.cuts.clone(),
            loop_range: self.loop_range,
        }
    }
}

#[derive(Clone, Copy)]
enum PlaylistSet {
    Enablement,
    Exclusions,
}

pub struct TrackEditStore {
    path: PathBuf,
    data: StoredEdits,
    load_error: Option<String>,
}

impl TrackEditStore {
    pub fn load(state_directory: &Path) -> Result<Self, String> {
        let path = state_directory.join(STORE_FILE);
        let data = match std::fs::read(&path) {
            Ok(bytes) => {
                let mut data: StoredEdits = serde_json::from_slice(&bytes)
                    .map_err(|error| format!("could not parse {}: {error}", path.display()))?;
                if data.version != STORE_VERSION {
                    return Err(format!(
                        "unsupported track edit store version {} (expected {STORE_VERSION})",
                        data.version
                    ));
                }
                for (track_id, definition) in &data.definitions {
                    validate_definition(
                        track_id,
                        definition.duration_ms,
                        &definition.cuts,
                        definition.loop_range,
                    )?;
                }
                for map in [&data.playlist_enablement, &data.excluded_track_ids] {
                    for (playlist_id, track_ids) in map {
                        validate_identifier("playlist id", playlist_id)?;
                        for track_id in track_ids {
                            validate_identifier("track id", track_id)?;
                        }
                    }
                }
                data.playlist_enablement.retain(|_, tracks| !tracks.is_empty());
                data.excluded_track_ids.retain(|_, tracks| !tracks.is_empty());
                data
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => StoredEdits {
                version: STORE_VERSION,
                ..StoredEdits::default()
            },
            Err(error) => {
                return Err(format!("could not read {}: {error}", path.display()));
            }
        };
        Ok(Self {
            path,
            data,
            load_error: None,
        })
    }

    /// Empty store that never writes to disk.
    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::new(),
            data: StoredEdits {
                version: STORE_VERSION,
                ..StoredEdits::default()
            },
            load_error: None,
        }
    }

    pub fn load_or_empty(state_directory: &Path) -> Self {
        match Self::load(state_directory) {
            Ok(store) => store,
            Err(error) => {
                eprintln!("track edit persistence disabled for the unreadable snapshot: {error}");
                Self {
                    path: state_directory.join(STORE_FILE),
                    data: StoredEdits {
                        version: STORE_VERSION,
                        ..StoredEdits::default()
                    },
                    load_error: Some(error),
                }
            }
        }
    }

    pub fn status(&self, track_id: &str, playlist_id: Option<&str>) -> TrackEditStatus {
        let definition = self
            .data
            .definitions
            .get(track_id)
            .cloned()
            .map(|definition| definition.into_definition(track_id.to_owned()));
        let enabled = definition.is_some()
            && playlist_id.is_some_and(|playlist| self.is_enabled(playlist, track_id));
        let excluded_from_automatic_playback = playlist_id.is_some_and(|playlist| {
            self.is_excluded(playlist, track_id)
                .is_ok_and(|excluded| excluded)
        });
        TrackEditStatus {
            definition,
            enabled,
            excluded_from_automatic_playback,
        }
    }

    pub fn save_definition(
        &mut self,
        track_id: String,
        duration_ms: u32,
        cuts: Vec<TimeRange>,
        loop_range: Option<LoopRange>,
    ) -> Result<TrackEditDefinition, String> {
        self.ensure_writable()?;
        validate_definition(&track_id, duration_ms, &cuts, loop_range)?;
        let stored = StoredDefinition {
            duration_ms,
            cuts,
            loop_range,
        };
        let result = stored.clone().into_definition(track_id.clone());
        let previous = self.data.definitions.insert(track_id.clone(), stored);
        if let Err(error) = self.persist() {
            match previous {
                Some(definition) => {
                    self.data.definitions.insert(track_id, definition);
                }
                None => {
                    self.data.definitions.remove(&track_id);
                }
            }
            return Err(error);
        }
        Ok(result)
    }

    pub fn delete_definition(&mut self, track_id: &str) -> Result<(), String> {
        self.ensure_writable()?;
        let previous_definition = self.data.definitions.remove(track_id);
        let previous_enablement = self.data.playlist_enablement.clone();
        self.data.playlist_enablement.retain(|_, tracks| {
            tracks.remove(track_id);
            !tracks.is_empty()
        });
        if let Err(error) = self.persist() {
            if let Some(definition) = previous_definition {
                self.data
                    .definitions
                    .insert(track_id.to_owned(), definition);
            }
            self.data.playlist_enablement = previous_enablement;
            return Err(error);
        }
        Ok(())
    }

    pub fn set_enabled(
        &mut self,
        playlist_id: &str,
        track_id: &str,
        enabled: bool,
    ) -> Result<(), String> {
        self.set_playlist_member(PlaylistSet::Enablement, playlist_id, track_id, enabled)
    }

    pub fn is_excluded(&self, playlist_id: &str, track_id: &str) -> Result<bool, String> {
        validate_identifier("playlist id", playlist_id)?;
        validate_identifier("track id", track_id)?;
        Ok(self
            .data
            .excluded_track_ids
            .get(playlist_id)
            .is_some_and(|tracks| tracks.contains(track_id)))
    }

    pub fn list_excluded_track_ids(&self, playlist_id: &str) -> Result<Vec<String>, String> {
        validate_identifier("playlist id", playlist_id)?;
        Ok(self
            .data
            .excluded_track_ids
            .get(playlist_id)
            .map(|tracks| tracks.iter().cloned().collect())
            .unwrap_or_default())
    }

    pub fn set_excluded(
        &mut self,
        playlist_id: &str,
        track_id: &str,
        excluded: bool,
    ) -> Result<(), String> {
        self.set_playlist_member(PlaylistSet::Exclusions, playlist_id, track_id, excluded)
    }

    fn set_playlist_member(
        &mut self,
        which: PlaylistSet,
        playlist_id: &str,
        track_id: &str,
        present: bool,
    ) -> Result<(), String> {
        self.ensure_writable()?;
        validate_identifier("playlist id", playlist_id)?;
        validate_identifier("track id", track_id)?;
        if matches!(which, PlaylistSet::Enablement)
            && present
            && !self.data.definitions.contains_key(track_id)
        {
            return Err(
                "cannot enable an edited version before its definition is saved".to_owned(),
            );
        }
        let map = match which {
            PlaylistSet::Enablement => &mut self.data.playlist_enablement,
            PlaylistSet::Exclusions => &mut self.data.excluded_track_ids,
        };
        let previous = map.clone();
        if present {
            map.entry(playlist_id.to_owned())
                .or_default()
                .insert(track_id.to_owned());
        } else if let Some(tracks) = map.get_mut(playlist_id) {
            tracks.remove(track_id);
            if tracks.is_empty() {
                map.remove(playlist_id);
            }
        }
        if let Err(error) = self.persist() {
            match which {
                PlaylistSet::Enablement => self.data.playlist_enablement = previous,
                PlaylistSet::Exclusions => self.data.excluded_track_ids = previous,
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn resolve(&self, track_id: &str, duration_ms: u32, context: &str) -> Option<TrackEdit> {
        let playlist_id = context.strip_prefix("playlist:")?;
        if playlist_id.is_empty() || !self.is_enabled(playlist_id, track_id) {
            return None;
        }
        let definition = self.data.definitions.get(track_id)?;
        validate_definition(
            track_id,
            duration_ms,
            &definition.cuts,
            definition.loop_range,
        )
        .ok()?;
        Some(definition.edit())
    }

    fn is_enabled(&self, playlist_id: &str, track_id: &str) -> bool {
        self.data
            .playlist_enablement
            .get(playlist_id)
            .is_some_and(|tracks| tracks.contains(track_id))
    }

    fn ensure_writable(&self) -> Result<(), String> {
        match &self.load_error {
            Some(error) => Err(format!(
                "track edit store is read-only because its snapshot could not be loaded: {error}"
            )),
            None => Ok(()),
        }
    }

    fn persist(&self) -> Result<(), String> {
        self.ensure_writable()?;
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(&self.data)
            .map_err(|error| format!("could not serialize track edits: {error}"))?;
        write_bytes_atomic(&self.path, &bytes, true)
            .map_err(|error| format!("could not install {}: {error}", self.path.display()))
    }
}

/// Transport timeline view over validated cuts; seam positions map after the cut.
#[derive(Clone, Copy, Debug)]
pub struct EditTimeline<'a> {
    source_duration_ms: u32,
    compiled_duration_ms: u32,
    cuts: &'a [TimeRange],
}

impl<'a> EditTimeline<'a> {
    pub fn new(source_duration_ms: u32, cuts: &'a [TimeRange]) -> Self {
        let compiled_duration_ms = cuts.iter().fold(source_duration_ms, |duration, cut| {
            duration - (cut.end_ms - cut.start_ms)
        });
        Self {
            source_duration_ms,
            compiled_duration_ms,
            cuts,
        }
    }

    pub fn compiled_duration_ms(self) -> u32 {
        self.compiled_duration_ms
    }

    pub fn source_to_compiled(self, position_ms: u32) -> u32 {
        let position_ms = position_ms.min(self.source_duration_ms);
        let mut removed_ms = 0;
        for cut in self.cuts {
            if position_ms < cut.start_ms {
                break;
            }
            if position_ms < cut.end_ms {
                return cut.start_ms - removed_ms;
            }
            removed_ms += cut.end_ms - cut.start_ms;
        }
        position_ms - removed_ms
    }

    pub fn compiled_to_source(self, position_ms: u32) -> u32 {
        let position_ms = position_ms.min(self.compiled_duration_ms());
        let mut removed_ms = 0;
        for cut in self.cuts {
            let seam_ms = cut.start_ms - removed_ms;
            if position_ms < seam_ms {
                break;
            }
            removed_ms += cut.end_ms - cut.start_ms;
        }
        position_ms
            .saturating_add(removed_ms)
            .min(self.source_duration_ms)
    }
}

pub fn validate_definition(
    track_id: &str,
    duration_ms: u32,
    cuts: &[TimeRange],
    loop_range: Option<LoopRange>,
) -> Result<(), String> {
    validate_identifier("track id", track_id)?;
    if duration_ms == 0 {
        return Err("track duration must be greater than zero".to_owned());
    }
    if cuts.is_empty() && loop_range.is_none() {
        return Err("an edit definition must contain a cut or a loop".to_owned());
    }

    let mut previous_end = 0;
    for (index, range) in cuts.iter().copied().enumerate() {
        validate_range("cut", range, duration_ms)?;
        if index > 0 && range.start_ms < previous_end {
            return Err("cut ranges must be sorted and non-overlapping".to_owned());
        }
        previous_end = range.end_ms;
    }
    let removed_ms: u64 = cuts
        .iter()
        .map(|range| u64::from(range.end_ms - range.start_ms))
        .sum();
    if removed_ms >= u64::from(duration_ms) {
        return Err("cut ranges must leave at least one millisecond of the track".to_owned());
    }

    if let Some(loop_range) = loop_range {
        let loop_time = TimeRange {
            start_ms: loop_range.start_ms,
            end_ms: loop_range.end_ms,
        };
        validate_range("loop", loop_time, duration_ms)?;
        if !(2..=32).contains(&loop_range.play_count) {
            return Err("loop play count must be between 2 and 32".to_owned());
        }
        if cuts.iter().any(|cut| ranges_overlap(*cut, loop_time)) {
            return Err("the loop range cannot overlap a cut range".to_owned());
        }
    }
    Ok(())
}

fn validate_identifier(label: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        Err(format!("{label} cannot be empty"))
    } else {
        Ok(())
    }
}

fn validate_range(label: &str, range: TimeRange, duration_ms: u32) -> Result<(), String> {
    if range.start_ms >= range.end_ms {
        return Err(format!("{label} range must have positive duration"));
    }
    if range.end_ms > duration_ms {
        return Err(format!("{label} range exceeds the track duration"));
    }
    Ok(())
}

fn ranges_overlap(left: TimeRange, right: TimeRange) -> bool {
    left.start_ms < right.end_ms && right.start_ms < left.end_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "renderer-{label}-{}-{seq}",
                std::process::id(),
            ));
            let _ = std::fs::remove_dir_all(&root);
            Self(root)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn range(start_ms: u32, end_ms: u32) -> TimeRange {
        TimeRange { start_ms, end_ms }
    }

    fn loop_range(start_ms: u32, end_ms: u32, play_count: u32) -> LoopRange {
        LoopRange {
            start_ms,
            end_ms,
            play_count,
        }
    }

    #[test]
    fn validation_checks_ranges_play_counts_and_nonempty_remainder() {
        for (cuts, lp) in [
            (vec![range(4_000, 6_000), range(2_000, 3_000)], None),
            (vec![range(2_000, 5_000), range(4_000, 6_000)], None),
            (vec![range(2_000, 11_000)], None),
            (vec![], Some(loop_range(5_000, 5_000, 2))),
            (vec![range(2_000, 4_000)], Some(loop_range(3_000, 6_000, 2))),
            (vec![range(0, 10_000)], None),
            (vec![range(0, 4_000), range(4_000, 10_000)], None),
        ] {
            assert!(validate_definition("track", 10_000, &cuts, lp).is_err());
        }
        assert!(validate_definition("track", 10_000, &[range(0, 9_999)], None).is_ok());

        for play_count in [0, 1, 33, u32::MAX] {
            assert!(validate_definition("track", 10_000, &[], Some(loop_range(2_000, 4_000, play_count))).is_err());
        }
        for play_count in [2, 32] {
            assert!(validate_definition("track", 10_000, &[], Some(loop_range(2_000, 4_000, play_count))).is_ok());
        }
    }

    #[test]
    fn edit_timeline_maps_identity_seams_multiple_cuts_and_monotonicity() {
        let identity = EditTimeline::new(10_000, &[]);
        assert_eq!(identity.compiled_duration_ms(), 10_000);
        for position in [0, 1, 4_999, 10_000, u32::MAX] {
            let clamped = position.min(10_000);
            assert_eq!(identity.source_to_compiled(position), clamped);
            assert_eq!(identity.compiled_to_source(position), clamped);
        }

        let cuts = [
            range(0, 1_000),
            range(3_000, 5_000),
            range(5_000, 6_000),
            range(9_000, 10_000),
        ];
        let timeline = EditTimeline::new(10_000, &cuts);
        assert_eq!(timeline.compiled_duration_ms(), 5_000);
        assert_eq!(timeline.source_to_compiled(500), 0);
        assert_eq!(timeline.compiled_to_source(0), 1_000);
        assert_eq!(timeline.source_to_compiled(4_000), 2_000);
        assert_eq!(timeline.compiled_to_source(2_000), 6_000);
        assert_eq!(timeline.compiled_to_source(5_000), 10_000);
        for source in [1_000, 1_500, 2_999, 6_000, 7_500, 8_999, 10_000] {
            assert_eq!(timeline.compiled_to_source(timeline.source_to_compiled(source)), source);
        }

        let almost_all_cuts = [range(0, 9_999)];
        let almost_all = EditTimeline::new(10_000, &almost_all_cuts);
        assert_eq!(almost_all.compiled_duration_ms(), 1);
        assert_eq!(almost_all.compiled_to_source(0), 9_999);
        assert_eq!(almost_all.compiled_to_source(1), 10_000);
        let mut prev = 0;
        for source in 0..=10_000 {
            let compiled = almost_all.source_to_compiled(source);
            assert!(compiled >= prev);
            prev = compiled;
        }
        prev = 0;
        for compiled in 0..=almost_all.compiled_duration_ms() {
            let source = almost_all.compiled_to_source(compiled);
            assert!(source >= prev);
            prev = source;
        }
    }

    #[test]
    fn only_an_enabled_playlist_context_resolves_an_edit() {
        let dir = TempDir::new("track-edit");
        let mut store = TrackEditStore::load(dir.path()).unwrap();
        store
            .save_definition("track".to_owned(), 10_000, vec![range(1_000, 2_000)], None)
            .unwrap();
        assert!(store.resolve("track", 10_000, "playlist:one").is_none());
        store.set_enabled("one", "track", true).unwrap();
        assert!(store.resolve("track", 10_000, "playlist:one").is_some());
        assert!(store.resolve("track", 10_000, "playlist:two").is_none());
        assert!(store.resolve("track", 10_000, "album:one").is_none());
        store.delete_definition("track").unwrap();
        assert!(!store.status("track", Some("one")).enabled);
    }

    #[test]
    fn unreadable_and_invalid_snapshots_fail_closed_without_destroying_them() {
        let dir = TempDir::new("track-edit-corrupt");
        std::fs::create_dir_all(dir.path()).unwrap();
        let path = dir.path().join(STORE_FILE);
        let corrupt = b"{not valid json";
        std::fs::write(&path, corrupt).unwrap();

        let mut store = TrackEditStore::load_or_empty(dir.path());
        assert!(store.save_definition("track".to_owned(), 10_000, vec![range(1_000, 2_000)], None).unwrap_err().contains("read-only"));
        assert!(store.set_enabled("playlist", "track", true).unwrap_err().contains("read-only"));
        assert!(store.delete_definition("track").unwrap_err().contains("read-only"));
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);

        std::fs::write(
            &path,
            serde_json::json!({
                "version": STORE_VERSION,
                "definitions": {},
                "playlist_enablement": {},
                "excluded_track_ids": {"playlist": [""]},
            })
            .to_string(),
        )
        .unwrap();
        let error = TrackEditStore::load(dir.path()).err().expect("invalid exclusion should fail");
        assert_eq!(error, "track id cannot be empty");
    }

    #[test]
    fn playlist_exclusions_round_trip_and_stay_independent() {
        let dir = TempDir::new("playlist-exclusion");
        let mut store = TrackEditStore::load(dir.path()).unwrap();
        store.set_excluded("one", "track-a", true).unwrap();
        store.set_excluded("two", "track-a", true).unwrap();
        store.set_excluded("one", "track-b", true).unwrap();

        assert!(store.is_excluded("one", "track-a").unwrap());
        assert!(!store.is_excluded("two", "track-b").unwrap());
        assert_eq!(store.list_excluded_track_ids("one").unwrap(), vec!["track-a", "track-b"]);
        assert!(store.status("track-a", Some("one")).excluded_from_automatic_playback);
        assert!(!store.status("track-a", None).excluded_from_automatic_playback);

        let mut loaded = TrackEditStore::load(dir.path()).unwrap();
        assert_eq!(loaded.list_excluded_track_ids("two").unwrap(), vec!["track-a"]);
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(STORE_FILE)).unwrap()).unwrap();
        assert_eq!(json["excluded_track_ids"]["one"], serde_json::json!(["track-a", "track-b"]));

        loaded.set_excluded("one", "track-a", false).unwrap();
        assert!(!loaded.is_excluded("one", "track-a").unwrap());
        assert_eq!(loaded.list_excluded_track_ids("one").unwrap(), vec!["track-b"]);
        loaded.set_excluded("one", "track-b", false).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(STORE_FILE)).unwrap()).unwrap();
        assert!(json["excluded_track_ids"].as_object().is_some_and(|e| !e.contains_key("one")));
    }
}
