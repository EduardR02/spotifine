//! Canonical frontend DTOs re-exported from `renderer_engine::types`, plus
//! shell-only view/settings snapshots.

use serde::{Deserialize, Serialize};

pub use renderer_engine::types::*;

/// One container holding a track, as answered by `get_track_playlists`.
/// Liked Songs reports the sentinel id `"liked"`.
#[derive(Clone, Debug, Serialize)]
pub struct TrackPlaylistRef {
    pub id: String,
    pub name: String,
}

/// Podcast show header paired with its active browse-session `rid`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ShowDetail {
    #[serde(flatten)]
    pub show: Show,
    pub episode_count: usize,
    pub rid: u32,
}

/// Full snapshot served to the frontend for the initial render.
#[derive(Clone, Debug, Serialize)]
pub struct AppState {
    pub playback: PlaybackState,
    pub playlists: Vec<Playlist>,
    pub playlist_tree: Vec<LibraryNodeDetail>,
    pub settings: crate::app::AppSettings,
    pub library_fresh: bool,
    pub me_id: String,
}

/// Disk usage of one cache directory.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheUsage {
    pub files: u64,
    pub bytes: u64,
}

/// Disk usage of both on-disk caches (audio + covers), for Settings.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheStats {
    pub audio: CacheUsage,
    pub covers: CacheUsage,
}
