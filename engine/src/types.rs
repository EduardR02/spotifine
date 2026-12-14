//! Canonical domain types shared by the playback engine and the Tauri shell.
//! Field names match the exact JSON contract consumed by the Svelte frontend.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Maximum number of entity URIs per extended-metadata POST.
pub const METADATA_BATCH_SIZE: usize = 40;

/// Maximum distinct track covers kept as 2x2 playlist mosaic candidates.
pub const COVER_URL_CANDIDATES: usize = 4;

/// Default page size for local listening history queries.
pub fn default_history_page_size() -> usize {
    100
}

fn is_false(value: &bool) -> bool {
    !*value
}

// ---------------------------------------------------------------------------
// Track edits & waveform
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TimeRange {
    pub start_ms: u32,
    pub end_ms: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LoopRange {
    pub start_ms: u32,
    pub end_ms: u32,
    pub play_count: u32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrackEdit {
    pub cuts: Vec<TimeRange>,
    pub loop_range: Option<LoopRange>,
}

impl TrackEdit {
    pub fn is_empty(&self) -> bool {
        self.cuts.is_empty() && self.loop_range.is_none()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TrackEditDefinition {
    pub track_id: String,
    pub duration_ms: u32,
    #[serde(flatten)]
    pub edit: TrackEdit,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrackEditStatus {
    pub definition: Option<TrackEditDefinition>,
    pub enabled: bool,
    pub excluded_from_automatic_playback: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TrackWaveform {
    pub track_id: String,
    pub duration_ms: u32,
    pub interval_ms: u16,
    pub bin_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Core media entities
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Track {
    pub id: String,
    pub uri: String,
    pub name: String,
    pub artist_names: Vec<String>,
    pub artist_ids: Vec<String>,
    pub artist_id: String,
    pub album_id: String,
    pub album_name: String,
    pub cover_url: String,
    pub duration_ms: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_at: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub unavailable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cached: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_edit: Option<TrackEdit>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ConnectDevice {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AudioOutputDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Proof of a playlist-row install so JS clicks reuse rows without resending them.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct QueueReceipt {
    pub install: String,
    pub revision: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaylistRows<T> {
    Rows(T),
    Reuse(QueueReceipt),
}

// ---------------------------------------------------------------------------
// Listening history
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct HistoryRow {
    pub track_id: String,
    pub started_at: i64,
    pub ms_played: u64,
    pub completed: bool,
    pub context: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct HistoryEntry {
    #[serde(flatten)]
    pub row: HistoryRow,
    pub track: Track,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistorySort {
    #[default]
    Recent,
    Oldest,
    Title,
    Artist,
}

impl HistorySort {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "recent" => Ok(Self::Recent),
            "oldest" => Ok(Self::Oldest),
            "title" => Ok(Self::Title),
            "artist" => Ok(Self::Artist),
            other => Err(format!("unknown history sort: {other}")),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct HistoryQuery {
    pub offset: usize,
    pub limit: usize,
    pub query: String,
    pub sort: HistorySort,
}

impl Default for HistoryQuery {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: default_history_page_size(),
            query: String::new(),
            sort: HistorySort::default(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub total: usize,
    pub recorded: usize,
    pub offset: usize,
    pub next_offset: Option<usize>,
}

// ---------------------------------------------------------------------------
// Playback enums & state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode {
    #[default]
    Off,
    Context,
    Track,
}

impl RepeatMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Context => "context",
            Self::Track => "track",
        }
    }

    pub fn parse(mode: &str) -> Result<Self, String> {
        match mode {
            "off" => Ok(Self::Off),
            "context" => Ok(Self::Context),
            "track" => Ok(Self::Track),
            other => Err(format!(
                "invalid repeat mode {other:?} (expected off, context or track)"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    Authenticating,
    NeedsLogin,
    Ready,
    Error,
}

impl AuthState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Authenticating => "authenticating",
            Self::NeedsLogin => "needs_login",
            Self::Ready => "ready",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PositionHeartbeat {
    pub position_ms: u32,
    pub duration_ms: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlaybackState {
    pub ready: bool,
    pub auth_state: String,
    pub auth_url: String,
    pub playing: bool,
    pub buffering: bool,
    pub output_device_id: String,
    pub output_device_name: String,
    pub preview: bool,
    pub username: String,
    pub position_ms: u32,
    pub duration_ms: u32,
    pub volume: u8,
    pub shuffle: bool,
    pub repeat: String,
    pub playback_speed: f32,
    pub track_speed: f32,
    pub episode_speed: f32,
    pub audible_playback_speed: f32,
    pub current_index: Option<usize>,
    pub current_uri: String,
    pub context: String,
    pub queue: Arc<[Track]>,
    pub queue_revision: u64,
    pub order_revision: u64,
    pub upcoming: Arc<[usize]>,
    pub priority_count: usize,
    #[serde(skip)]
    pub queue_navigation: Option<Arc<crate::QueueNavigation>>,
    pub preload_uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncached_ids: Option<Vec<String>>,
    pub error: String,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            ready: false,
            auth_state: "needs_login".to_owned(),
            auth_url: String::new(),
            playing: false,
            buffering: false,
            output_device_id: String::new(),
            output_device_name: String::new(),
            preview: false,
            username: String::new(),
            position_ms: 0,
            duration_ms: 0,
            volume: 50,
            shuffle: false,
            repeat: "off".to_owned(),
            playback_speed: 1.0,
            track_speed: 1.0,
            episode_speed: 1.0,
            audible_playback_speed: 1.0,
            current_index: None,
            current_uri: String::new(),
            context: String::new(),
            queue: Arc::default(),
            queue_revision: 0,
            order_revision: 0,
            upcoming: Arc::default(),
            priority_count: 0,
            queue_navigation: None,
            preload_uri: String::new(),
            cached_ids: None,
            uncached_ids: None,
            error: String::new(),
        }
    }
}

/// Borrowed event projection that omits unchanged `queue` and `upcoming` arrays.
#[derive(Clone, Copy)]
pub struct PlaybackEvent<'a> {
    state: &'a PlaybackState,
    include_queue: bool,
    include_order: bool,
}

impl<'a> PlaybackEvent<'a> {
    pub fn new(state: &'a PlaybackState, include_queue: bool, include_order: bool) -> Self {
        Self { state, include_queue, include_order }
    }
}

impl Serialize for PlaybackEvent<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        let state = self.state;
        macro_rules! fields {
            ($($field:ident),* $(,)?) => {
                $(map.serialize_entry(stringify!($field), &state.$field)?;)*
            };
        }
        fields!(
            ready, auth_state, auth_url, playing, buffering, output_device_id,
            output_device_name, preview, username, position_ms, duration_ms, volume,
            shuffle, repeat, playback_speed, audible_playback_speed, current_index,
            current_uri, context, queue_revision, order_revision, priority_count, preload_uri, error
        );
        if self.include_queue {
            map.serialize_entry("queue", &state.queue)?;
        }
        if self.include_order {
            map.serialize_entry("upcoming", &state.upcoming)?;
        }
        if let Some(ids) = &state.cached_ids {
            map.serialize_entry("cached_ids", ids)?;
        }
        map.end()
    }
}

// ---------------------------------------------------------------------------
// Playlist description sanitization & mosaic helpers
// ---------------------------------------------------------------------------

fn decode_html_entity(value: &str) -> Option<String> {
    let named = match value.to_ascii_lowercase().as_str() {
        "amp" => Some("&"),
        "apos" => Some("'"),
        "gt" => Some(">"),
        "lt" => Some("<"),
        "nbsp" => Some(" "),
        "quot" => Some("\""),
        "copy" => Some("©"),
        "reg" => Some("®"),
        "trade" => Some("™"),
        "hellip" => Some("…"),
        "ndash" => Some("–"),
        "mdash" => Some("—"),
        "lsquo" => Some("‘"),
        "rsquo" => Some("’"),
        "ldquo" => Some("“"),
        "rdquo" => Some("”"),
        "bull" => Some("•"),
        "middot" => Some("·"),
        "laquo" => Some("«"),
        "raquo" => Some("»"),
        "cent" => Some("¢"),
        "pound" => Some("£"),
        "yen" => Some("¥"),
        "euro" => Some("€"),
        "sect" => Some("§"),
        "para" => Some("¶"),
        "plusmn" => Some("±"),
        "times" => Some("×"),
        "divide" => Some("÷"),
        "micro" => Some("µ"),
        "deg" => Some("°"),
        _ => None,
    };
    if let Some(named) = named {
        return Some(named.to_owned());
    }
    let code = value
        .strip_prefix("#x")
        .or_else(|| value.strip_prefix("#X"))
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .or_else(|| value.strip_prefix('#').and_then(|dec| dec.parse().ok()));
    code.and_then(char::from_u32)
        .filter(|ch| *ch != '\0')
        .map(|ch| ch.to_string())
}

fn decode_html_entities(value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut cursor = 0usize;
    while cursor < value.len() {
        let Some(rel_amp) = value[cursor..].find('&') else {
            decoded.push_str(&value[cursor..]);
            break;
        };
        let amp = cursor + rel_amp;
        decoded.push_str(&value[cursor..amp]);
        let Some(rel_semi) = value[amp + 1..].find(';') else {
            decoded.push_str(&value[amp..]);
            break;
        };
        let semi = amp + 1 + rel_semi;
        let entity = &value[amp + 1..semi];
        let valid = !entity.is_empty()
            && entity.len() <= 32
            && entity
                .chars()
                .all(|ch| !ch.is_whitespace() && !matches!(ch, '&' | '<' | '>'));
        if valid {
            if let Some(replacement) = decode_html_entity(entity) {
                decoded.push_str(&replacement);
            } else {
                decoded.push_str(&value[amp..=semi]);
            }
        } else {
            decoded.push_str(&value[amp..=semi]);
        }
        cursor = semi + 1;
    }
    decoded
}

fn normalize_plain_text(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    for (index, word) in value.split_whitespace().enumerate() {
        let punct = word
            .as_bytes()
            .first()
            .is_some_and(|b| matches!(*b, b',' | b'.' | b';' | b':' | b'!' | b'?'));
        if index > 0 && !punct {
            normalized.push(' ');
        }
        normalized.push_str(word);
    }
    normalized
}

fn strip_playlist_markup(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut cursor = 0usize;
    while cursor < value.len() {
        let Some(rel_open) = value[cursor..].find('<') else {
            text.push_str(&value[cursor..]);
            break;
        };
        let open = cursor + rel_open;
        text.push_str(&value[cursor..open]);
        if value[open..].starts_with("<!--") {
            let Some(rel_end) = value[open + 4..].find("-->") else {
                text.push_str(&value[open..]);
                break;
            };
            text.push(' ');
            cursor = open + 4 + rel_end + 3;
            continue;
        }
        let Some(rel_close) = value[open + 1..].find('>') else {
            text.push_str(&value[open..]);
            break;
        };
        text.push(' ');
        cursor = open + 1 + rel_close + 1;
    }
    text
}

/// Strips HTML markup and decodes entities into normalized plain text.
pub fn sanitize_playlist_description(value: &str) -> String {
    normalize_plain_text(&decode_html_entities(&strip_playlist_markup(value)))
}

/// Returns up to [`COVER_URL_CANDIDATES`] distinct non-empty track covers in order.
/// Ensures `artist_ids` has the same length as `artist_names` (empty string = non-linkable).
pub fn align_artist_ids(track: &mut Track) {
    if track.artist_ids.len() != track.artist_names.len() {
        track.artist_ids.resize(track.artist_names.len(), String::new());
    }
}

pub fn cover_urls_from_tracks(tracks: &[Track]) -> Vec<String> {
    let mut urls: Vec<String> = Vec::with_capacity(COVER_URL_CANDIDATES);
    for track in tracks {
        if track.cover_url.is_empty() || urls.iter().any(|url| url == &track.cover_url) {
            continue;
        }
        urls.push(track.cover_url.clone());
        if urls.len() == COVER_URL_CANDIDATES {
            break;
        }
    }
    urls
}

// ---------------------------------------------------------------------------
// Playlists, albums, artists, shows, search, credits, profiles
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Playlist {
    pub id: String,
    pub uri: String,
    pub name: String,
    pub description: String,
    pub owner: String,
    pub owner_id: String,
    pub cover_url: String,
    pub cover_urls: Vec<String>,
    pub collaborative: bool,
    pub tracks_total: u32,
    pub snapshot_id: String,
    pub last_played: Option<i64>,
    pub last_activity: Option<i64>,
}

impl Playlist {
    pub fn display_owner(owner_id: &str, owner_name: &str) -> String {
        if owner_name.is_empty() {
            owner_id.to_owned()
        } else {
            owner_name.to_owned()
        }
    }

    pub fn fill_artwork(&mut self, metadata: &Playlist) -> bool {
        let mut changed = false;
        if self.cover_url.is_empty() && !metadata.cover_url.is_empty() {
            self.cover_url.clone_from(&metadata.cover_url);
            changed = true;
        }
        if self.cover_urls.is_empty() && !metadata.cover_urls.is_empty() {
            self.cover_urls.clone_from(&metadata.cover_urls);
            changed = true;
        }
        changed
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct SongwriterPlaylist {
    pub playlist: Playlist,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlaylistDetail {
    #[serde(flatten)]
    pub playlist: Playlist,
    pub tracks: Arc<[Track]>,
    pub rows_complete: bool,
    pub excluded_track_ids: Vec<String>,
    #[serde(skip)]
    pub tracks_key: Option<String>,
}

#[derive(Clone, Debug)]
pub enum PlaylistRead {
    Changed(PlaylistDetail),
    Unchanged(PlaylistUnchanged),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaylistUnchanged {
    pub cached_ids: Vec<String>,
    pub excluded_track_ids: Vec<String>,
    pub rows_complete: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct RadioDetail {
    pub seed: Track,
    pub tracks: Vec<Track>,
    pub seed_kind: String,
    pub seed_artist: Option<Artist>,
    pub cover_url: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlaylistRecommendations {
    pub playlist_id: String,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Album {
    pub id: String,
    pub uri: String,
    pub name: String,
    pub artist_names: Vec<String>,
    pub artist_ids: Vec<String>,
    pub cover_url: String,
    pub year: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct AlbumDetail {
    #[serde(flatten)]
    pub album: Album,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Artist {
    pub id: String,
    pub uri: String,
    pub name: String,
    pub cover_url: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ArtistReleases {
    pub albums: Vec<Album>,
    pub singles: Vec<Album>,
    pub compilations: Vec<Album>,
    pub appears_on: Vec<Album>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ArtistReleaseCounts {
    pub albums: usize,
    pub singles: usize,
    pub compilations: usize,
    pub appears_on: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ArtistReleasePage {
    pub releases: ArtistReleases,
    pub total: usize,
    pub next_offset: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ArtistCataloguePage {
    pub releases: Vec<AlbumDetail>,
    pub total: usize,
    pub next_offset: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ArtistTopCity {
    pub city: String,
    pub country: String,
    pub region: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listeners: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ArtistImage {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ArtistOverview {
    pub biography: Option<String>,
    pub header_image_url: Option<String>,
    pub biography_images: Vec<ArtistImage>,
    pub popularity: Option<u32>,
    pub followers: Option<u64>,
    pub monthly_listeners: Option<u64>,
    pub world_rank: Option<u32>,
    pub top_cities: Vec<ArtistTopCity>,
    pub popular_releases: Vec<Album>,
    pub related_artists: Vec<Artist>,
    pub discovered_on: Vec<Playlist>,
    pub artist_playlists: Vec<Playlist>,
    pub artist_pick: Option<ArtistPick>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ArtistPick {
    #[serde(default)]
    pub comment: Option<String>,
    pub item: ArtistPickItem,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ArtistPickItem {
    Playlist(Playlist),
    Album(Album),
    Track(Track),
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ArtistDetail {
    #[serde(flatten)]
    pub artist: Artist,
    pub top_tracks: Vec<Track>,
    pub releases: ArtistReleases,
    pub release_counts: ArtistReleaseCounts,
    pub releases_next_offset: Option<usize>,
    pub overview: Option<ArtistOverview>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct LikedSongsPage {
    pub tracks: Vec<Track>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct LikedUrisPage {
    pub uris: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Contributor {
    pub id: String,
    pub uri: String,
    pub url: String,
    pub name: String,
    pub subroles: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct CreditGroup {
    pub title: String,
    pub contributors: Vec<Contributor>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrackCredits {
    pub track_uri: String,
    pub track_name: String,
    pub groups: Vec<CreditGroup>,
    pub source: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Canvas {
    pub url: String,
    #[serde(rename = "type")]
    pub canvas_type: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct LyricLine {
    pub start_time_ms: u32,
    pub words: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrackLyrics {
    pub sync_type: String,
    pub lines: Vec<LyricLine>,
    pub provider: String,
    pub is_rtl: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Show {
    pub id: String,
    pub uri: String,
    pub name: String,
    pub publisher: String,
    pub description: String,
    pub cover_url: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct EpisodeDetail {
    pub show_id: String,
    pub show_name: String,
    pub description: String,
    pub published_at: Option<i64>,
    pub track: Track,
}

#[derive(Clone, Debug, Default)]
pub struct ShowBrowse {
    pub show: Show,
    pub episode_ids: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PlaylistMembership {
    pub id: String,
    pub revision: String,
    pub uris: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct QueueMetadata {
    pub excluded_track_ids: Vec<String>,
    pub upcoming: Vec<usize>,
    pub priority_count: usize,
    /// An exhausted shuffled repeat-all queue can replay its sole eligible row.
    pub repeat_current_on_eof: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct UserProfile {
    pub username: String,
    pub name: String,
    pub image_url: Option<String>,
    pub playlists: Vec<Playlist>,
}

impl UserProfile {
    /// Fills absent browse facts from the local library without reordering or mutating activity.
    pub fn enrich_library_metadata(&mut self, library: &[Playlist]) {
        let by_id: HashMap<&str, &Playlist> = library
            .iter()
            .map(|playlist| (playlist.id.as_str(), playlist))
            .collect();
        for playlist in &mut self.playlists {
            let Some(known) = by_id.get(playlist.id.as_str()) else {
                continue;
            };
            if playlist.cover_url.is_empty() {
                playlist.cover_url.clone_from(&known.cover_url);
            }
            if playlist.cover_urls.is_empty() {
                playlist.cover_urls.clone_from(&known.cover_urls);
            }
            if playlist.description.is_empty() {
                playlist.description.clone_from(&known.description);
            }
            if playlist.tracks_total == 0 {
                playlist.tracks_total = known.tracks_total;
            }
        }
    }

    pub fn library_artwork_refs(library: &[Playlist]) -> Vec<Playlist> {
        library
            .iter()
            .filter(|playlist| !playlist.cover_url.is_empty() || !playlist.cover_urls.is_empty())
            .cloned()
            .collect()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LibraryItem {
    Playlist { id: String },
    Folder { id: String },
}

/// Raw rootlist hierarchy returned by `browse::playlist_tree_browse`.
#[derive(Clone, Debug)]
pub enum RootlistNode {
    Folder {
        id: String,
        name: String,
        children: Vec<RootlistNode>,
    },
    Playlist {
        playlist: Playlist,
    },
}

/// Folder hierarchy persisted and sent to the frontend; playlists are referenced by id.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LibraryNodeDetail {
    Folder {
        id: String,
        name: String,
        children: Vec<LibraryNodeDetail>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_activity: Option<i64>,
    },
    Playlist {
        id: String,
    },
}

impl LibraryNodeDetail {
    pub fn split(nodes: Vec<RootlistNode>, playlists: &mut Vec<Playlist>) -> Vec<Self> {
        nodes
            .into_iter()
            .map(|node| match node {
                RootlistNode::Folder { id, name, children } => Self::Folder {
                    id,
                    name,
                    children: Self::split(children, playlists),
                    last_activity: None,
                },
                RootlistNode::Playlist { playlist } => {
                    let id = playlist.id.clone();
                    playlists.push(playlist);
                    Self::Playlist { id }
                }
            })
            .collect()
    }

    fn is(&self, item: &LibraryItem) -> bool {
        match (self, item) {
            (Self::Folder { id, .. }, LibraryItem::Folder { id: wanted })
            | (Self::Playlist { id }, LibraryItem::Playlist { id: wanted }) => id == wanted,
            _ => false,
        }
    }

    pub fn take(tree: &mut Vec<Self>, item: &LibraryItem) -> Option<Self> {
        if let Some(index) = tree.iter().position(|node| node.is(item)) {
            return Some(tree.remove(index));
        }
        tree.iter_mut().find_map(|node| match node {
            Self::Folder { children, .. } => Self::take(children, item),
            Self::Playlist { .. } => None,
        })
    }

    pub fn folder_mut<'a>(tree: &'a mut [Self], wanted: &str) -> Option<&'a mut Self> {
        for node in tree {
            if matches!(node, Self::Folder { id, .. } if id == wanted) {
                return Some(node);
            }
            if let Self::Folder { children, .. } = node {
                if let Some(found) = Self::folder_mut(children, wanted) {
                    return Some(found);
                }
            }
        }
        None
    }

    pub fn insert_first(tree: &mut Vec<Self>, folder: Option<&str>, node: Self) {
        match folder.and_then(|folder| Self::folder_mut(tree, folder)) {
            Some(Self::Folder { children, .. }) => children.insert(0, node),
            _ => tree.insert(0, node),
        }
    }

    fn holds(&self, item: &LibraryItem) -> bool {
        match self {
            Self::Folder { children, .. } => {
                children.iter().any(|child| child.is(item) || child.holds(item))
            }
            Self::Playlist { .. } => false,
        }
    }

    pub fn move_to(tree: &mut Vec<Self>, item: &LibraryItem, folder: Option<&str>) {
        let outermost = match folder {
            Some(_) => None,
            None => tree.iter().position(|node| node.holds(item)),
        };
        let node = match Self::take(tree, item) {
            Some(node) => node,
            None => match item {
                LibraryItem::Playlist { id } => Self::Playlist { id: id.clone() },
                LibraryItem::Folder { .. } => return,
            },
        };
        match outermost {
            Some(index) => tree.insert(index + 1, node),
            None => Self::insert_first(tree, folder, node),
        }
    }

    pub fn playlist_ids(&self, out: &mut Vec<String>) {
        match self {
            Self::Playlist { id } => out.push(id.clone()),
            Self::Folder { children, .. } => {
                for child in children {
                    child.playlist_ids(out);
                }
            }
        }
    }

    pub fn carry_folder_activity(previous: &[Self], fresh: &mut [Self]) {
        fn collect(nodes: &[LibraryNodeDetail], out: &mut HashMap<String, i64>) {
            for node in nodes {
                if let LibraryNodeDetail::Folder { id, children, last_activity, .. } = node {
                    if let Some(at) = last_activity {
                        out.insert(id.clone(), *at);
                    }
                    collect(children, out);
                }
            }
        }
        fn apply(nodes: &mut [LibraryNodeDetail], stamps: &HashMap<String, i64>) {
            for node in nodes {
                if let LibraryNodeDetail::Folder { id, children, last_activity, .. } = node {
                    if last_activity.is_none() {
                        *last_activity = stamps.get(id.as_str()).copied();
                    }
                    apply(children, stamps);
                }
            }
        }
        let mut known = HashMap::new();
        collect(previous, &mut known);
        if !known.is_empty() {
            apply(fresh, &known);
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SearchTop {
    Track(Track),
    Album(Album),
    Artist(Artist),
    Playlist(Playlist),
    Show(Show),
    Episode { uri: String },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct SearchResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top: Option<SearchTop>,
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
    pub shows: Vec<Show>,
    pub episodes: Vec<EpisodeDetail>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_playlist_description_strips_markup_and_decodes_entities() {
        for (input, expected) in [
            ("<p>Focus&nbsp;&amp; flow <a href='#'>today</a></p>", "Focus & flow today"),
            ("<p>The essential <b>tracks</b>, all in <a href='#'>one playlist</a>.</p>", "The essential tracks, all in one playlist."),
            ("&#x1F3B5; &#169;", "🎵 ©"),
            ("  \n\t ", ""),
            ("<p>&amp;lt;b&amp;gt;</p>", "&lt;b&gt;"),
            ("<p>before<!-- hidden > text -->after</p>", "before after"),
            ("Keep this <unfinished description", "Keep this <unfinished description"),
            ("&constructor; &000000000000000000000000000000000000;", "&constructor; &000000000000000000000000000000000000;"),
        ] {
            assert_eq!(sanitize_playlist_description(input), expected, "input={input:?}");
        }
    }

    #[test]
    fn compact_playback_events_omit_unchanged_arrays_and_keep_scalars() {
        let state = PlaybackState {
            queue: vec![Track { id: "song".into(), ..Track::default() }].into(),
            current_index: Some(0),
            context: "playlist:p".into(),
            queue_revision: 17,
            upcoming: vec![3, 2].into(),
            playing: true,
            preload_uri: "spotify:track:next".into(),
            ..PlaybackState::default()
        };
        let compact = serde_json::to_value(PlaybackEvent::new(&state, false, true)).unwrap();
        assert!(compact.get("queue").is_none());
        assert_eq!(compact["preload_uri"], "spotify:track:next");
        assert_eq!(compact["queue_revision"], 17);
        assert_eq!(compact["upcoming"], json!([3, 2]));

        let full = serde_json::to_value(PlaybackEvent::new(&state, true, true)).unwrap();
        assert_eq!(full["queue"][0]["id"], "song");

        let empty = PlaybackState { queue_revision: 18, ..PlaybackState::default() };
        let cleared = serde_json::to_value(PlaybackEvent::new(&empty, true, true)).unwrap();
        assert_eq!(cleared["queue"], json!([]));
    }

    #[test]
    fn cover_urls_from_tracks_takes_first_four_distinct_non_empty() {
        let track = |url: &str| Track { cover_url: url.into(), ..Track::default() };
        let tracks: Vec<Track> = ["", "a", "a", "b", "", "c", "b", "d", "e"]
            .into_iter()
            .map(track)
            .collect();
        assert_eq!(cover_urls_from_tracks(&tracks), vec!["a", "b", "c", "d"]);
        assert!(cover_urls_from_tracks(&[]).is_empty());
    }

    #[test]
    fn playlist_artwork_hydration_and_profile_enrichment_preserve_existing_fields() {
        let metadata = Playlist {
            id: "p1".into(),
            name: "Old".into(),
            cover_url: "remote".into(),
            cover_urls: vec!["sample".into()],
            tracks_total: 400,
            ..Playlist::default()
        };
        let mut pl = Playlist {
            id: "p1".into(),
            name: "Renamed".into(),
            cover_url: "current".into(),
            cover_urls: vec!["mosaic".into()],
            tracks_total: 9,
            last_activity: Some(800),
            ..Playlist::default()
        };
        assert!(!pl.fill_artwork(&metadata));
        pl.cover_url.clear();
        pl.cover_urls.clear();
        assert!(pl.fill_artwork(&metadata));
        assert_eq!((pl.cover_url.as_str(), pl.name.as_str(), pl.tracks_total), ("remote", "Renamed", 9));

        let mut profile = UserProfile {
            playlists: vec![
                Playlist { id: "b".into(), cover_url: "fresh".into(), ..Playlist::default() },
                Playlist { id: "a".into(), name: "Public A".into(), ..Playlist::default() },
            ],
            ..UserProfile::default()
        };
        let library = vec![Playlist {
            id: "a".into(),
            cover_urls: vec!["c1".into()],
            description: "Desc".into(),
            tracks_total: 77,
            last_activity: Some(999),
            ..Playlist::default()
        }];
        profile.enrich_library_metadata(&library);
        assert_eq!(profile.playlists[0].cover_url, "fresh");
        assert_eq!(profile.playlists[1].cover_urls, vec!["c1"]);
        assert_eq!(profile.playlists[1].tracks_total, 77);
        assert!(profile.playlists[1].last_activity.is_none());
    }

    #[test]
    fn library_tree_split_move_take_and_carry_folder_stamps() {
        let mut playlists = Vec::new();
        let tree = LibraryNodeDetail::split(
            vec![RootlistNode::Folder {
                id: "outer".into(),
                name: "OUTER".into(),
                children: vec![RootlistNode::Playlist {
                    playlist: Playlist { id: "a".into(), name: "A".into(), ..Playlist::default() },
                }],
            }],
            &mut playlists,
        );
        assert_eq!(playlists.len(), 1);
        assert_eq!(
            serde_json::to_value(&tree[0]).unwrap()["children"][0],
            json!({"kind": "playlist", "id": "a"})
        );

        let pl = |id: &str| LibraryNodeDetail::Playlist { id: id.into() };
        let folder = |id: &str, children, last_activity| LibraryNodeDetail::Folder {
            id: id.into(),
            name: id.to_uppercase(),
            children,
            last_activity,
        };
        let mut tree = vec![
            pl("a"),
            folder("outer", vec![pl("b"), folder("inner", vec![pl("c")], None)], Some(5)),
        ];
        LibraryNodeDetail::move_to(&mut tree, &LibraryItem::Playlist { id: "a".into() }, Some("inner"));
        LibraryNodeDetail::move_to(&mut tree, &LibraryItem::Folder { id: "inner".into() }, None);
        assert_eq!(tree[1], folder("inner", vec![pl("a"), pl("c")], None));

        let taken = LibraryNodeDetail::take(&mut tree, &LibraryItem::Folder { id: "outer".into() }).unwrap();
        let mut ids = Vec::new();
        taken.playlist_ids(&mut ids);
        assert_eq!(ids, vec!["b"]);

        let mut fresh = vec![folder("outer", Vec::new(), None)];
        LibraryNodeDetail::carry_folder_activity(&[folder("outer", Vec::new(), Some(9))], &mut fresh);
        assert_eq!(fresh[0], folder("outer", Vec::new(), Some(9)));
    }

    #[test]
    fn history_entry_and_loop_range_json_contracts() {
        let entry = serde_json::to_value(HistoryEntry {
            row: HistoryRow {
                track_id: "t1".into(),
                started_at: 1_725_000_000,
                ms_played: 91_000,
                completed: true,
                context: "playlist:mix".into(),
            },
            track: Track { id: "t1".into(), name: "Song".into(), ..Track::default() },
        })
        .unwrap();
        assert_eq!(entry["track_id"], "t1");
        assert_eq!(entry["track"]["name"], "Song");
        assert!(entry.get("row").is_none());

        assert!(serde_json::from_value::<LoopRange>(json!({"start_ms": 5000, "end_ms": 9000})).is_err());
    }
}
