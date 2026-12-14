//! Session-backed Spotify browsing via librespot's authenticated spclient/login5
//! clients and Spotify's Pathfinder GraphQL API.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use bytes::Bytes;
use http::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use http::{Method, Request};
use futures_util::{StreamExt, TryStreamExt, stream};
use librespot_core::cache::Cache;
use librespot_core::error::ErrorKind;
use librespot_core::{FileId, Session, SpotifyId, SpotifyUri};
use librespot_metadata::{Album, Artist, Episode, Metadata, Playlist, Show, Track, image::Images};
use librespot_protocol::canvaz;
use librespot_protocol::extended_metadata::{
    BatchedEntityRequest, BatchedExtensionResponse, EntityRequest, ExtensionQuery,
};
use librespot_protocol::extension_kind::ExtensionKind;
use protobuf::{CodedInputStream, CodedOutputStream, EnumOrUnknown, Message};
use serde::Deserialize;

use crate::types::{
    Album as AlbumRef, AlbumDetail as AlbumBrowse, Artist as ArtistRef,
    ArtistCataloguePage, ArtistDetail as ArtistBrowse, ArtistImage, ArtistOverview,
    ArtistPick, ArtistPickItem, ArtistReleaseCounts, ArtistReleasePage, ArtistReleases,
    ArtistTopCity, Canvas, Contributor as CreditArtist, CreditGroup as CreditRole,
    EpisodeDetail as EpisodeRef, LikedSongsPage, LikedUrisPage, LyricLine, Playlist as PlaylistRef,
    PlaylistDetail as PlaylistBrowse, PlaylistMembership, PlaylistRead,
    PlaylistRecommendations, PlaylistUnchanged, RadioDetail as RadioBrowse,
    RootlistNode as LibraryNode, SearchResult as SearchBrowse, SearchTop as SearchTopRef,
    Show as ShowRef, ShowBrowse, SongwriterPlaylist, Track as TrackRef, TrackCredits,
    TrackLyrics, UserProfile, cover_urls_from_tracks, sanitize_playlist_description,
    METADATA_BATCH_SIZE,
};

/// Public artwork base; every cover URL is `{COVER_BASE}{40-hex-file-id}`.
const COVER_BASE: &str = "https://i.scdn.co/image/";

const BROWSE_RETRY_ATTEMPTS: usize = 5;
const BROWSE_BACKOFF_BASE_MS: u64 = 500;
const BROWSE_BACKOFF_MAX_MS: u64 = 4_000;

const MAX_PLAYLISTS: usize = 1000;
const MAX_SEARCH_LIMIT: usize = 50;
const SONGWRITER_TRACK_LIMIT: usize = 10;
const SONGWRITER_QUERY_PREFIX: &str = "Written by ";

// ---------------------------------------------------------------------------
// bounded TTL cache and request singleflight
// ---------------------------------------------------------------------------

/// Stalest-first eviction shared across browse caches. Only an absent key can
/// evict; refreshing an existing key never evicts another resident.
fn evict_oldest_for_fresh_key<K, V>(
    entries: &mut HashMap<K, V>,
    capacity: usize,
    batch: usize,
    key_is_absent: bool,
    fetched_at_of: impl Fn(&V) -> Instant,
) where
    K: Clone + Eq + std::hash::Hash,
{
    if !key_is_absent || entries.len() < capacity {
        return;
    }
    let batch = batch.max(1).min(entries.len());
    let mut stalest: Vec<(Instant, &K)> = entries
        .iter()
        .map(|(key, entry)| (fetched_at_of(entry), key))
        .collect();
    stalest.select_nth_unstable_by_key(batch - 1, |(stamp, _)| *stamp);
    stalest.truncate(batch);
    let doomed: Vec<K> = stalest.into_iter().map(|(_, key)| key.clone()).collect();
    for key in doomed {
        entries.remove(&key);
    }
}

/// Process-memory cache bounded by capacity with optional per-value TTL.
struct BoundedCache<K, V> {
    entries: HashMap<K, (Instant, V)>,
    capacity: usize,
    ttl: fn(&V) -> Option<Duration>,
}

impl<K: Clone + Eq + std::hash::Hash, V> BoundedCache<K, V> {
    fn new(capacity: usize, ttl: fn(&V) -> Option<Duration>) -> Self {
        Self {
            entries: HashMap::new(),
            capacity,
            ttl,
        }
    }

    fn is_fresh(&self, fetched_at: Instant, value: &V, now: Instant) -> bool {
        (self.ttl)(value).is_none_or(|ttl| now.saturating_duration_since(fetched_at) < ttl)
    }

    fn get_ref(&self, key: &K, now: Instant) -> Option<&V> {
        let (fetched_at, value) = self.entries.get(key)?;
        self.is_fresh(*fetched_at, value, now).then_some(value)
    }

    fn get_at(&mut self, key: &K, now: Instant) -> Option<V>
    where
        V: Clone,
    {
        if let Some((fetched_at, value)) = self.entries.get(key) {
            if self.is_fresh(*fetched_at, value, now) {
                return Some(value.clone());
            }
            self.entries.remove(key);
        }
        None
    }

    fn get(&mut self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        self.get_at(key, Instant::now())
    }

    fn insert_at(&mut self, key: K, value: V, now: Instant) {
        let ttl_fn = self.ttl;
        self.entries.retain(|_, (fetched_at, entry)| {
            ttl_fn(entry).is_none_or(|ttl| now.saturating_duration_since(*fetched_at) < ttl)
        });
        let fresh = !self.entries.contains_key(&key);
        evict_oldest_for_fresh_key(&mut self.entries, self.capacity, 1, fresh, |(stamp, _)| *stamp);
        self.entries.insert(key, (now, value));
    }

    fn insert(&mut self, key: K, value: V) {
        self.insert_at(key, value, Instant::now());
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

fn no_ttl<V>(_: &V) -> Option<Duration> {
    None
}

fn option_ttl<T>(value: &Option<T>) -> Option<Duration> {
    Some(if value.is_some() {
        ARTIST_OVERVIEW_SUCCESS_TTL
    } else {
        ARTIST_OVERVIEW_FAILURE_TTL
    })
}

/// Coalesces concurrent async fetches for the same key without holding the map
/// lock across network I/O.
struct Singleflight<K> {
    inflight: Mutex<HashMap<K, std::sync::Weak<tokio::sync::Mutex<()>>>>,
}

impl<K: Clone + Eq + std::hash::Hash> Singleflight<K> {
    fn new() -> Self {
        Self {
            inflight: Mutex::new(HashMap::new()),
        }
    }

    fn acquire(&self, key: &K, unavailable: &str) -> Result<Arc<tokio::sync::Mutex<()>>, String> {
        let mut inflight = self.inflight.lock().map_err(|_| unavailable.to_owned())?;
        inflight.retain(|_, entry| entry.strong_count() != 0);
        if let Some(lock) = inflight.get(key).and_then(std::sync::Weak::upgrade) {
            return Ok(lock);
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        inflight.insert(key.clone(), Arc::downgrade(&lock));
        Ok(lock)
    }
}

// ---------------------------------------------------------------------------
// metadata conversions
// ---------------------------------------------------------------------------

/// Picks the DEFAULT-size artwork URL when present, otherwise the first image.
pub fn cover_url(images: &Images) -> Option<String> {
    images
        .iter()
        .find(|image| image.size == librespot_metadata::image::ImageSize::DEFAULT)
        .or_else(|| images.first())
        .and_then(|image| image.id.to_base16().ok())
        .map(|hex| format!("{COVER_BASE}{hex}"))
}

/// Largest metadata4 image with its positive pixel dimensions.
fn largest_cover_image<'a>(
    images: impl IntoIterator<Item = &'a librespot_metadata::image::Image>,
) -> Option<ArtistImage> {
    let image = images.into_iter().max_by_key(|image| {
        i64::from(image.width.max(0)).saturating_mul(i64::from(image.height.max(0)))
    })?;
    Some(ArtistImage {
        url: format!("{COVER_BASE}{}", image.id.to_base16().ok()?),
        width: u32::try_from(image.width).ok().filter(|width| *width > 0),
        height: u32::try_from(image.height).ok().filter(|height| *height > 0),
    })
}

fn id_of(uri: &SpotifyUri) -> String {
    uri.to_id().unwrap_or_default()
}

fn uri_of(uri: &SpotifyUri) -> String {
    uri.to_uri().unwrap_or_default()
}

fn is_base62_id(id: &str) -> bool {
    id.len() == 22 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn spotify_uri(kind: &str, id: &str) -> Result<SpotifyUri, String> {
    if !is_base62_id(id) {
        return Err(format!("invalid Spotify {kind} id"));
    }
    SpotifyUri::from_uri(&format!("spotify:{kind}:{id}"))
        .map_err(|error| format!("invalid Spotify {kind} id: {error}"))
}

fn playlist_description(value: &str) -> Option<String> {
    let description = sanitize_playlist_description(value);
    (!description.is_empty()).then_some(description)
}

/// Session state that availability verdicts depend on; included in
/// [`PlaylistTracksKey`] because reconnects and account settings can change it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AvailabilityPolicy {
    country: String,
    catalogue: String,
    filter_explicit: bool,
}

impl AvailabilityPolicy {
    fn for_session(session: &Session) -> Self {
        Self {
            country: session.country(),
            catalogue: session
                .get_user_attribute("catalogue")
                .map(|value| value.to_string())
                .unwrap_or_else(|| "premium".to_owned()),
            filter_explicit: session.filter_explicit_content(),
        }
    }
}

/// The one unavailability verdict that time alone overturns; lists containing
/// it are never memoized.
const RELEASE_EMBARGO_REASON: &str = "not available until its release date";

/// Computes only stable metadata/account restrictions.
fn permanent_unavailability(track: &Track, policy: &AvailabilityPolicy) -> Option<String> {
    if track.duration <= 0 {
        return Some("invalid track duration".to_owned());
    }
    if policy.filter_explicit && track.is_explicit {
        return Some("explicit content is filtered".to_owned());
    }
    let now = librespot_core::date::Date::now_utc();
    if now < track.earliest_live_timestamp
        || (!track.availability.is_empty()
            && track
                .availability
                .iter()
                .all(|availability| now < availability.start))
    {
        return Some(RELEASE_EMBARGO_REASON.to_owned());
    }
    if let Some(reason) = country_unavailability(&track.restrictions, policy) {
        return Some(reason);
    }
    if track.files.is_empty() && track.alternatives.is_empty() {
        return Some("no playable audio file".to_owned());
    }
    None
}

fn country_unavailability(
    restrictions: &librespot_metadata::restriction::Restrictions,
    policy: &AvailabilityPolicy,
) -> Option<String> {
    for restriction in restrictions.iter().filter(|restriction| {
        restriction
            .catalogue_strs
            .iter()
            .any(|catalogue| catalogue == &policy.catalogue)
    }) {
        if restriction
            .countries_allowed
            .as_ref()
            .is_some_and(|countries| !countries.iter().any(|country| country == &policy.country))
        {
            return Some("not available in your country".to_owned());
        }
        if restriction
            .countries_forbidden
            .as_ref()
            .is_some_and(|countries| countries.iter().any(|country| country == &policy.country))
        {
            return Some("not available in your country".to_owned());
        }
    }
    None
}

/// Converts resolved track metadata into the protocol's `TrackRef` shape.
pub fn track_ref(track: &Track) -> TrackRef {
    TrackRef {
        id: id_of(&track.id),
        uri: uri_of(&track.id),
        name: track.name.clone(),
        artist_names: track
            .artists
            .iter()
            .map(|artist| artist.name.clone())
            .collect(),
        artist_ids: track
            .artists
            .iter()
            .map(|artist| id_of(&artist.id))
            .collect(),
        artist_id: track
            .artists
            .first()
            .map(|artist| id_of(&artist.id))
            .unwrap_or_default(),
        album_id: id_of(&track.album.id),
        album_name: track.album.name.clone(),
        cover_url: cover_url(&track.album.covers).unwrap_or_default(),
        duration_ms: u32::try_from(track.duration).unwrap_or(0),
        play_count: None,
        added_at: None,
        unavailable: false,
        unavailable_reason: None,
        cached: false,
        context: String::new(),
        effective_edit: None,
    }
}

fn file_present(known: Option<&HashSet<FileId>>, cache: &Cache, file_id: FileId) -> bool {
    match known {
        Some(files) => files.contains(&file_id),
        None => crate::cache_index::on_disk_fs(cache, file_id),
    }
}

/// Probes the app-owned audio cache (in-memory set when installed, `fs::exists`
/// fallback otherwise) and records hits into the persistent cache index.
#[cfg(test)]
fn track_is_cached(id: &str, files: &[FileId], cache: &Cache) -> bool {
    let found = librespot_audio::with_cached_files(cache, |known| {
        files.iter().copied().find(|file_id| file_present(known, cache, *file_id))
    });
    let Some(file_id) = found else {
        return false;
    };
    crate::cache_index::record(id, file_id);
    true
}

type FileIds = Arc<Vec<FileId>>;
type FileIndex = RwLock<HashMap<String, TrackFiles>>;

/// Session-memory index of audio file ids and substitute track ids, bounded by
/// [`FILE_IDS_CAPACITY`].
static FILE_IDS: LazyLock<FileIndex> = LazyLock::new(FileIndex::default);
pub(crate) const FILE_IDS_CAPACITY: usize = 10_000;
const FILE_IDS_EVICTION_BATCH: usize = FILE_IDS_CAPACITY / 8;

/// Process-memory-only Canvas lookup cache; never persisted across sessions.
const CANVAS_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const CANVAS_CACHE_MAX: usize = 256;

static CANVAS_CACHE: LazyLock<Mutex<BoundedCache<String, Option<Canvas>>>> =
    LazyLock::new(|| Mutex::new(BoundedCache::new(CANVAS_CACHE_MAX, |_| Some(CANVAS_CACHE_TTL))));

/// Explicit logout/session reset hook. Canvas is not persisted across users.
pub fn clear_canvas_cache() {
    if let Ok(mut cache) = CANVAS_CACHE.lock() {
        cache.clear();
    }
}

/// Process-memory-only lyrics lookup cache (including 404/empty misses); never persisted across sessions.
const LYRICS_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const LYRICS_CACHE_MAX: usize = 128;

static LYRICS_CACHE: LazyLock<Mutex<BoundedCache<String, Option<TrackLyrics>>>> =
    LazyLock::new(|| Mutex::new(BoundedCache::new(LYRICS_CACHE_MAX, |_| Some(LYRICS_CACHE_TTL))));

static LYRICS_SINGLEFLIGHT: LazyLock<Singleflight<String>> = LazyLock::new(Singleflight::new);

/// Explicit logout/session reset hook. Lyrics are not persisted across users.
pub fn clear_lyrics_cache() {
    if let Ok(mut cache) = LYRICS_CACHE.lock() {
        cache.clear();
    }
}

struct TrackFiles {
    fetched_at: Instant,
    files: FileIds,
    /// Substitute recording ids librespot may play for region-replaced tracks.
    alternatives: Vec<String>,
}

fn remember_track_files(id: &str, track: &Track) -> (FileIds, usize) {
    let mut files: Vec<_> = track.files.values().copied().collect();
    let metadata_files = files.len();
    if let Some(mut index) = (!id.is_empty()).then(|| FILE_IDS.write().ok()).flatten() {
        let previous = index.get(id);
        if let Some(previous) = previous {
            for file_id in previous.files.iter() {
                if !files.contains(file_id) {
                    files.push(*file_id);
                }
            }
        }
        let key_is_absent = previous.is_none();
        evict_oldest_for_fresh_key(
            &mut index,
            FILE_IDS_CAPACITY,
            FILE_IDS_EVICTION_BATCH,
            key_is_absent,
            |entry| entry.fetched_at,
        );
        let files = Arc::new(files);
        index.insert(id.to_owned(), TrackFiles {
            fetched_at: Instant::now(),
            files: Arc::clone(&files),
            alternatives: track.alternatives.0.iter().map(id_of).collect(),
        });
        return (files, metadata_files);
    }
    (Arc::new(files), metadata_files)
}

/// Remember playback's selected file while preserving previously learned
/// formats and alternatives.
pub fn remember_cached_file(id: &str, file_id: FileId) {
    if id.is_empty() {
        return;
    }
    if let Ok(mut index) = FILE_IDS.write() {
        remember_playback_file(&mut index, id, file_id, Instant::now());
    }
}

fn remember_playback_file(
    index: &mut HashMap<String, TrackFiles>,
    id: &str,
    file_id: FileId,
    now: Instant,
) {
    if let Some(entry) = index.get_mut(id) {
        entry.fetched_at = now;
        if !entry.files.contains(&file_id) {
            Arc::make_mut(&mut entry.files).push(file_id);
        }
        return;
    }
    evict_oldest_for_fresh_key(
        index,
        FILE_IDS_CAPACITY,
        FILE_IDS_EVICTION_BATCH,
        true,
        |entry| entry.fetched_at,
    );
    index.insert(id.to_owned(), TrackFiles {
        fetched_at: now,
        files: Arc::new(vec![file_id]),
        alternatives: Vec::new(),
    });
}

pub fn cached_file_ids(id: &str) -> Vec<FileId> {
    FILE_IDS
        .read()
        .ok()
        .and_then(|index| index.get(id).map(|entry| entry.files.as_ref().clone()))
        .unwrap_or_default()
}

/// One level of alternative-chasing at most.
fn resolve_cached(
    id: &str,
    index: &HashMap<String, TrackFiles>,
    known: Option<&HashSet<FileId>>,
    cache: &Cache,
) -> Option<bool> {
    let entry = index.get(id)?;
    let has_file = |entry: &TrackFiles| {
        entry.files.iter().copied().any(|file_id| file_present(known, cache, file_id))
    };
    Some(has_file(entry) || entry.alternatives.iter().filter_map(|alt| index.get(alt)).any(has_file))
}

/// Subset of `ids` whose audio is on disk; unknown ids are omitted.
pub fn cached_track_ids(ids: &[String], cache: Option<&Cache>) -> Vec<String> {
    let Some(cache) = cache else {
        return Vec::new();
    };
    let Ok(index) = FILE_IDS.read() else {
        return Vec::new();
    };
    librespot_audio::with_cached_files(cache, |known| {
        ids.iter()
            .filter(|id| resolve_cached(id, &index, known, cache) == Some(true))
            .cloned()
            .collect()
    })
}

/// Which of `ids` count `file_id` among their known files.
pub fn ids_holding_file<'a>(ids: impl IntoIterator<Item = &'a String>, file_id: FileId) -> Vec<String> {
    let Ok(index) = FILE_IDS.read() else { return Vec::new(); };
    ids.into_iter()
        .filter(|id| index.get(id.as_str()).is_some_and(|entry| entry.files.contains(&file_id)))
        .cloned()
        .collect()
}

/// Known mappings with no remaining file; an unknown mapping proves nothing.
pub fn missing_cached_track_ids(ids: &[String], cache: &Cache) -> Vec<String> {
    let Ok(index) = FILE_IDS.read() else { return Vec::new(); };
    librespot_audio::with_cached_files(cache, |known| {
        ids.iter()
            .filter(|id| resolve_cached(id, &index, known, cache) == Some(false))
            .cloned()
            .collect()
    })
}

/// Revision- and policy-keyed memo of resolved playlist track lists. Download
/// marks are always re-derived on hit.
const PLAYLIST_TRACKS_CACHE_CAPACITY: usize = 4;

type PlaylistTracksCache = Mutex<BoundedCache<PlaylistTracksKey, Arc<PlaylistMemo>>>;
static PLAYLIST_TRACKS_CACHE: LazyLock<PlaylistTracksCache> =
    LazyLock::new(|| Mutex::new(BoundedCache::new(PLAYLIST_TRACKS_CACHE_CAPACITY, no_ttl)));

struct PlaylistMemo {
    rows: Arc<[TrackRef]>,
    /// Direct audio candidates are captured as each unique track is parsed,
    /// not looked up later in the globally evictable file index.
    files: HashMap<String, FileIds>,
}

impl PlaylistMemo {
    fn cached_ids(&self, cache: &Cache, file_index: &FileIndex) -> HashSet<&str> {
        // Snapshot updates before checking the audio cache so playback never
        // waits on playlist lookups before writing to FILE_IDS.
        let updated: Vec<_> = if let Ok(index) = file_index.read() {
            self.files.iter().filter_map(|(id, saved)| {
                let current = &index.get(id)?.files;
                (!Arc::ptr_eq(saved, current)).then(|| (id.as_str(), saved, Arc::clone(current)))
            }).collect()
        } else {
            Vec::new()
        };
        librespot_audio::with_cached_files(cache, |known| {
            let mut cached: HashSet<_> = self.files.iter()
                .filter(|(_, files)| files.iter().copied().any(|file_id| file_present(known, cache, file_id)))
                .map(|(id, _)| id.as_str())
                .collect();
            for (id, saved, current) in updated {
                if !cached.contains(id)
                    && current
                        .iter()
                        .copied()
                        .filter(|file| !saved.contains(file))
                        .any(|file_id| file_present(known, cache, file_id))
                {
                    cached.insert(id);
                }
            }
            cached
        })
    }

    fn rows_with_marks(&self, cache: Option<&Cache>, file_index: &FileIndex) -> Arc<[TrackRef]> {
        let cached = cache.map(|cache| self.cached_ids(cache, file_index)).unwrap_or_default();
        let is_cached = |row: &TrackRef| {
            row.uri.starts_with("spotify:track:") && cached.contains(row.id.as_str())
        };
        let mut rows = Arc::clone(&self.rows);
        if rows.iter().any(|row| row.cached != is_cached(row)) {
            for row in Arc::make_mut(&mut rows) {
                row.cached = is_cached(row);
            }
        }
        rows
    }

    fn held_marks(&self, cache: &Cache, file_index: &FileIndex) -> Vec<String> {
        let mut cached: Vec<_> = self.cached_ids(cache, file_index).into_iter().map(str::to_owned).collect();
        cached.sort_unstable();
        cached
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PlaylistTracksKey {
    user: String,
    playlist_id: String,
    revision: String,
    policy: AvailabilityPolicy,
}

fn playlist_tracks_key(
    policy: &AvailabilityPolicy,
    user: &str,
    id: &str,
    revision: &str,
) -> Option<PlaylistTracksKey> {
    if revision.is_empty() {
        return None;
    }
    Some(PlaylistTracksKey {
        user: user.to_owned(),
        playlist_id: id.to_owned(),
        revision: revision.to_owned(),
        policy: policy.clone(),
    })
}

fn memo_playlist_tracks(
    cache: &PlaylistTracksCache,
    key: Option<&PlaylistTracksKey>,
) -> Option<Arc<PlaylistMemo>> {
    let key = key?;
    cache.lock().ok()?.get(key)
}

/// Partial resolves and lists containing time-dependent release embargoes are
/// served to the caller but never memoized.
fn playlist_resolve_is_memoizable(
    items: &[(SpotifyUri, Option<i64>)],
    tracks: &[TrackRef],
) -> bool {
    tracks.len() == items.len()
        && !tracks
            .iter()
            .any(|track| track.unavailable_reason.as_deref() == Some(RELEASE_EMBARGO_REASON))
}

fn remember_playlist_tracks(
    cache: &PlaylistTracksCache,
    key: Option<PlaylistTracksKey>,
    items: &[(SpotifyUri, Option<i64>)],
    rows: &Arc<[TrackRef]>,
    files: impl IntoIterator<Item = (String, FileIds)>,
) -> bool {
    let standing = playlist_resolve_is_memoizable(items, rows);
    if let Some(key) = key.filter(|_| standing) {
        let memo = Arc::new(PlaylistMemo { rows: Arc::clone(rows), files: files.into_iter().collect() });
        if let Ok(mut cache) = cache.lock() {
            cache.insert(key, memo);
        }
    }
    standing
}

/// Offloads bulk disk `stat()` checks onto `spawn_blocking` so large playlists
/// never stall the Tokio runtime.
async fn fresh_playlist_tracks_async(
    memo: Arc<PlaylistMemo>,
    cache: Option<Arc<Cache>>,
) -> Result<Arc<[TrackRef]>, String> {
    let Some(cache) = cache else {
        return Ok(memo.rows_with_marks(None, &FILE_IDS));
    };
    if memo.rows.is_empty() {
        return Ok(Arc::clone(&memo.rows));
    }
    tokio::task::spawn_blocking(move || memo.rows_with_marks(Some(&cache), &FILE_IDS))
        .await
        .map_err(|error| format!("playlist cache lookup failed: {error}"))
}

/// Release year of an album; filters librespot's year-0 default for absent dates.
fn album_year(album: &Album) -> Option<u32> {
    u32::try_from(album.date.as_utc().year())
        .ok()
        .filter(|year| *year > 0)
}

/// Converts resolved album metadata into the protocol's `AlbumRef` shape.
pub fn album_ref(album: &Album) -> AlbumRef {
    AlbumRef {
        id: id_of(&album.id),
        uri: uri_of(&album.id),
        name: album.name.clone(),
        artist_names: album
            .artists
            .iter()
            .map(|artist| artist.name.clone())
            .collect(),
        artist_ids: album
            .artists
            .iter()
            .map(|artist| id_of(&artist.id))
            .collect(),
        cover_url: cover_url(&album.covers).unwrap_or_default(),
        year: album_year(album),
    }
}

// ---------------------------------------------------------------------------
// batched metadata resolution (extended-metadata)
// ---------------------------------------------------------------------------

/// Bounded retry delays for Mercury metadata requests.
/// Start at `base_ms`, double, and cap at `max_ms`.
pub(crate) fn backoff_sequence(attempts: usize, base_ms: u64, max_ms: u64) -> Vec<u64> {
    (0..attempts)
        .map(|attempt| (base_ms << attempt).min(max_ms))
        .collect()
}

/// Extracts the HTTP status code when a librespot error wraps an
/// `HttpClientError::StatusCode` — the shape unmapped server statuses such
/// as 502 Bad Gateway take (reported under [`ErrorKind::Unknown`]).
pub(crate) fn http_status_of(error: &librespot_core::Error) -> Option<u16> {
    use librespot_core::http_client::HttpClientError;
    match error.error.downcast_ref::<HttpClientError>() {
        Some(HttpClientError::StatusCode(code)) => Some(code.as_u16()),
        None => None,
    }
}

/// Whether a failed browse round-trip is transient and worth a bounded
/// retry: network/timeout failures (`Unavailable`, `DeadlineExceeded`) and
/// HTTP server errors (5xx — including 502, which librespot's status
/// mapping leaves as `Unknown` wrapping the status). Client errors (4xx)
/// and other kinds are permanent and fail fast. `status` is the HTTP status
/// when the error wraps one. Pure so the retry decision is unit-testable.
pub(crate) fn browse_error_is_transient(kind: ErrorKind, status: Option<u16>) -> bool {
    match kind {
        ErrorKind::Unavailable | ErrorKind::DeadlineExceeded => true,
        ErrorKind::Unknown => status.is_some_and(|code| (500..=599).contains(&code)),
        _ => false,
    }
}

/// Complements spclient's native recovery, never retries its exhausted ladder.
/// In librespot 0.8 only Unknown-wrapped server statuses (notably 502) fail
/// immediately; Unavailable/DeadlineExceeded already retry inside spclient.
pub(crate) async fn spclient_read<T, F, Fut>(mut operation: F) -> Result<T, librespot_core::Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, librespot_core::Error>>,
{
    for attempt in 0..=BROWSE_RETRY_ATTEMPTS {
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                if error.kind != ErrorKind::Unknown
                    || !http_status_of(&error).is_some_and(|status| (500..=599).contains(&status))
                    || attempt == BROWSE_RETRY_ATTEMPTS
                {
                    return Err(error);
                }
                tokio::time::sleep(Duration::from_millis(
                    (BROWSE_BACKOFF_BASE_MS << attempt).min(BROWSE_BACKOFF_MAX_MS),
                )).await;
            }
        }
    }
    unreachable!("bounded loop returns on its last attempt")
}

/// Deduplicates URIs by entity id, keeping first-appearance order
/// (playlists repeat tracks). Pure so the ordering is unit-testable.
fn dedupe_uris<'a>(uris: impl Iterator<Item = &'a SpotifyUri>) -> Vec<SpotifyUri> {
    let mut seen = HashSet::new();
    uris.into_iter()
        .filter(|uri| seen.insert(id_of(uri)))
        .cloned()
        .collect()
}

/// Splits deduplicated URIs into extended-metadata batches of at most
/// `batch_size`. Pure so the chunking is unit-testable.
fn metadata_chunks(uris: &[SpotifyUri], batch_size: usize) -> Vec<&[SpotifyUri]> {
    uris.chunks(batch_size.max(1)).collect()
}

/// Builds the protobuf request for one extended-metadata batch: one
/// `EntityRequest` per URI asking for `kind` extensions, plus the session
/// country in the header (as the official clients send). Pure so the request
/// shape is unit-testable.
fn build_batched_request(
    uris: &[SpotifyUri],
    kind: ExtensionKind,
    country: &str,
) -> BatchedEntityRequest {
    let mut request = BatchedEntityRequest::new();
    request.header.mut_or_insert_default().country = country.to_owned();
    request.entity_request = uris
        .iter()
        .map(|uri| {
            let mut entity = EntityRequest::new();
            entity.entity_uri = uri.to_uri().unwrap_or_default();
            entity.query.push(ExtensionQuery {
                extension_kind: EnumOrUnknown::new(kind),
                ..Default::default()
            });
            entity
        })
        .collect();
    request
}

/// Removed/unresolvable entities may be omitted, but transient server failures
/// invalidate the batch so the owning retry boundary cannot cache partial rows.
fn collect_extension_payloads(
    response: &BatchedExtensionResponse,
    kind: ExtensionKind,
) -> Result<Vec<(String, Vec<u8>)>, librespot_core::Error> {
    let mut out = Vec::new();
    for array in &response.extended_metadata {
        if array
            .extension_kind
            .enum_value_or(ExtensionKind::UNKNOWN_EXTENSION)
            != kind
        {
            continue;
        }
        for entry in &array.extension_data {
            let status = entry.header.status_code;
            if (500..=599).contains(&status) {
                // The outer HTTP request succeeded; native spclient recovery
                // never saw this per-entity refusal. Share the same one ladder.
                let code = http::StatusCode::from_u16(status as u16)
                    .expect("5xx is a valid HTTP status");
                return Err(librespot_core::Error::unknown(
                    librespot_core::http_client::HttpClientError::StatusCode(code),
                ));
            }
            if status == 429 || status == 401 || status == 403 {
                return Err(librespot_core::Error::failed_precondition(
                    format!("metadata entity {} returned HTTP {status}", entry.entity_uri),
                ));
            }
            if entry.header.status_code != 200 {
                continue;
            }
            let Some(payload) = entry.extension_data.as_ref().map(|any| any.value.clone()) else {
                continue;
            };
            out.push((entry.entity_uri.clone(), payload));
        }
    }
    Ok(out)
}

/// Share one classified retry boundary for transport and per-entity failures.
async fn fetch_extended_batch(
    session: &Session,
    uris: &[SpotifyUri],
    kind: ExtensionKind,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let request = build_batched_request(uris, kind, &session.country());
    spclient_read(|| async {
        let response = session.spclient().get_extended_metadata(request.clone()).await?;
        collect_extension_payloads(&response, kind)
    }).await.map_err(|error| format!("metadata batch of {} {kind:?} URIs failed: {error}", uris.len()))
}

/// Maps each deduplicated URI's canonical string form to its first-appearance
/// slot in the request list, built once per fetch. The endpoint echoes the
/// exact `entity_uri` strings the request sent, so a batch response is placed
/// with one hash lookup per entry instead of a linear scan per entry. Pure so
/// the mapping is unit-testable.
fn build_uri_index(uris: &[SpotifyUri]) -> HashMap<String, usize> {
    let mut index_by_uri = HashMap::with_capacity(uris.len());
    for (index, uri) in uris.iter().enumerate() {
        // `or_insert` keeps the first slot when two URIs stringify alike,
        // mirroring the first-match semantics of the scan it replaces.
        index_by_uri.entry(uri_of(uri)).or_insert(index);
    }
    index_by_uri
}

/// Resolves deduplicated URIs in first-appearance order in bounded batches.
/// Transport/transient per-entity failures are all-or-error: never cache a
/// successful partial playlist after one metadata batch failed.
async fn fetch_extended<'a, T>(
    session: &Session,
    uris: impl IntoIterator<Item = &'a SpotifyUri>,
    kind: ExtensionKind,
    parse: impl Fn(&str, &[u8]) -> Option<T>,
) -> Result<Vec<T>, String> {
    const METADATA_BATCH_CONCURRENCY: usize = 4;
    let unique = dedupe_uris(uris.into_iter());
    if unique.is_empty() {
        return Ok(Vec::new());
    }
    let index_by_uri = build_uri_index(&unique);
    let mut results: Vec<Option<T>> = (0..unique.len()).map(|_| None).collect();
    // Every requested batch must succeed before these rows can be published.
    let chunks = metadata_chunks(&unique, METADATA_BATCH_SIZE);
    let chunks_ref = chunks.as_slice();
    let batches: Vec<Vec<(String, Vec<u8>)>> =
        stream::iter(0..chunks_ref.len())
            .map(|index| fetch_extended_batch(session, chunks_ref[index], kind))
            .buffer_unordered(METADATA_BATCH_CONCURRENCY)
            .try_collect()
            .await?;
    for entries in batches {
        for (entity_uri, payload) in entries {
            let Some(&index) = index_by_uri.get(&entity_uri) else {
                continue;
            };
            results[index] = parse(&entity_uri, &payload);
        }
    }
    Ok(results.into_iter().flatten().collect())
}

struct ResolvedTrack {
    row: TrackRef,
    files: FileIds,
    metadata_files: usize,
}

/// Parses one extended-metadata track payload and captures its direct audio candidates.
fn parse_track_payload(
    entity_uri: &str,
    payload: &[u8],
    policy: &AvailabilityPolicy,
) -> Option<ResolvedTrack> {
    let message = librespot_protocol::metadata::Track::parse_from_bytes(payload).ok()?;
    let uri = SpotifyUri::from_uri(entity_uri).ok()?;
    let track = Track::parse(&message, &uri).ok()?;
    let unavailable_reason = permanent_unavailability(&track, policy);
    let mut reference = track_ref(&track);
    reference.unavailable = unavailable_reason.is_some();
    reference.unavailable_reason = unavailable_reason;
    // Here and nowhere else: this is the one point where a track's file ids
    // exist without a request having been made for them.
    let (files, metadata_files) = remember_track_files(&reference.id, &track);
    Some(ResolvedTrack { row: reference, files, metadata_files })
}

fn parse_album(entity_uri: &str, payload: &[u8]) -> Option<Album> {
    let message = librespot_protocol::metadata::Album::parse_from_bytes(payload).ok()?;
    let uri = SpotifyUri::from_uri(entity_uri).ok()?;
    Album::parse(&message, &uri).ok()
}

fn parse_album_payload(entity_uri: &str, payload: &[u8]) -> Option<AlbumRef> {
    parse_album(entity_uri, payload).map(|album| album_ref(&album))
}

/// Resolves deduplicated track URIs in first-appearance order via extended-metadata.
pub async fn fetch_tracks<'a>(
    session: &Session,
    uris: impl IntoIterator<Item = &'a SpotifyUri>,
) -> Result<Vec<TrackRef>, String> {
    let policy = AvailabilityPolicy::for_session(session);
    Ok(fetch_tracks_with_policy(session, uris, &policy).await?
        .into_iter().map(|track| track.row).collect())
}

async fn fetch_tracks_with_policy<'a>(
    session: &Session,
    uris: impl IntoIterator<Item = &'a SpotifyUri>,
    policy: &AvailabilityPolicy,
) -> Result<Vec<ResolvedTrack>, String> {
    let mut tracks = fetch_extended(
        session,
        uris,
        ExtensionKind::TRACK_V4,
        |entity_uri, payload| parse_track_payload(entity_uri, payload, policy),
    ).await?;
    let Some(cache) = session.cache().cloned().filter(|_| !tracks.is_empty()) else {
        return Ok(tracks);
    };
    tokio::task::spawn_blocking(move || {
        let mut hits = Vec::new();
        librespot_audio::with_cached_files(&cache, |known| {
            for track in &mut tracks {
                let files = &track.files[..track.metadata_files];
                if let Some(file_id) = files
                    .iter()
                    .copied()
                    .find(|file_id| file_present(known, &cache, *file_id))
                {
                    track.row.cached = true;
                    hits.push((track.row.id.clone(), file_id));
                } else {
                    track.row.cached = false;
                }
            }
        });
        for (id, file_id) in hits {
            crate::cache_index::record(&id, file_id);
        }
        tracks
    }).await.map_err(|error| format!("track cache lookup failed: {error}"))
}

/// Resolves an explicitly opened song without fetching recommendations.
pub async fn track_browse(session: &Session, id: &str) -> Result<TrackRef, String> {
    let uri = spotify_uri("track", id)?;
    fetch_tracks(session, [&uri])
        .await?
        .into_iter()
        .find(|track| track.id == id)
        .ok_or_else(|| "This song is no longer available on Spotify.".to_owned())
}

fn show_ref(show: &Show) -> ShowRef {
    ShowRef {
        id: id_of(&show.id),
        uri: uri_of(&show.id),
        name: show.name.clone(),
        publisher: show.publisher.clone(),
        description: show.description.clone(),
        cover_url: cover_url(&show.covers).unwrap_or_default(),
    }
}

fn episode_ref(episode: &Episode, show_id: String, policy: &AvailabilityPolicy) -> EpisodeRef {
    use librespot_metadata::audio::file::AudioFileFormat as Format;
    let playable_audio = episode.audio.keys().any(|format| matches!(
        format,
        Format::OGG_VORBIS_96 | Format::OGG_VORBIS_160 | Format::OGG_VORBIS_320
            | Format::MP3_96 | Format::MP3_160 | Format::MP3_256 | Format::MP3_320
    ));
    let now = librespot_core::date::Date::now_utc();
    let unavailable_reason = if episode.duration <= 0 {
        Some("Episode has no playable duration".to_owned())
    } else if episode.is_audiobook_chapter {
        Some("Audiobook chapters are not podcast episodes".to_owned())
    } else if policy.filter_explicit && episode.is_explicit {
        Some("Explicit episodes are filtered for this account".to_owned())
    } else if !episode.availability.is_empty()
        && episode.availability.iter().all(|availability| now < availability.start)
    {
        Some(RELEASE_EMBARGO_REASON.to_owned())
    } else if let Some(reason) = country_unavailability(&episode.restrictions, policy) {
        Some(reason)
    } else if playable_audio {
        None
    } else if !episode.videos.is_empty() {
        Some("Video-only episodes cannot be played as audio".to_owned())
    } else if !episode.external_url.is_empty() {
        Some("Externally hosted episode has no Spotify audio".to_owned())
    } else {
        Some("Episode has no supported Spotify audio".to_owned())
    };
    let id = id_of(&episode.id);
    let uri = uri_of(&episode.id);
    let cover_url = cover_url(&episode.covers);
    let duration_ms = u32::try_from(episode.duration).unwrap_or_default();
    let track = TrackRef {
        id,
        uri,
        name: episode.name.clone(),
        artist_names: vec![episode.show_name.clone()],
        album_id: show_id.clone(),
        album_name: episode.show_name.clone(),
        cover_url: cover_url.unwrap_or_default(),
        duration_ms,
        unavailable: unavailable_reason.is_some(),
        unavailable_reason,
        ..TrackRef::default()
    };
    EpisodeRef {
        show_id,
        show_name: episode.show_name.clone(),
        description: episode.description.clone(),
        published_at: (episode.publish_time.as_timestamp_ms() > 0)
            .then(|| episode.publish_time.as_timestamp_ms()),
        track,
    }
}

fn parse_episode_payload(entity_uri: &str, payload: &[u8], policy: &AvailabilityPolicy) -> Option<EpisodeRef> {
    let message = librespot_protocol::metadata::Episode::parse_from_bytes(payload).ok()?;
    let uri = SpotifyUri::from_uri(entity_uri).ok()?;
    let episode = Episode::parse(&message, &uri).ok()?;
    let show_id = message.show.gid.as_deref()
        .and_then(|gid| SpotifyId::from_raw(gid).ok())
        .and_then(|id| id.to_base62().ok())
        .unwrap_or_default();
    // Episode audio is temporary-only; an old file on disk is not an offline
    // playback source and must not produce a Downloaded badge.
    Some(episode_ref(&episode, show_id, policy))
}

pub async fn episode_browse(session: &Session, id: &str) -> Result<EpisodeRef, String> {
    let uri = spotify_uri("episode", id)?;
    let policy = AvailabilityPolicy::for_session(session);
    fetch_extended(
        session,
        [&uri],
        ExtensionKind::EPISODE_V4,
        |uri, payload| parse_episode_payload(uri, payload, &policy),
    )
    .await?
    .into_iter()
    .next()
    .ok_or_else(|| "This podcast episode is not available on Spotify.".to_owned())
}

/// Library rows for saved podcasts (audiobooks excluded).
pub(crate) async fn library_shows(session: &Session, uris: &[String]) -> Result<Vec<ShowRef>, String> {
    let parsed: Vec<SpotifyUri> = uris.iter().filter_map(|uri| SpotifyUri::from_uri(uri).ok()).collect();
    fetch_extended(session, parsed.iter(), ExtensionKind::SHOW_V4, |uri, payload| {
        let message = librespot_protocol::metadata::Show::parse_from_bytes(payload).ok()?;
        let show = Show::parse(&message, &SpotifyUri::from_uri(uri).ok()?).ok()?;
        if show.is_audiobook {
            return None;
        }
        let small = show.covers.iter()
            .find(|image| image.size == librespot_metadata::image::ImageSize::SMALL)
            .and_then(|image| image.id.to_base16().ok())
            .map(|hex| format!("{COVER_BASE}{hex}"));
        Some(ShowRef {
            id: id_of(&show.id),
            uri: uri_of(&show.id),
            name: show.name,
            publisher: show.publisher,
            description: String::new(),
            cover_url: small.or_else(|| cover_url(&show.covers)).unwrap_or_default(),
        })
    })
    .await
}

pub async fn show_browse(session: &Session, id: &str) -> Result<ShowBrowse, String> {
    let uri = spotify_uri("show", id)?;
    let show: Show = spclient_read(|| Show::get(session, &uri))
        .await
        .map_err(|error| format!("show fetch of {uri} failed: {error}"))?;
    if show.is_audiobook {
        return Err("Audiobooks are not podcast shows".to_owned());
    }
    let mut seen = HashSet::with_capacity(show.episodes.len());
    Ok(ShowBrowse {
        show: show_ref(&show),
        episode_ids: show.episodes.iter().filter(|uri| seen.insert(*uri)).map(id_of).collect(),
    })
}

pub async fn show_episodes(session: &Session, id: &str, ids: &[String]) -> Result<Vec<EpisodeRef>, String> {
    let uris: Vec<_> = ids.iter().map(|id| spotify_uri("episode", id)).collect::<Result<_, _>>()?;
    let policy = AvailabilityPolicy::for_session(session);
    let mut episodes = fetch_extended(
        session,
        uris.iter(),
        ExtensionKind::EPISODE_V4,
        |uri, payload| parse_episode_payload(uri, payload, &policy),
    )
    .await?;
    for episode in &mut episodes {
        episode.show_id = id.to_owned();
        episode.track.album_id = id.to_owned();
    }
    Ok(episodes)
}

#[derive(Deserialize)]
struct PrivateProfileJson {
    name: String,
    #[serde(default)]
    image_url: Option<String>,
}

#[derive(Deserialize)]
struct PrivateProfilePlaylistsJson {
    public_playlists: Vec<PrivateProfilePlaylistJson>,
}

#[derive(Deserialize)]
struct PrivateProfilePlaylistJson {
    uri: String,
    name: String,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    owner_uri: Option<String>,
    #[serde(default)]
    owner_name: Option<String>,
}

fn parse_user_profile(payload: &[u8], username: &str) -> Result<UserProfile, String> {
    let parsed: PrivateProfileJson = serde_json::from_slice(payload)
        .map_err(|error| format!("unparseable private user profile: {error}"))?;
    if parsed.name.trim().is_empty() {
        return Err("private user profile did not supply a display name".to_owned());
    }
    Ok(UserProfile {
        username: username.to_owned(),
        name: parsed.name,
        image_url: parsed.image_url.filter(|url| url.starts_with("https://")),
        playlists: Vec::new(),
    })
}

fn profile_artwork_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if let Some(id) = raw.strip_prefix("spotify:image:") {
        return (id.len() == 40 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| format!("{COVER_BASE}{id}"));
    }
    let url = url::Url::parse(raw).ok()?;
    (url.scheme() == "https" && url.host_str().is_some()
        && url.username().is_empty() && url.password().is_none())
        .then(|| raw.to_owned())
}

fn parse_profile_playlists(payload: &[u8], username: &str, name: &str) -> Result<(Vec<PlaylistRef>, usize), String> {
    let value: serde_json::Value = serde_json::from_slice(payload)
        .map_err(|error| format!("unparseable private profile public playlists: {error}"))?;
    let object = value.as_object()
        .ok_or("private profile public playlists response is not an object")?;
    // Empty repeated protobuf fields can be omitted. The independent
    // private-profile client also defaults an omitted public_playlists to [].
    // Accept only the empty object; unknown/error objects must not look empty.
    if object.is_empty() {
        return Ok((Vec::new(), 0));
    }
    if object.contains_key("error") || object.contains_key("errors") {
        return Err("private profile public playlists returned an error object".to_owned());
    }
    let parsed: PrivateProfilePlaylistsJson = serde_json::from_value(value)
        .map_err(|error| format!("unparseable private profile public playlists: {error}"))?;
    let row_count = parsed.public_playlists.len();
    let playlists = parsed.public_playlists.into_iter().filter_map(|item| {
        let SpotifyUri::Playlist { id, .. } = SpotifyUri::from_uri(&item.uri).ok()? else {
            return None;
        };
        let owner_id = item.owner_uri.as_deref()
            .and_then(|uri| uri.strip_prefix("spotify:user:"))
            .filter(|user| !user.is_empty())
            .unwrap_or(username).to_owned();
        let owner = item.owner_name.filter(|owner| !owner.trim().is_empty())
            .unwrap_or_else(|| if owner_id == username && !name.is_empty() { name.to_owned() } else { owner_id.clone() });
        (!item.name.trim().is_empty()).then_some(PlaylistRef {
            id: id.to_base62().ok()?,
            uri: item.uri,
            name: item.name,
            owner,
            owner_id,
            cover_url: item.image_url.as_deref().and_then(profile_artwork_url).unwrap_or_default(),
            ..PlaylistRef::default()
        })
    }).collect();
    Ok((playlists, row_count))
}

pub(crate) fn profile_username_path(username: &str) -> Result<String, String> {
    if username.is_empty() || username.len() > 256 || matches!(username, "." | "..")
        || username.chars().any(char::is_control)
    {
        return Err("invalid Spotify username".to_owned());
    }
    // Form encoding escapes path delimiters too, but a path needs %20, not +.
    Ok(url::form_urlencoded::byte_serialize(username.as_bytes())
        .map(|part| if part == "+" { "%20" } else { part })
        .collect())
}

/// Artwork/header facts shared with rootlist and playlist browsing, scoped per account.
const PROFILE_PLAYLIST_METADATA_TTL: Duration = Duration::from_secs(300);
const PROFILE_PLAYLIST_HEADER_CONCURRENCY: usize = 4;
const PROFILE_PLAYLIST_COVER_TRACKS: usize = 4;
static PROFILE_PLAYLIST_REQUESTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(PROFILE_PLAYLIST_HEADER_CONCURRENCY));

#[derive(Clone)]
struct PlaylistMetadataEntry {
    header: bool,
    playlist: PlaylistRef,
}

static PLAYLIST_METADATA: LazyLock<Mutex<BoundedCache<(String, String), PlaylistMetadataEntry>>> =
    LazyLock::new(|| {
        Mutex::new(BoundedCache::new(MAX_PLAYLISTS, |_| {
            Some(PROFILE_PLAYLIST_METADATA_TTL)
        }))
    });

static PLAYLIST_METADATA_PENDING: LazyLock<Singleflight<(String, String)>> =
    LazyLock::new(Singleflight::new);

async fn resolve_playlist_metadata(session: &Session, playlist: &PlaylistRef) -> Result<PlaylistRef, String> {
    let user = session.username();
    let key = (user.clone(), playlist.id.clone());
    let pending = PLAYLIST_METADATA_PENDING.acquire(&key, "playlist artwork requests are unavailable")?;
    let _request = pending.lock().await;
    if let Some(metadata) = PLAYLIST_METADATA
        .lock()
        .map_err(|_| "playlist artwork metadata cache is unavailable")?
        .get_ref(&key, Instant::now())
        .filter(|entry| entry.header)
        .map(|entry| entry.playlist.clone())
    {
        return Ok(metadata);
    }
    let _permit = PROFILE_PLAYLIST_REQUESTS.acquire().await
        .map_err(|_| "playlist artwork resolver is unavailable")?;
    let endpoint = format!("/playlist/v2/playlist/{}?from=0&length={PROFILE_PLAYLIST_COVER_TRACKS}", playlist.id);
    let body = spclient_read(|| async { session.spclient().request_as_json(&Method::GET, &endpoint, None, None).await }).await
        .map_err(|error| format!("playlist artwork GET {endpoint} failed: {error}"))?;
    let mut metadata = parse_profile_playlist_header(&body, playlist)?;
    if metadata.cover_url.is_empty() && metadata.tracks_total != 0 {
        let uris = profile_cover_track_uris(&body)?;
        let tracks = fetch_tracks(session, uris.iter()).await?;
        let expected = uris.iter().enumerate()
            .filter(|(index, uri)| !uris[..*index].contains(uri)).count();
        if tracks.len() != expected {
            return Err(format!("playlist cover sample for {} has unresolved track metadata", playlist.id));
        }
        metadata.cover_urls = playlist_track_cover_urls(&tracks);
    }
    remember_playlist_metadata(&user, metadata.clone(), true);
    Ok(metadata)
}

pub async fn playlist_covers_browse(session: &Session, mut playlists: Vec<PlaylistRef>) -> Result<Vec<PlaylistRef>, String> {
    if playlists.len() > 32 {
        return Err("at most 32 visible playlist covers may be requested at once".to_owned());
    }
    enrich_profile_playlists(session, &mut playlists).await?;
    Ok(playlists)
}

fn remember_playlist_metadata(user: &str, playlist: PlaylistRef, header: bool) {
    let Ok(mut cache) = PLAYLIST_METADATA.lock() else { return };
    let key = (user.to_owned(), playlist.id.clone());
    let now = Instant::now();
    // Undecorated rootlist rows must not erase recently resolved header facts.
    if !header && cache.get_ref(&key, now).is_some_and(|entry| entry.header) {
        return;
    }
    cache.insert_at(key, PlaylistMetadataEntry { header, playlist }, now);
}

fn enrich_profile_playlist(playlist: &mut PlaylistRef, metadata: &PlaylistRef) {
    if playlist.cover_url.is_empty() {
        playlist.cover_url.clone_from(&metadata.cover_url);
    }
    if playlist.cover_urls.is_empty() {
        playlist.cover_urls.clone_from(&metadata.cover_urls);
    }
    if playlist.description.is_empty() {
        playlist.description.clone_from(&metadata.description);
    }
    if playlist.tracks_total == 0 {
        playlist.tracks_total = metadata.tracks_total;
    }
    if !metadata.owner_id.is_empty() {
        if playlist.owner_id != metadata.owner_id {
            playlist.owner_id.clone_from(&metadata.owner_id);
            playlist.owner.clone_from(&metadata.owner);
        } else if playlist.owner.is_empty() || playlist.owner == playlist.owner_id {
            playlist.owner.clone_from(&metadata.owner);
        }
    }
}

#[derive(Deserialize)]
struct PlaylistHeaderJson {
    attributes: PlaylistHeaderAttributesJson,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    length: Option<u32>,
    #[serde(default, rename = "ownerUsername")]
    owner_username: String,
}

#[derive(Deserialize)]
struct PlaylistHeaderAttributesJson {
    #[serde(flatten)]
    artwork: RootlistAttributesJson,
    #[serde(default)]
    description: Option<String>,
}

fn parse_profile_playlist_header(payload: &[u8], reference: &PlaylistRef) -> Result<PlaylistRef, String> {
    let header: PlaylistHeaderJson = serde_json::from_slice(payload)
        .map_err(|error| format!("unparseable playlist artwork header for {}: {error}", reference.id))?;
    let owner_id = if header.owner_username.is_empty() {
        reference.owner_id.clone()
    } else {
        header.owner_username.clone()
    };
    let owner = if header.owner_username.is_empty() || header.owner_username == reference.owner_id {
        reference.owner.clone()
    } else {
        owner_id.clone()
    };
    Ok(PlaylistRef {
        id: reference.id.clone(),
        uri: reference.uri.clone(),
        name: reference.name.clone(),
        snapshot_id: header.revision.as_deref().and_then(protobuf_revision).unwrap_or_default(),
        owner,
        owner_id,
        description: header.attributes.description.as_deref().and_then(playlist_description).unwrap_or_default(),
        cover_url: rootlist_cover(&header.attributes.artwork)
            .as_deref().and_then(profile_artwork_url).unwrap_or_default(),
        tracks_total: header.length.unwrap_or(0),
        ..PlaylistRef::default()
    })
}

async fn enrich_profile_playlists(session: &Session, playlists: &mut [PlaylistRef]) -> Result<(), String> {
    let user = session.username();
    let mut unresolved = Vec::new();
    {
        let cache = PLAYLIST_METADATA.lock()
            .map_err(|_| "playlist artwork metadata cache is unavailable")?;
        let now = Instant::now();
        for (index, playlist) in playlists.iter_mut().enumerate() {
            let cached = cache.get_ref(&(user.clone(), playlist.id.clone()), now);
            if let Some(entry) = cached {
                enrich_profile_playlist(playlist, &entry.playlist);
            }
            if playlist.cover_url.is_empty() && playlist.cover_urls.is_empty()
                && !cached.is_some_and(|entry| entry.header)
            {
                unresolved.push((index, playlist.clone()));
            }
        }
    }
    let resolved: Vec<(usize, PlaylistRef)> = stream::iter(unresolved)
        .map(|(index, playlist)| {
            async move {
                let metadata = resolve_playlist_metadata(session, &playlist).await?;
                Ok::<_, String>((index, metadata))
            }
        })
        .buffer_unordered(PROFILE_PLAYLIST_HEADER_CONCURRENCY)
        .try_collect().await?;
    for (index, metadata) in resolved {
        enrich_profile_playlist(&mut playlists[index], &metadata);
    }
    Ok(())
}

fn profile_cover_track_uris(payload: &[u8]) -> Result<Vec<SpotifyUri>, String> {
    #[derive(Deserialize)]
    struct Sample {
        contents: Items<RootlistItemJson>,
    }
    let sample: Sample = serde_json::from_slice(payload)
        .map_err(|error| format!("unparseable profile playlist cover sample: {error}"))?;
    Ok(sample.contents.items.into_iter().take(PROFILE_PLAYLIST_COVER_TRACKS)
        .filter_map(|item| SpotifyUri::from_uri(item.uri.as_deref()?).ok())
        .filter(|uri| matches!(uri, SpotifyUri::Track { .. }))
        .collect())
}

fn playlist_track_cover_urls(tracks: &[TrackRef]) -> Vec<String> {
    let mut urls = Vec::with_capacity(PROFILE_PLAYLIST_COVER_TRACKS);
    for track in tracks {
        let url = &track.cover_url;
        if url.is_empty() || urls.contains(url) {
            continue;
        }
        urls.push(url.clone());
        if urls.len() == PROFILE_PLAYLIST_COVER_TRACKS {
            break;
        }
    }
    urls
}

static PROFILE_HEADERS: LazyLock<Mutex<BoundedCache<(String, String), UserProfile>>> =
    LazyLock::new(|| {
        Mutex::new(BoundedCache::new(64, |_| {
            Some(PROFILE_PLAYLIST_METADATA_TTL)
        }))
    });

static PROFILE_HEADERS_PENDING: LazyLock<Singleflight<(String, String)>> =
    LazyLock::new(Singleflight::new);

async fn user_profile_header(session: &Session, username: &str) -> Result<UserProfile, String> {
    let encoded = profile_username_path(username)?;
    let key = (session.username(), username.to_owned());
    if let Some(profile) = PROFILE_HEADERS
        .lock()
        .map_err(|_| "profile header cache is unavailable")?
        .get(&key)
    {
        return Ok(profile);
    }
    let pending = PROFILE_HEADERS_PENDING.acquire(&key, "profile header requests are unavailable")?;
    let _request = pending.lock().await;
    if let Some(profile) = PROFILE_HEADERS
        .lock()
        .map_err(|_| "profile header cache is unavailable")?
        .get(&key)
    {
        return Ok(profile);
    }
    let payload = spclient_read(|| async {
        session.spclient().get_user_profile(&encoded, Some(0), Some(0)).await
    })
    .await
    .map_err(|error| format!("private user profile request failed: {error}"))?;
    let profile = parse_user_profile(&payload, username)?;
    if let Ok(mut cache) = PROFILE_HEADERS.lock() {
        cache.insert(key, profile.clone());
    }
    Ok(profile)
}

pub async fn user_profile_browse(
    session: &Session,
    username: &str,
    known_playlists: &[PlaylistRef],
) -> Result<UserProfile, String> {
    let encoded = profile_username_path(username)?;
    let mut profile = user_profile_header(session, username).await?;
    let user = session.username();
    for playlist in known_playlists {
        if !playlist.cover_url.is_empty() || !playlist.cover_urls.is_empty() {
            remember_playlist_metadata(&user, playlist.clone(), false);
        }
    }
    // Current profiles may omit the total count. Read the dedicated route
    // until an empty page, advancing by raw rows even if the server caps a
    // page below the requested size or a row is not an openable playlist.
    const PAGE_SIZE: usize = 100;
    let mut offset = 0;
    loop {
        let endpoint = format!(
            "/user-profile-view/v3/profile/{encoded}/playlists?offset={offset}&limit={PAGE_SIZE}&market=from_token"
        );
        let body = spclient_read(|| async { session.spclient().request_as_json(&Method::GET, &endpoint, None, None).await }).await
            .map_err(|error| format!("private profile public playlists request failed: {error}"))?;
        let (page, row_count) = parse_profile_playlists(&body, username, &profile.name)
            .map_err(|error| {
                // Response field names only, never field values or credentials.
                let shape = match serde_json::from_slice::<serde_json::Value>(&body) {
                    Ok(serde_json::Value::Object(object)) => format!(
                        "top-level keys: [{}]", object.keys().cloned().collect::<Vec<_>>().join(", ")
                    ),
                    Ok(_) => "non-object JSON".to_owned(),
                    Err(_) => "invalid JSON".to_owned(),
                };
                format!("private profile public playlists GET {endpoint} at offset {offset}: {error}; {shape}")
            })?;
        if row_count == 0 {
            break;
        }
        profile.playlists.extend(page);
        offset += row_count;
        if offset > MAX_PLAYLISTS {
            return Err(format!("profile public playlists exceeded the {MAX_PLAYLISTS}-row browse limit"));
        }
    }
    enrich_profile_playlists(session, &mut profile.playlists).await?;
    Ok(profile)
}

/// Playlist item attributes carry the only trustworthy "added" timestamp.
/// A protobuf default of zero means the field was absent, not January 1970,
/// so it must remain missing in the browse payload.
fn playlist_added_at(timestamp_ms: i64) -> Option<i64> {
    (timestamp_ms > 0).then_some(timestamp_ms)
}

/// Maps resolved track metadata back onto playlist items while preserving the
/// source order and duplicates. Extended metadata itself deduplicates requests,
/// so the playlist layer has to restore those source positions afterwards.
fn playlist_tracks_from_resolved<'a>(
    items: &[(SpotifyUri, Option<i64>)],
    resolved: impl IntoIterator<Item = &'a TrackRef>,
) -> Vec<TrackRef> {
    let by_uri: HashMap<&str, &TrackRef> = resolved
        .into_iter()
        .map(|track| (track.uri.as_str(), track))
        .collect();
    items
        .iter()
        .filter_map(|(uri, added_at)| {
            let mut track = (*by_uri.get(uri_of(uri).as_str())?).clone();
            track.added_at = *added_at;
            Some(track)
        })
        .collect()
}

fn limited_playlist_items(
    items: &[(SpotifyUri, Option<i64>)],
    limit: usize,
) -> Vec<(SpotifyUri, Option<i64>)> {
    items.iter().take(limit).cloned().collect()
}

/// Resolves playlist items while preserving Spotify's item order and
/// duplicates. Extended metadata intentionally deduplicates requests, so the
/// playlist layer maps each item back onto its resolved metadata and attaches
/// that item's own optional added timestamp.
async fn fetch_playlist_tracks(
    session: &Session,
    items: &[(SpotifyUri, Option<i64>)],
    policy: &AvailabilityPolicy,
    memo_key: Option<PlaylistTracksKey>,
) -> Result<(Arc<[TrackRef]>, bool), String> {
    let resolved = fetch_tracks_with_policy(
        session,
        items.iter().filter_map(|(uri, _)| matches!(uri, SpotifyUri::Track { .. }).then_some(uri)),
        policy,
    ).await?;
    let episodes = if items.iter().any(|(uri, _)| matches!(uri, SpotifyUri::Episode { .. })) {
        fetch_extended(
            session,
            items.iter().filter_map(|(uri, _)| matches!(uri, SpotifyUri::Episode { .. }).then_some(uri)),
            ExtensionKind::EPISODE_V4,
            |uri, payload| parse_episode_payload(uri, payload, policy),
        ).await?
    } else {
        Vec::new()
    };
    let rows = playlist_tracks_from_resolved(
        items,
        resolved.iter().map(|track| &track.row).chain(episodes.iter().map(|episode| &episode.track)),
    ).into();
    let standing = remember_playlist_tracks(
        &PLAYLIST_TRACKS_CACHE, memo_key, items, &rows,
        resolved.into_iter().map(|track| (track.row.id, track.files)),
    );
    Ok((rows, standing))
}

/// Resolves only the first `limit` source items. This is used for compact
/// artist-page shelves so a large playlist never causes a full-list metadata
/// request merely to render ten rows.
async fn fetch_playlist_tracks_limited(
    session: &Session,
    items: &[(SpotifyUri, Option<i64>)],
    limit: usize,
) -> Result<Vec<TrackRef>, String> {
    let limited = limited_playlist_items(items, limit);
    let resolved = fetch_tracks(session, limited.iter().map(|(uri, _)| uri)).await?;
    Ok(playlist_tracks_from_resolved(&limited, &resolved))
}

// ---------------------------------------------------------------------------
// radio and playlist recommendations
// ---------------------------------------------------------------------------

const MAX_RADIO_RECOMMENDATIONS: usize = 50;
const APOLLO_REQUEST_COUNT: usize = 50;

enum InspiredBySource {
    Tracks(Vec<SpotifyUri>),
    Playlist(SpotifyUri),
}
enum RadioSeed {
    Track(SpotifyUri),
    Artist(SpotifyUri),
}

/// The frontend keeps one `radio` route and prefixes artist seeds so the
/// command/model stay shared without making a track id ambiguous.
fn parse_radio_seed(raw: &str) -> Result<RadioSeed, String> {
    if let Some(id) = raw.strip_prefix("artist:") {
        let uri = SpotifyUri::from_uri(&format!("spotify:artist:{id}"))
            .map_err(|error| format!("invalid radio seed artist id: {error}"))?;
        if !matches!(uri, SpotifyUri::Artist { .. }) {
            return Err("radio seed artist id was not an artist URI".to_owned());
        }
        return Ok(RadioSeed::Artist(uri));
    }
    track_uri(&format!("spotify:track:{raw}"))
        .map(RadioSeed::Track)
        .ok_or_else(|| "invalid radio seed track id".to_owned())
}

fn track_uri(raw: &str) -> Option<SpotifyUri> {
    let uri = SpotifyUri::from_uri(raw).ok()?;
    matches!(uri, SpotifyUri::Track { .. }).then_some(uri)
}

fn playlist_uri_in_json(value: &serde_json::Value) -> Option<SpotifyUri> {
    match value {
        serde_json::Value::String(raw) => {
            let uri = SpotifyUri::from_uri(raw).ok()?;
            matches!(uri, SpotifyUri::Playlist { .. }).then_some(uri)
        }
        serde_json::Value::Array(items) => items.iter().find_map(playlist_uri_in_json),
        serde_json::Value::Object(fields) => fields.values().find_map(playlist_uri_in_json),
        _ => None,
    }
}

/// The inspired-by service has shipped two JSON shapes: ranked track URIs in
/// `mediaItems`, and an envelope containing a playlist URI. Unknown fields and
/// malformed media items are ignored; a usable source is still required.
fn parse_inspired_by(bytes: &[u8]) -> Result<InspiredBySource, String> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid inspired-by JSON: {error}"))?;
    let tracks = value
        .get("mediaItems")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("uri").and_then(serde_json::Value::as_str))
        .filter_map(track_uri)
        .collect::<Vec<_>>();
    if !tracks.is_empty() {
        return Ok(InspiredBySource::Tracks(tracks));
    }
    playlist_uri_in_json(&value)
        .map(InspiredBySource::Playlist)
        .ok_or_else(|| "inspired-by response carried neither tracks nor a playlist".to_owned())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ApolloResponse {
    tracks: Vec<ApolloTrack>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ApolloTrack {
    original_gid: Option<String>,
    uri: Option<String>,
}

fn apollo_gid_uri(raw: &str) -> Option<SpotifyUri> {
    if let Some(uri) = track_uri(raw) {
        return Some(uri);
    }
    let id = match raw.len() {
        22 => SpotifyId::from_base62(raw).ok()?,
        32 => SpotifyId::from_base16(raw)
            .or_else(|_| SpotifyId::from_base16(&raw.to_ascii_lowercase()))
            .ok()?,
        _ => return None,
    };
    Some(SpotifyUri::Track { id })
}

/// Accepts both the current `original_gid` spelling and the older full `uri`.
/// Invalid/non-track rows are skipped individually.
fn parse_apollo_tracks(bytes: &[u8]) -> Result<Vec<SpotifyUri>, String> {
    let response: ApolloResponse = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid radio-Apollo JSON: {error}"))?;
    Ok(response
        .tracks
        .into_iter()
        .filter_map(|track| {
            track
                .original_gid
                .as_deref()
                .and_then(apollo_gid_uri)
                .or_else(|| track.uri.as_deref().and_then(track_uri))
        })
        .collect())
}

fn ranked_radio_tracks(seed: TrackRef, recommendations: Vec<TrackRef>) -> Vec<TrackRef> {
    let mut seen = HashSet::with_capacity(recommendations.len().min(MAX_RADIO_RECOMMENDATIONS) + 1);
    seen.insert(seed.id.clone());
    let mut tracks = Vec::with_capacity(recommendations.len().min(MAX_RADIO_RECOMMENDATIONS) + 1);
    tracks.push(seed);
    tracks.extend(
        recommendations
            .into_iter()
            .filter(|track| seen.insert(track.id.clone()))
            .take(MAX_RADIO_RECOMMENDATIONS),
    );
    tracks
}

async fn track_radio_browse(
    session: &Session,
    seed_uri: SpotifyUri,
) -> Result<RadioBrowse, String> {
    let bytes = spclient_read(|| async { session.spclient().get_radio_for_track(&seed_uri).await }).await
        .map_err(|error| format!("inspired-by fetch for {seed_uri} failed: {error}"))?;
    let source = parse_inspired_by(&bytes)?;

    let (recommendation_uris, cover_url) = match source {
        InspiredBySource::Tracks(uris) => (uris, None),
        InspiredBySource::Playlist(uri) => {
            let playlist: Playlist = spclient_read(|| Playlist::get(session, &uri)).await.map_err(|error| format!("{} fetch failed: {error}", "radio playlist"))?;
            let cover_url = playlist_attributes_cover(&playlist.attributes);
            let recommendation_uris = playlist
                .contents
                .items
                .iter()
                .map(|item| item.id.clone())
                .collect();
            (recommendation_uris, cover_url)
        }
    };
    let seed_id = id_of(&seed_uri);
    let candidates = dedupe_uris(recommendation_uris.iter())
        .into_iter()
        .filter(|candidate| id_of(candidate) != seed_id)
        .take(MAX_RADIO_RECOMMENDATIONS);
    let mut uris = Vec::with_capacity(MAX_RADIO_RECOMMENDATIONS + 1);
    uris.push(seed_uri);
    uris.extend(candidates);

    // Resolve the complete bounded context together: 51 URIs means exactly
    // two existing 40-URI metadata batches, rather than a one-track seed batch
    // followed by two recommendation batches.
    let mut resolved = fetch_tracks(session, uris.iter()).await?;
    if resolved.first().map(|track| track.id.as_str()) != Some(seed_id.as_str()) {
        return Err("radio seed metadata was unavailable".to_owned());
    }
    let seed = resolved.remove(0);
    let tracks = ranked_radio_tracks(seed.clone(), resolved);
    Ok(RadioBrowse {
        seed,
        tracks,
        seed_kind: "track".to_owned(),
        seed_artist: None,
        cover_url,
    })
}

/// Artist radio uses the Apollo station context directly. Its first resolved
/// station item is the playable seed, preserving server rank while the artist
/// reference supplies the route label.
async fn artist_radio_browse(
    session: &Session,
    artist_uri: SpotifyUri,
) -> Result<RadioBrowse, String> {
    let artist: Artist = spclient_read(|| Artist::get(session, &artist_uri))
        .await
        .map_err(|error| format!("artist radio artist fetch of {artist_uri} failed: {error}"))?;
    let artist_id = id_of(&artist_uri);
    let context = format!("spotify:station:artist:{artist_id}");
    let bytes = spclient_read(|| async { session.spclient().get_apollo_station("stations",
    &context,
    Some(APOLLO_REQUEST_COUNT),
    Vec::new(),
    false,).await }).await
        .map_err(|error| format!("artist radio for {context} failed: {error}"))?;
    let candidates = parse_apollo_tracks(&bytes)?;
    let candidates = dedupe_uris(candidates.iter())
        .into_iter()
        .take(MAX_RADIO_RECOMMENDATIONS);
    let uris = candidates.collect::<Vec<_>>();
    let mut resolved = fetch_tracks(session, uris.iter()).await?;
    if resolved.is_empty() {
        return Err("artist radio returned no playable tracks".to_owned());
    }
    let seed = resolved.remove(0);
    let tracks = ranked_radio_tracks(seed.clone(), resolved);
    let cover_url = artist_portrait(&artist).unwrap_or_default();
    let seed_artist = ArtistRef {
        id: artist_id,
        uri: uri_of(&artist.id),
        name: artist.name,
        cover_url,
    };
    Ok(RadioBrowse {
        seed,
        tracks,
        seed_kind: "artist".to_owned(),
        seed_artist: Some(seed_artist),
        cover_url: None,
    })
}

/// Song and artist radio share one route/model but use distinct server
/// contexts. Neither browse path starts playback; the client owns that action.
pub async fn radio_browse(session: &Session, id: &str) -> Result<RadioBrowse, String> {
    match parse_radio_seed(id)? {
        RadioSeed::Track(uri) => track_radio_browse(session, uri).await,
        RadioSeed::Artist(uri) => artist_radio_browse(session, uri).await,
    }
}

/// Manual/lazy recommendations for a playlist. This is deliberately not
/// called by `playlist_browse`: merely opening a playlist must not touch
/// radio-Apollo.
pub async fn playlist_recommendations_browse(
    session: &Session,
    id: &str,
) -> Result<PlaylistRecommendations, String> {
    let uri = playlist_uri(id)?;
    let playlist: Playlist = spclient_read(|| Playlist::get(session, &uri)).await.map_err(|error| format!("{} fetch failed: {error}", "playlist"))?;
    let existing: HashSet<String> = playlist
        .contents
        .items
        .iter()
        .map(|item| id_of(&item.id))
        .collect();
    let bytes = spclient_read(|| async { session.spclient().get_apollo_station("stations",
    &format!("spotify:station:playlist:{id}"),
    Some(APOLLO_REQUEST_COUNT),
    Vec::new(),
    false,).await }).await
        .map_err(|error| format!("playlist recommendations for {id} failed: {error}"))?;
    let candidates = parse_apollo_tracks(&bytes)?;
    let candidates = dedupe_uris(candidates.iter())
        .into_iter()
        .filter(|candidate| !existing.contains(&id_of(candidate)))
        .take(APOLLO_REQUEST_COUNT)
        .collect::<Vec<_>>();
    let tracks = fetch_tracks(session, &candidates).await?;
    Ok(PlaylistRecommendations {
        playlist_id: id.to_owned(),
        tracks,
    })
}

// ---------------------------------------------------------------------------
// playlist library (rootlist)
// ---------------------------------------------------------------------------


#[derive(Default, Deserialize)]
#[serde(default)]
struct RootlistItemJson {
    uri: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RootlistMetaItemJson {
    revision: Option<String>,
    length: Option<i64>,
    #[serde(rename = "ownerUsername")]
    owner_username: Option<String>,
    attributes: Option<RootlistAttributesJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RootlistAttributesJson {
    name: Option<String>,
    picture: Option<String>,
    #[serde(rename = "pictureSize")]
    picture_size: Vec<UrlJson>,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

fn decode_base64_nonempty(encoded: &str) -> Option<Vec<u8>> {
    if encoded.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(encoded))
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(encoded))
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

fn protobuf_revision(encoded: &str) -> Option<String> {
    decode_base64_nonempty(encoded).map(|bytes| hex(&bytes))
}

/// Raw base64 `picture` file id wins over `pictureSize` fallback URLs.
fn rootlist_cover(attributes: &RootlistAttributesJson) -> Option<String> {
    if let Some(bytes) = attributes
        .picture
        .as_deref()
        .and_then(decode_base64_nonempty)
    {
        return Some(format!("{COVER_BASE}{}", hex(&bytes)));
    }
    attributes
        .picture_size
        .iter()
        .find_map(|size| size.url.as_deref())
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
}

/// Converts one aligned `items[i]`/`metaItems[i]` pair into a `PlaylistRef`.
/// Non-playlist rows (folders, local rows) and rows without a meta item are
/// skipped.
fn playlist_ref_from_rootlist(
    item: &RootlistItemJson,
    meta: &RootlistMetaItemJson,
) -> Option<PlaylistRef> {
    let raw_uri = item.uri.as_deref()?;
    let parsed = SpotifyUri::from_uri(raw_uri).ok()?;
    let SpotifyUri::Playlist { id, user } = parsed else {
        return None;
    };
    let attributes = meta.attributes.as_ref();
    let owner_id = meta
        .owner_username
        .clone()
        .filter(|owner| !owner.is_empty())
        .or(user)
        .unwrap_or_default();
    Some(PlaylistRef {
        id: id.to_base62().unwrap_or_default(),
        uri: raw_uri.to_owned(),
        name: attributes.and_then(|a| a.name.clone()).unwrap_or_default(),
        snapshot_id: meta.revision.as_deref().and_then(protobuf_revision).unwrap_or_default(),
        owner: owner_id.clone(),
        owner_id,
        cover_url: attributes.and_then(rootlist_cover).unwrap_or_default(),
        tracks_total: meta.length.and_then(|length| u32::try_from(length).ok()).unwrap_or(0),
        ..PlaylistRef::default()
    })
}

fn rootlist_nodes(contents: &serde_json::Value) -> Result<Vec<LibraryNode>, String> {
    let items = contents.get("items").and_then(|v| v.as_array())
        .ok_or("rootlist contents did not contain an items array")?;
    let metas = contents.get("metaItems").and_then(|v| v.as_array())
        .ok_or("rootlist contents did not contain a metaItems array")?;
    if metas.len() != items.len() {
        return Err("rootlist items and metadata have different lengths".to_owned());
    }
    let mut nodes = Vec::with_capacity(items.len());
    let mut folders: Vec<(String, String, Vec<LibraryNode>)> = Vec::new();
    for (item, meta) in items.iter().zip(metas) {
        let uri = item.get("uri").and_then(|value| value.as_str()).filter(|uri| !uri.is_empty())
            .ok_or("rootlist item did not contain a URI")?;
        let raw_item = RootlistItemJson { uri: Some(uri.to_owned()) };
        let raw_meta = RootlistMetaItemJson::deserialize(meta)
            .map_err(|error| format!("invalid rootlist item metadata: {error}"))?;
        let node = if let Some(playlist) = playlist_ref_from_rootlist(&raw_item, &raw_meta) {
            LibraryNode::Playlist { playlist }
        } else if let Some(group) = uri.strip_prefix("spotify:start-group:") {
            let mut parts = group.splitn(2, ':');
            let id = parts.next().unwrap_or_default().to_owned();
            let name = raw_meta.attributes.as_ref().and_then(|a| a.name.clone())
                .unwrap_or_else(|| {
                    parts.next().map(|name| {
                        let encoded = format!("name={name}");
                        url::form_urlencoded::parse(encoded.as_bytes())
                            .next().map(|(_, value)| value.into_owned()).unwrap_or_default()
                    }).unwrap_or_default()
                });
            folders.push((id, name, Vec::new()));
            continue;
        } else if let Some(end_id) = uri.strip_prefix("spotify:end-group:") {
            let (id, name, children) = folders.pop()
                .ok_or("rootlist folder end has no matching start")?;
            if id != end_id {
                return Err("rootlist folder end does not match its opening group".to_owned());
            }
            LibraryNode::Folder { id, name, children }
        } else if uri.starts_with("spotify:folder:") || uri.contains(":folder:") {
            let contents = item.get("contents")
                .or_else(|| item.get("folder").and_then(|folder| folder.get("contents")));
            let children = match contents {
                Some(contents) => {
                    if contents.get("truncated").and_then(|value| value.as_bool()) == Some(true)
                        || raw_meta.length.is_some_and(|length| contents.get("items").and_then(|items| items.as_array())
                            .is_none_or(|items| usize::try_from(length).ok() != Some(items.len())))
                    {
                        return Err(format!("folder {uri} has incomplete child data"));
                    }
                    rootlist_nodes(contents)?
                }
                None if raw_meta.length == Some(0) => Vec::new(),
                None => return Err(format!(
                    "folder {uri} has no child data in this rootlist response"
                )),
            };
            LibraryNode::Folder {
                id: uri.rsplit(':').next().unwrap_or_default().to_owned(),
                name: raw_meta.attributes.and_then(|attributes| attributes.name).unwrap_or_default(),
                children,
            }
        } else if uri.starts_with("spotify:playlist:") || uri.contains(":playlist:") {
            return Err(format!("rootlist contains an invalid playlist URI: {uri}"));
        } else {
            continue;
        };
        if let Some((_, _, children)) = folders.last_mut() {
            children.push(node);
        } else {
            nodes.push(node);
        }
    }
    if !folders.is_empty() {
        return Err("rootlist folder hierarchy ended before its closing group".to_owned());
    }
    Ok(nodes)
}

#[derive(Deserialize)]
struct RootlistPage {
    revision: String,
    length: usize,
    contents: RootlistPageContents,
}

#[derive(Deserialize)]
struct RootlistPageContents {
    #[serde(default)]
    pos: usize,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    items: Vec<serde_json::Value>,
    #[serde(default, rename = "metaItems")]
    meta_items: Vec<serde_json::Value>,
}

#[derive(Default)]
struct RootlistSnapshot {
    revision: Option<Vec<u8>>,
    length: usize,
    items: Vec<serde_json::Value>,
    meta_items: Vec<serde_json::Value>,
}

impl RootlistSnapshot {
    fn append(&mut self, payload: &[u8]) -> Result<bool, String> {
        let page: RootlistPage = serde_json::from_slice(payload)
            .map_err(|error| format!("unparseable rootlist page: {error}"))?;
        let revision = base64::engine::general_purpose::STANDARD.decode(&page.revision)
            .map_err(|error| format!("invalid rootlist revision: {error}"))?;
        if revision.is_empty() {
            return Err("rootlist page has no revision".to_owned());
        }
        if let Some(previous) = &self.revision {
            if previous != &revision || self.length != page.length {
                return Err("rootlist changed while reading its pages".to_owned());
            }
        }
        if page.contents.pos != self.items.len() {
            return Err("rootlist page position does not match its requested offset".to_owned());
        }
        if page.contents.items.len() != page.contents.meta_items.len() {
            return Err("rootlist items and metadata have different lengths".to_owned());
        }
        if page.contents.items.iter().any(|item| item.get("uri").and_then(|uri| uri.as_str()).is_none_or(str::is_empty)) {
            return Err("rootlist page contains an item without a URI".to_owned());
        }
        let next = self.items.len().checked_add(page.contents.items.len())
            .ok_or("rootlist page size overflow")?;
        if next > page.length || next < page.length && page.contents.items.is_empty() {
            return Err("rootlist page ended before the declared rootlist length".to_owned());
        }
        if next == page.length && page.contents.truncated {
            return Err("rootlist page remains truncated at its declared end".to_owned());
        }
        self.revision = Some(revision);
        self.length = page.length;
        self.items.extend(page.contents.items);
        self.meta_items.extend(page.contents.meta_items);
        Ok(next == self.length)
    }

    fn into_nodes(self) -> Result<Vec<LibraryNode>, String> {
        if self.revision.is_none() || self.items.len() != self.length {
            return Err("rootlist snapshot is incomplete".to_owned());
        }
        rootlist_nodes(&serde_json::json!({ "items": self.items, "metaItems": self.meta_items }))
    }
}

#[cfg(test)]
fn parse_rootlist_tree(payload: &[u8]) -> Result<Vec<LibraryNode>, String> {
    let value: serde_json::Value = serde_json::from_slice(payload)
        .map_err(|error| format!("unparseable rootlist response: {error}"))?;
    let contents = value.get("contents")
        .ok_or("rootlist response did not contain contents")?;
    rootlist_nodes(contents)
}

#[cfg(test)]
fn flatten_library_nodes(nodes: Vec<LibraryNode>, playlists: &mut Vec<PlaylistRef>) {
    for node in nodes {
        match node {
            LibraryNode::Playlist { playlist } => playlists.push(playlist),
            LibraryNode::Folder { children, .. } => flatten_library_nodes(children, playlists),
        }
    }
}

pub async fn playlist_tree_browse(
    session: &Session,
    length: usize,
) -> Result<Vec<LibraryNode>, String> {
    let length = length.clamp(1, MAX_PLAYLISTS);
    let user = profile_username_path(&session.username())?;
    let mut snapshot = RootlistSnapshot::default();
    loop {
        let endpoint = format!(
            "/playlist/v2/user/{user}/rootlist?decorate=revision,attributes,length,owner,capabilities,status_code&from={offset}&length={length}",
            offset = snapshot.items.len(),
        );
        let body = spclient_read(|| async { session.spclient().request_as_json(&Method::GET, &endpoint, None, None).await }).await
            .map_err(|error| format!("rootlist request failed: GET {endpoint}: {error}"))?;
        if snapshot.append(&body)? { break; }
    }
    let nodes = snapshot.into_nodes()?;
    fn remember_nodes(user: &str, nodes: &[LibraryNode]) {
        for node in nodes {
            match node {
                LibraryNode::Playlist { playlist } => remember_playlist_metadata(user, playlist.clone(), false),
                LibraryNode::Folder { children, .. } => remember_nodes(user, children),
            }
        }
    }
    remember_nodes(&session.username(), &nodes);
    Ok(nodes)
}

// ---------------------------------------------------------------------------
// playlist / album / artist metadata
// ---------------------------------------------------------------------------

fn playlist_uri(id: &str) -> Result<SpotifyUri, String> {
    spotify_uri("playlist", id)
}

const PLAYLIST_MEMBERSHIP_PAGE_SIZE: usize = 1_000;

#[derive(Deserialize)]
struct PlaylistMembershipPage {
    revision: String,
    length: usize,
    contents: Items<RootlistItemJson>,
}

fn parse_playlist_membership_page(payload: &[u8]) -> Result<PlaylistMembershipPage, String> {
    let mut page: PlaylistMembershipPage = serde_json::from_slice(payload)
        .map_err(|error| format!("unparseable playlist membership: {error}"))?;
    let revision = base64::engine::general_purpose::STANDARD.decode(&page.revision)
        .map_err(|error| format!("invalid playlist membership revision: {error}"))?;
    page.revision = hex(&revision);
    Ok(page)
}

fn append_playlist_membership_page(
    membership: &mut PlaylistMembership,
    page: PlaylistMembershipPage,
    offset: usize,
) -> Result<(usize, bool), String> {
    if offset == 0 {
        membership.revision = page.revision;
        membership.uris.reserve(page.length);
    } else if membership.revision != page.revision {
        return Err("playlist changed while reading membership".to_owned());
    }
    let count = page.contents.items.len();
    if count == 0 && offset < page.length {
        return Err("playlist membership page ended before the playlist did".to_owned());
    }
    membership.uris.extend(page.contents.items.into_iter()
        .filter_map(|item| item.uri)
        .filter(|raw| matches!(SpotifyUri::from_uri(raw), Ok(SpotifyUri::Track { .. }))));
    let next = offset + count;
    Ok((next, next >= page.length))
}

/// Reads source items only. Pagination advances by source slots, not by songs:
/// local files, episodes and duplicate tracks must not hide the next page.
pub async fn playlist_membership_browse(
    session: &Session,
    id: &str,
) -> Result<PlaylistMembership, String> {
    playlist_uri(id)?;
    let mut membership = PlaylistMembership {
        id: id.to_owned(),
        ..Default::default()
    };
    let mut offset = 0usize;
    loop {
        let endpoint = format!(
            "/playlist/v2/playlist/{id}?from={offset}&length={PLAYLIST_MEMBERSHIP_PAGE_SIZE}"
        );
        let body = spclient_read(|| async { session.spclient().request_as_json(&Method::GET, &endpoint, None, None).await }).await
            .map_err(|error| format!("playlist membership GET {endpoint} failed: {error}"))?;
        let page = parse_playlist_membership_page(&body)?;
        let (next, complete) = append_playlist_membership_page(&mut membership, page, offset)?;
        offset = next;
        if complete {
            return Ok(membership);
        }
    }
}

/// A playlist's items in source order, each with the only trustworthy "added"
/// timestamp it carries. This is what a resolve is made from, so a memo hit
/// never builds it.
fn playlist_items(playlist: &Playlist) -> Vec<(SpotifyUri, Option<i64>)> {
    playlist
        .contents
        .items
        .iter()
        .map(|item| {
            (
                item.id.clone(),
                playlist_added_at(item.attributes.timestamp.as_timestamp_ms()),
            )
        })
        .collect()
}

/// Key naming the exact revision, account, and policy a playlist's rows depend on.
fn playlist_rows_key(user: &str, revision: &str, policy: &AvailabilityPolicy) -> Option<String> {
    (!revision.is_empty()).then(|| format!(
        "{revision}:{user}:{}:{}:{}",
        policy.country, policy.catalogue, policy.filter_explicit,
    ))
}

/// Download marks for rows the caller already holds, preferring `cache_index`.
async fn held_playlist_marks(
    session: &Session,
    playlist: &Playlist,
    memo_key: Option<PlaylistTracksKey>,
    policy: &AvailabilityPolicy,
) -> Result<Vec<String>, String> {
    let Some(cache) = session.cache().cloned() else { return Ok(Vec::new()) };
    let ids: Vec<String> = playlist.contents.items.iter()
        .filter(|item| matches!(item.id, SpotifyUri::Track { .. }))
        .map(|item| id_of(&item.id))
        .collect();
    let memo = memo_playlist_tracks(&PLAYLIST_TRACKS_CACHE, memo_key.as_ref());
    let marks = tokio::task::spawn_blocking(move || {
        crate::cache_index::cached_among(ids.iter().map(String::as_str), &cache)
            .or_else(|| memo.map(|memo| memo.held_marks(&cache, &FILE_IDS)))
    }).await.map_err(|error| format!("playlist cache lookup failed: {error}"))?;
    if let Some(cached) = marks {
        return Ok(cached);
    }
    let items = playlist_items(playlist);
    let (tracks, _) = fetch_playlist_tracks(session, &items, policy, memo_key).await?;
    let mut cached: Vec<String> = tracks.iter().filter(|track| track.cached).map(|track| track.id.clone()).collect();
    cached.sort_unstable();
    cached.dedup();
    Ok(cached)
}

/// Positional edits require a row for every source slot.
fn playlist_rows_complete(source_count: i32, source_rows: usize, resolved_rows: usize) -> bool {
    usize::try_from(source_count).ok() == Some(source_rows) && resolved_rows == source_rows
}

/// Playlist header and tracks via spclient playlist4; returns `Unchanged` when
/// `held_key` matches the current revision and availability policy.
pub async fn playlist_browse(
    session: &Session,
    id: &str,
    held_key: Option<&str>,
) -> Result<PlaylistRead, String> {
    let uri = playlist_uri(id)?;
    let playlist: Playlist = spclient_read(|| Playlist::get(session, &uri)).await.map_err(|error| format!("{} fetch failed: {error}", "playlist"))?;
    let user = session.username();
    let revision = hex(&playlist.revision);
    // Read once: the verdicts in the resolved list, the key it is stored
    // under and the key handed out must come from the same policy.
    let policy = AvailabilityPolicy::for_session(session);
    let key = playlist_rows_key(&user, &revision, &policy);
    let source_complete = playlist_rows_complete(
        playlist.length, playlist.contents.items.len(), playlist.contents.items.len());
    let memo_key = source_complete.then(|| playlist_tracks_key(&policy, &user, id, &revision)).flatten();
    if source_complete && key.is_some() && key.as_deref() == held_key {
        let cached_ids = held_playlist_marks(session, &playlist, memo_key, &policy).await;
        crate::cache_index::save_if_dirty();
        return Ok(PlaylistRead::Unchanged(PlaylistUnchanged {
            cached_ids: cached_ids?,
            excluded_track_ids: Vec::new(),
            rows_complete: true,
        }));
    }
    let owner_id = match &playlist.id {
        SpotifyUri::Playlist { user, .. } => user.clone().unwrap_or_default(),
        _ => String::new(),
    };
    let owner_name = if owner_id.is_empty() {
        String::new()
    } else {
        match user_profile_header(session, &owner_id).await {
            Ok(profile) => profile.name,
            Err(error) => {
                eprintln!("playlist owner display name unavailable: {error}");
                String::new()
            }
        }
    };
    // A memo hit was memoizable when it was stored; a resolve, when it placed
    // every item with no row waiting on its release date.
    let (tracks, standing) = match memo_playlist_tracks(&PLAYLIST_TRACKS_CACHE, memo_key.as_ref()) {
        Some(memo) => (fresh_playlist_tracks_async(memo, session.cache().cloned()).await?, true),
        None => {
            let items = playlist_items(&playlist);
            fetch_playlist_tracks(session, &items, &policy, memo_key).await?
        }
    };
    let rows_complete = playlist_rows_complete(
        playlist.length, playlist.contents.items.len(), tracks.len());
    crate::cache_index::save_if_dirty();
    let owner = PlaylistRef::display_owner(&owner_id, &owner_name);
    let playlist_meta = PlaylistRef {
        id: id_of(&playlist.id),
        uri: uri_of(&playlist.id),
        name: playlist.name().to_owned(),
        snapshot_id: revision.clone(),
        owner,
        owner_id,
        description: playlist_description(&playlist.attributes.description).unwrap_or_default(),
        cover_url: playlist_attributes_cover(&playlist.attributes).unwrap_or_default(),
        cover_urls: cover_urls_from_tracks(&tracks),
        tracks_total: tracks.len() as u32,
        ..PlaylistRef::default()
    };
    remember_playlist_metadata(&user, playlist_meta.clone(), true);
    Ok(PlaylistRead::Changed(PlaylistBrowse {
        playlist: playlist_meta,
        tracks,
        rows_complete,
        excluded_track_ids: Vec::new(),
        tracks_key: key.filter(|_| standing && rows_complete),
    }))
}

/// Playlist artwork: the attributes' raw picture file id (i.scdn.co) wins;
/// ready-made `picture_sizes` URLs are the fallback.
fn playlist_attributes_cover(
    attributes: &librespot_metadata::playlist::attribute::PlaylistAttributes,
) -> Option<String> {
    if !attributes.picture.is_empty() {
        return Some(format!("{COVER_BASE}{}", hex(&attributes.picture)));
    }
    attributes
        .picture_sizes
        .first()
        .map(|size| size.url.clone())
        .filter(|url| !url.is_empty())
}

/// Album header and tracks via the extended-metadata album endpoint.
pub async fn album_browse(
    session: &Session,
    id: &str,
) -> Result<AlbumBrowse, String> {
    let uri = spotify_uri("album", id)?;
    let album: Album = spclient_read(|| Album::get(session, &uri))
        .await
        .map_err(|error| format!("album fetch of {uri} failed: {error}"))?;
    let album_uri = uri_of(&album.id);
    let (tracks, counts) = tokio::join!(
        fetch_tracks(session, album.tracks()),
        album_playcounts(session, &album_uri, album.tracks().count()),
    );
    let mut tracks = tracks?;
    match counts {
        Ok(counts) => apply_playcounts(&mut tracks, &counts),
        Err(error) => eprintln!("album play counts unavailable: {error}"),
    }
    Ok(AlbumBrowse {
        album: album_ref(&album),
        tracks,
    })
}

async fn fetch_albums<'a>(
    session: &Session,
    uris: impl IntoIterator<Item = &'a SpotifyUri>,
) -> Result<Vec<AlbumRef>, String> {
    fetch_extended(session, uris, ExtensionKind::ALBUM_V4, parse_album_payload).await
}

/// ARTIST_V4 usually populates `portrait_group` rather than `portraits`.
fn artist_portrait(artist: &Artist) -> Option<String> {
    cover_url(&artist.portraits).or_else(|| cover_url(&artist.portrait_group))
}

#[derive(Clone, Debug, Default)]
struct ArtistVisualIdentity {
    square_cover: Option<String>,
    sixteen_by_nine: Option<String>,
    square_full_bleed: Option<String>,
    wide_full_bleed: Option<String>,
}

impl ArtistVisualIdentity {
    fn header(&self) -> Option<&str> {
        self.wide_full_bleed
            .as_deref()
            .or(self.sixteen_by_nine.as_deref())
    }

    fn biography(&self) -> Option<&str> {
        self.sixteen_by_nine
            .as_deref()
            .or(self.square_full_bleed.as_deref())
            .or(self.square_cover.as_deref())
    }
}

fn wire(encode: impl FnOnce(&mut CodedOutputStream<'_>) -> protobuf::Result<()>) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut out = CodedOutputStream::vec(&mut bytes);
        let _ = encode(&mut out);
        let _ = out.flush();
    }
    bytes
}

fn visual_flat_file_url(payload: &[u8]) -> Option<String> {
    let mut input = CodedInputStream::from_bytes(payload);
    while let Some(tag) = input.read_raw_tag_or_eof().ok()? {
        match tag {
            10 => return Some(input.read_string().ok()?).filter(|url| !url.is_empty()),
            other => protobuf::rt::skip_field_for_tag(other, &mut input).ok()?,
        }
    }
    None
}

fn visual_instance(payload: &[u8]) -> Option<(u64, String)> {
    let mut input = CodedInputStream::from_bytes(payload);
    let mut url = None;
    let mut size = 0;
    while let Some(tag) = input.read_raw_tag_or_eof().ok()? {
        match tag {
            10 => url = visual_flat_file_url(&input.read_bytes().ok()?),
            16 => size = input.read_uint64().ok()?,
            other => protobuf::rt::skip_field_for_tag(other, &mut input).ok()?,
        }
    }
    Some((size, url?))
}

fn visual_group_url(payload: &[u8]) -> Option<String> {
    let mut input = CodedInputStream::from_bytes(payload);
    let mut best: Option<(u64, String)> = None;
    while let Some(tag) = input.read_raw_tag_or_eof().ok()? {
        match tag {
            10 => {
                if let Some(candidate) = visual_instance(&input.read_bytes().ok()?) {
                    if best.as_ref().is_none_or(|current| candidate.0 >= current.0) {
                        best = Some(candidate);
                    }
                }
            }
            other => protobuf::rt::skip_field_for_tag(other, &mut input).ok()?,
        }
    }
    best.map(|(_, url)| url)
}

fn parse_artist_visual_identity(payload: &[u8]) -> Option<ArtistVisualIdentity> {
    let mut input = CodedInputStream::from_bytes(payload);
    let mut visuals = ArtistVisualIdentity::default();
    while let Some(tag) = input.read_raw_tag_or_eof().ok()? {
        match tag {
            10 => visuals.square_cover = visual_group_url(&input.read_bytes().ok()?),
            18 => visuals.sixteen_by_nine = visual_group_url(&input.read_bytes().ok()?),
            42 => visuals.square_full_bleed = visual_group_url(&input.read_bytes().ok()?),
            50 => visuals.wide_full_bleed = visual_group_url(&input.read_bytes().ok()?),
            other => protobuf::rt::skip_field_for_tag(other, &mut input).ok()?,
        }
    }
    (visuals.header().is_some() || visuals.biography().is_some()).then_some(visuals)
}

async fn artist_visual_identity(
    session: &Session,
    artist_uri: &SpotifyUri,
) -> Result<Option<ArtistVisualIdentity>, String> {
    // VISUAL_IDENTITY_TRAIT requires IDENTITY_TRAIT in the same request.
    let mut request = build_batched_request(
        std::slice::from_ref(artist_uri),
        ExtensionKind::VISUAL_IDENTITY_TRAIT,
        &session.country(),
    );
    request.entity_request[0].query.insert(
        0,
        ExtensionQuery {
            extension_kind: EnumOrUnknown::new(ExtensionKind::IDENTITY_TRAIT),
            ..Default::default()
        },
    );
    let response = spclient_read(|| async { session.spclient().get_extended_metadata(request.clone()).await }).await
        .map_err(|error| format!("artist visual identity request failed: {error}"))?;
    let payload = collect_extension_payloads(&response, ExtensionKind::VISUAL_IDENTITY_TRAIT)
        .map_err(|error| format!("artist visual identity response failed: {error}"))?
        .into_iter()
        .next()
        .map(|(_, payload)| payload);
    Ok(payload.as_deref().and_then(parse_artist_visual_identity))
}

/// Encodes `EntityCanvazRequest { repeated Entity entities = 1; }` where
/// `Entity { string entityUri = 1; }`.
fn canvas_request(uri: &str) -> Vec<u8> {
    let entity = wire(|out| out.write_string(1, uri));
    wire(|out| out.write_bytes(1, &entity))
}

fn normalize_canvas_track_uri(id: &str) -> Result<String, String> {
    let id = id.trim();
    let suffix = id
        .strip_prefix("spotify:track:")
        .or_else(|| (!id.is_empty() && !id.contains(':')).then_some(id))
        .filter(|suffix| !suffix.is_empty() && !suffix.contains(':'))
        .ok_or_else(|| "Canvas lookup requires a Spotify track id".to_owned())?;
    Ok(format!("spotify:track:{suffix}"))
}

fn canvas_type_name(kind: canvaz::Type) -> Option<&'static str> {
    match kind {
        canvaz::Type::VIDEO => Some("video"),
        canvaz::Type::VIDEO_LOOPING => Some("video_looping"),
        canvaz::Type::VIDEO_LOOPING_RANDOM => Some("video_looping_random"),
        canvaz::Type::IMAGE | canvaz::Type::GIF => None,
    }
}

/// Decodes outer `EntityCanvazResponse { repeated Canvaz canvases = 1; }`
/// using the generated nested `Canvaz` message.
fn parse_canvas_response(payload: &[u8], track_uri: &str) -> Result<Option<Canvas>, String> {
    let mut input = CodedInputStream::from_bytes(payload);
    while let Some(tag) = input
        .read_raw_tag_or_eof()
        .map_err(|error| format!("invalid Canvas response field: {error}"))?
    {
        if tag == 10 {
            let bytes = input
                .read_bytes()
                .map_err(|error| format!("invalid Canvas response record: {error}"))?;
            let record = canvaz::entity_canvaz_response::Canvaz::parse_from_bytes(&bytes)
                .map_err(|error| format!("invalid Canvas response record: {error}"))?;
            if !record.entity_uri.is_empty() && record.entity_uri != track_uri {
                continue;
            }
            let Some(canvas_type) =
                canvas_type_name(record.type_.enum_value_or(canvaz::Type::IMAGE))
            else {
                continue;
            };
            let url = record.url.trim();
            if url.starts_with("https://canvaz.scdn.co/")
                && url.ends_with(".mp4")
                && !url.contains(char::is_whitespace)
            {
                return Ok(Some(Canvas {
                    url: url.to_owned(),
                    canvas_type: canvas_type.to_owned(),
                }));
            }
        } else {
            protobuf::rt::skip_field_for_tag(tag, &mut input)
                .map_err(|error| format!("invalid Canvas response wire type: {error}"))?;
        }
    }
    Ok(None)
}

/// Authenticated, on-demand Canvas lookup for one current track.
pub async fn canvas_browse(session: &Session, id: &str) -> Result<Option<Canvas>, String> {
    let track_uri = normalize_canvas_track_uri(id)?;
    if let Some(value) = CANVAS_CACHE.lock().ok().and_then(|mut c| c.get(&track_uri)) {
        return Ok(value);
    }

    let request_body = canvas_request(&track_uri);
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-protobuf"),
    );
    let payload = spclient_read(|| async {
        session.spclient().request(
            &Method::POST,
            "/canvaz-cache/v0/canvases",
            Some(headers.clone()),
            Some(&request_body),
        ).await
    }).await
        .map_err(|error| format!("Canvas request failed: {error}"))?;
    let result = parse_canvas_response(&payload, &track_uri)?;
    if let Ok(mut cache) = CANVAS_CACHE.lock() {
        cache.insert(track_uri, result.clone());
    }
    Ok(result)
}

const CANVAS_DISABLED: &str = "canvas-disabled";
const CANVAS_LOCKED: &str = "lock-canvas-disabled";
const CLIENT_SETTINGS_ENDPOINT: &str = "/clientsettings/api/v1/";

#[derive(Debug, PartialEq, Eq)]
enum AccountCanvas {
    On,
    Locked,
    Enable,
}

fn account_canvas(attributes: &HashMap<String, String>) -> AccountCanvas {
    if attributes.get(CANVAS_LOCKED).is_some_and(|value| value == "1") {
        AccountCanvas::Locked
    } else if attributes.get(CANVAS_DISABLED).is_some_and(|value| value == "0") {
        AccountCanvas::On
    } else {
        AccountCanvas::Enable
    }
}

/// Encodes `UpdateSettingRequest { string setting_identifier = 1; SettingValue new_value = 2; }`
/// where `SettingValue { string string_value = 4; }`.
fn update_setting_request(identifier: &str, value: &str) -> Vec<u8> {
    let setting_value = wire(|out| out.write_string(4, value));
    wire(|out| {
        out.write_string(1, identifier)?;
        out.write_bytes(2, &setting_value)
    })
}

/// Enables the account's Canvas preference if off; returns whether anything was written.
pub async fn enable_account_canvas(session: &Session) -> Result<bool, String> {
    match account_canvas(&session.user_data().attributes) {
        AccountCanvas::On => return Ok(false),
        AccountCanvas::Locked => return Err("Your plan manager controls Canvas for this account".to_owned()),
        AccountCanvas::Enable => {}
    }
    let body = update_setting_request(CANVAS_DISABLED, "0");
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/x-protobuf"));
    spclient_read(|| async {
        session.spclient().request(
            &Method::PUT,
            CLIENT_SETTINGS_ENDPOINT,
            Some(headers.clone()),
            Some(&body),
        ).await
    }).await
        .map_err(|error| format!("Spotify refused the Canvas setting: {error}"))?;
    session.set_user_attribute(CANVAS_DISABLED, "0");
    clear_canvas_cache();
    Ok(true)
}

fn normalize_lyrics_track_id(id: &str) -> Result<String, String> {
    let trimmed = id.trim();
    let suffix = trimmed.strip_prefix("spotify:track:").unwrap_or(trimmed);
    if !is_base62_id(suffix) {
        return Err("Lyrics lookup requires a Spotify track id".to_owned());
    }
    Ok(suffix.to_owned())
}

fn parse_lyric_time_ms(value: Option<&serde_json::Value>) -> u32 {
    let Some(value) = value else {
        return 0;
    };
    let parsed = match value {
        serde_json::Value::Number(num) => num
            .as_u64()
            .or_else(|| num.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n.round() as u64)),
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    };
    parsed.map(|ms| ms.min(u64::from(u32::MAX)) as u32).unwrap_or(0)
}

fn parse_track_lyrics(payload: &[u8]) -> Result<Option<TrackLyrics>, String> {
    if payload.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let root: serde_json::Value = serde_json::from_slice(payload)
        .map_err(|error| format!("invalid lyrics JSON: {error}"))?;
    if root.get("error").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let Some(lyrics) = root.get("lyrics").and_then(serde_json::Value::as_object) else {
        return Ok(None);
    };
    let Some(raw_lines) = lyrics.get("lines").and_then(serde_json::Value::as_array) else {
        return Ok(None);
    };
    let sync_type = match lyrics.get("syncType").and_then(serde_json::Value::as_str) {
        Some(kind) if kind.eq_ignore_ascii_case("LINE_SYNCED") => "LINE_SYNCED",
        _ => "UNSYNCED",
    };
    let mut lines: Vec<LyricLine> = raw_lines
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;
            let words = obj
                .get("words")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            let start_time_ms = parse_lyric_time_ms(obj.get("startTimeMs"));
            Some(LyricLine { start_time_ms, words })
        })
        .collect();
    if sync_type == "LINE_SYNCED" {
        lines.sort_by_key(|line| line.start_time_ms);
    }
    while lines.last().is_some_and(|line| line.words.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() || lines.iter().all(|line| line.words.is_empty()) {
        return Ok(None);
    }
    let provider = lyrics
        .get("providerDisplayName")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            lyrics
                .get("provider")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_default()
        .to_owned();
    let is_rtl = lyrics
        .get("isRtlLanguage")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Ok(Some(TrackLyrics {
        sync_type: sync_type.to_owned(),
        lines,
        provider,
        is_rtl,
    }))
}

/// Authenticated, on-demand lyrics lookup via Spotify's `color-lyrics` v2 endpoint.
pub async fn track_lyrics_browse(session: &Session, id: &str) -> Result<Option<TrackLyrics>, String> {
    let track_id = normalize_lyrics_track_id(id)?;
    if let Some(value) = LYRICS_CACHE.lock().ok().and_then(|mut cache| cache.get(&track_id)) {
        return Ok(value);
    }
    let inflight = LYRICS_SINGLEFLIGHT.acquire(&track_id, "lyrics lookup unavailable")?;
    let _guard = inflight.lock().await;
    if let Some(value) = LYRICS_CACHE.lock().ok().and_then(|mut cache| cache.get(&track_id)) {
        return Ok(value);
    }

    let endpoint = format!(
        "/color-lyrics/v2/track/{track_id}?format=json&vocalRemoval=false&market=from_token"
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("app-platform"),
        HeaderValue::from_static("WebPlayer"),
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

    let response = spclient_read(|| async {
        session
            .spclient()
            .request_as_json(&Method::GET, &endpoint, Some(headers.clone()), None)
            .await
    })
    .await;

    let result = match response {
        Ok(body) => parse_track_lyrics(&body)?,
        Err(error) if error.kind == ErrorKind::NotFound || http_status_of(&error) == Some(404) => None,
        Err(error) => return Err(format!("Lyrics request failed: {error}")),
    };

    if let Ok(mut cache) = LYRICS_CACHE.lock() {
        cache.insert(track_id, result.clone());
    }
    Ok(result)
}

const INITIAL_ARTIST_RELEASES: usize = 12;
const MAX_ARTIST_RELEASE_PAGE: usize = 40;

fn artist_release_groups(artist: &Artist) -> [Vec<SpotifyUri>; 4] {
    [
        artist.albums_current().cloned().collect(),
        artist.singles_current().cloned().collect(),
        artist.compilations_current().cloned().collect(),
        artist.appears_on_albums_current().cloned().collect(),
    ]
}

fn selected_release_group_indices(release_types: &[String]) -> Result<Vec<usize>, String> {
    if release_types.is_empty() {
        return Ok(vec![0, 1, 2, 3]);
    }
    let mut selected = Vec::new();
    for kind in release_types {
        let index = match kind.as_str() {
            "albums" => 0,
            "singles" => 1,
            "compilations" => 2,
            "appears_on" => 3,
            _ => return Err(format!("unsupported artist release type: {kind}")),
        };
        if !selected.contains(&index) {
            selected.push(index);
        }
    }
    Ok(selected)
}

async fn resolve_artist_release_entries(
    session: &Session,
    page: Vec<(usize, &SpotifyUri)>,
    total: usize,
    offset: usize,
    limit: usize,
) -> Result<ArtistReleasePage, String> {
    let resolved = fetch_albums(session, page.iter().map(|(_, uri)| *uri)).await?;
    let by_id: HashMap<&str, &AlbumRef> = resolved
        .iter()
        .map(|album| (album.id.as_str(), album))
        .collect();
    let mut releases = ArtistReleases::default();
    for (group, uri) in page {
        let Some(album) = by_id.get(id_of(uri).as_str()).map(|album| (*album).clone()) else {
            continue;
        };
        match group {
            0 => releases.albums.push(album),
            1 => releases.singles.push(album),
            2 => releases.compilations.push(album),
            _ => releases.appears_on.push(album),
        }
    }
    let end = offset.saturating_add(limit).min(total);
    Ok(ArtistReleasePage {
        releases,
        total,
        next_offset: (end < total).then_some(end),
    })
}

/// Picks a bounded, round-robin page from the four catalogue groups. Empty
/// groups are skipped on every pass, so their unused share is immediately
/// available to the remaining groups.
fn balanced_artist_release_page<'a>(
    groups: &'a [Vec<SpotifyUri>; 4],
    limit: usize,
) -> Vec<(usize, &'a SpotifyUri)> {
    let mut offsets = [0usize; 4];
    let mut page = Vec::with_capacity(limit);
    while page.len() < limit {
        let mut added = false;
        for (group, releases) in groups.iter().enumerate() {
            let Some(uri) = releases.get(offsets[group]) else {
                continue;
            };
            offsets[group] += 1;
            page.push((group, uri));
            added = true;
            if page.len() == limit {
                break;
            }
        }
        if !added {
            break;
        }
    }
    page
}

async fn resolve_initial_artist_release_page(
    session: &Session,
    groups: &[Vec<SpotifyUri>; 4],
) -> Result<ArtistReleasePage, String> {
    let total = groups.iter().map(|group| group.len()).sum::<usize>();
    let limit = INITIAL_ARTIST_RELEASES.min(MAX_ARTIST_RELEASE_PAGE);
    let page = balanced_artist_release_page(groups, limit);
    resolve_artist_release_entries(session, page, total, 0, limit).await
}

fn metadata_artist_overview(artist: &Artist) -> ArtistOverview {
    let biography = artist
        .biographies
        .iter()
        .find(|biography| !biography.text.trim().is_empty());
    let biography_images = biography.into_iter().flat_map(|biography| {
        biography.portraits.iter().chain(
            biography
                .portrait_group
                .iter()
                .flat_map(|group| group.iter()),
        )
    });
    ArtistOverview {
        biography: biography.map(|biography| biography.text.trim().to_owned()),
        header_image_url: largest_cover_image(
            artist.portraits.iter().chain(artist.portrait_group.iter()),
        )
        .map(|image| image.url),
        // One picture from this path, deliberately: `portraits` and
        // `portrait_group` are the SAME photograph at several sizes, not
        // several photographs, so there is nothing here to page through. The
        // gallery that has more than one arrives from the overview query and
        // replaces this in `merge_artist_overview`.
        biography_images: largest_cover_image(biography_images)
            .into_iter()
            .collect(),
        popularity: u32::try_from(artist.popularity)
            .ok()
            .filter(|popularity| *popularity > 0),
        related_artists: artist
            .related
            .iter()
            .map(|related| ArtistRef {
                id: id_of(&related.id),
                uri: uri_of(&related.id),
                name: related.name.clone(),
                cover_url: artist_portrait(related).unwrap_or_default(),
            })
            .filter(|related| !related.id.is_empty() && !related.name.is_empty())
            .collect(),
        ..ArtistOverview::default()
    }
}

fn merge_artist_overview(
    artist: &Artist,
    query: Option<&ArtistOverviewQuery>,
    visuals: Option<&ArtistVisualIdentity>,
) -> Option<ArtistOverview> {
    let mut overview = metadata_artist_overview(artist);
    if let Some(query) = query {
        let supplied = &query.overview;
        if supplied.biography.is_some() {
            overview.biography.clone_from(&supplied.biography);
        }
        if supplied.header_image_url.is_some() {
            overview
                .header_image_url
                .clone_from(&supplied.header_image_url);
        }
        if !supplied.biography_images.is_empty() {
            overview
                .biography_images
                .clone_from(&supplied.biography_images);
        }
        overview.followers = supplied.followers;
        overview.monthly_listeners = supplied.monthly_listeners;
        overview.world_rank = supplied.world_rank;
        overview.top_cities.clone_from(&supplied.top_cities);
        overview
            .popular_releases
            .clone_from(&supplied.popular_releases);
        if !supplied.related_artists.is_empty() {
            overview
                .related_artists
                .clone_from(&supplied.related_artists);
        }
        overview.discovered_on.clone_from(&supplied.discovered_on);
        overview
            .artist_playlists
            .clone_from(&supplied.artist_playlists);
        overview.artist_pick.clone_from(&supplied.artist_pick);
    }
    if let Some(visuals) = visuals {
        if let Some(header) = visuals.header() {
            overview.header_image_url = Some(header.to_owned());
        }
        if overview.biography_images.is_empty() {
            // The visual-identity trait is a protobuf of URLs and nothing else,
            // so these arrive unmeasured and the About frame falls back to a
            // neutral square for them. That is the correct trade: a picture the
            // page can draw beats a shape the page can compute.
            overview
                .biography_images
                .extend(visuals.biography().map(|url| ArtistImage {
                    url: url.to_owned(),
                    ..ArtistImage::default()
                }));
        }
    }

    (overview.biography.is_some()
        || overview.header_image_url.is_some()
        || !overview.biography_images.is_empty()
        || overview.popularity.is_some()
        || overview.followers.is_some()
        || overview.monthly_listeners.is_some()
        || overview.world_rank.is_some()
        || !overview.top_cities.is_empty()
        || !overview.popular_releases.is_empty()
        || !overview.related_artists.is_empty()
        || !overview.discovered_on.is_empty()
        || !overview.artist_playlists.is_empty()
        || overview.artist_pick.is_some())
    .then_some(overview)
}

/// Normalizes a playlist title for the official-title comparison. Spotify's
/// search response has used several kinds of Unicode whitespace in the same
/// title, so ASCII-only trimming or lowercasing would admit false negatives
/// (or force a looser, unsafe comparison).
fn normalize_playlist_title(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn songwriter_playlist_title(canonical_artist_name: &str) -> Option<String> {
    let artist_name = canonical_artist_name.trim();
    (!artist_name.is_empty()).then(|| format!("{SONGWRITER_QUERY_PREFIX}{artist_name}"))
}

/// Applies the search-side prefilter. Search owner data is never accepted as
/// proof by itself: it only narrows candidates before the playlist metadata
/// request below re-verifies the owner and title.
fn official_songwriter_candidate(
    playlists: &[PlaylistRef],
    canonical_artist_name: &str,
) -> Result<Option<PlaylistRef>, String> {
    let Some(expected_title) = songwriter_playlist_title(canonical_artist_name) else {
        return Ok(None);
    };
    let expected_title = normalize_playlist_title(&expected_title);
    let mut seen_ids = HashSet::new();
    let mut candidates = Vec::new();
    for reference in playlists {
        if reference.owner_id != "spotify"
            || normalize_playlist_title(&reference.name) != expected_title
        {
            continue;
        }
        let Ok(uri) = SpotifyUri::from_uri(&reference.uri) else {
            continue;
        };
        if !matches!(uri, SpotifyUri::Playlist { .. }) {
            continue;
        }
        let id = id_of(&uri);
        if id.is_empty() || !seen_ids.insert(id.clone()) {
            continue;
        }
        let mut canonical = reference.clone();
        canonical.id = id;
        canonical.uri = uri_of(&uri);
        candidates.push(canonical);
    }
    match candidates.len() {
        0 => Ok(None),
        1 => Ok(candidates.pop()),
        count => Err(format!(
            "found {count} exact official songwriter playlists; rejecting ambiguous result"
        )),
    }
}

fn official_playlist_owner(uri: &SpotifyUri) -> Option<&str> {
    match uri {
        SpotifyUri::Playlist {
            user: Some(user), ..
        } if user == "spotify" => Some(user),
        _ => None,
    }
}

/// Rebuilds a playlist reference from the authoritative metadata response.
/// The search reference contributes only display metadata unavailable from
/// playlist4 (currently the owner's display name); owner id, URI, title,
/// description, cover, and count all come from the metadata payload.
fn official_songwriter_playlist_ref(
    playlist: &Playlist,
    search_reference: &PlaylistRef,
) -> Option<PlaylistRef> {
    let owner_id = official_playlist_owner(&playlist.id)?.to_owned();
    let id = id_of(&playlist.id);
    let uri = uri_of(&playlist.id);
    if id.is_empty() || uri.is_empty() {
        return None;
    }
    Some(PlaylistRef {
        id,
        uri,
        name: playlist.name().to_owned(),
        snapshot_id: (!playlist.revision.is_empty()).then(|| hex(&playlist.revision)).unwrap_or_default(),
        description: playlist_description(&playlist.attributes.description).unwrap_or_default(),
        owner: PlaylistRef::display_owner(&owner_id, &search_reference.owner),
        owner_id,
        cover_url: playlist_attributes_cover(&playlist.attributes).unwrap_or_default(),
        tracks_total: u32::try_from(playlist.length).unwrap_or(0),
        ..PlaylistRef::default()
    })
}

async fn discover_songwriter_playlist(
    session: &Session,
    canonical_artist_name: &str,
) -> Result<Option<SongwriterPlaylist>, String> {
    let Some(query) = songwriter_playlist_title(canonical_artist_name) else {
        return Ok(None);
    };
    let search = search_browse(session, &query, MAX_SEARCH_LIMIT).await?;
    let Some(candidate) = official_songwriter_candidate(&search.playlists, canonical_artist_name)?
    else {
        return Ok(None);
    };
    let candidate_uri = SpotifyUri::from_uri(&candidate.uri)
        .map_err(|error| format!("invalid songwriter playlist URI: {error}"))?;
    let playlist: Playlist = spclient_read(|| Playlist::get(session, &candidate_uri)).await.map_err(|error| format!("{} fetch failed: {error}", "songwriter playlist"))?;
    let Some(reference) = official_songwriter_playlist_ref(&playlist, &candidate) else {
        return Ok(None);
    };
    if normalize_playlist_title(&reference.name) != normalize_playlist_title(&query) {
        return Ok(None);
    }
    let items = playlist_items(&playlist);
    let mut tracks = fetch_playlist_tracks_limited(session, &items, SONGWRITER_TRACK_LIMIT).await?;
    tracks.truncate(SONGWRITER_TRACK_LIMIT);
    if tracks.is_empty() {
        return Ok(None);
    }
    Ok(Some(SongwriterPlaylist {
        playlist: reference,
        tracks,
    }))
}

async fn cached_songwriter_playlist(
    session: &Session,
    artist_id: &str,
    canonical_artist_name: &str,
) -> Option<SongwriterPlaylist> {
    if let Ok(mut cache) = SONGWRITER_PLAYLIST_CACHE.lock() {
        if let Some(value) = cache.get(&artist_id.to_owned()) {
            return value;
        }
    }
    let value = match discover_songwriter_playlist(session, canonical_artist_name).await {
        Ok(value) => value,
        Err(error) => {
            eprintln!("songwriter playlist unavailable for artist {artist_id}: {error}");
            None
        }
    };
    if let Ok(mut cache) = SONGWRITER_PLAYLIST_CACHE.lock() {
        cache.insert(artist_id.to_owned(), value.clone());
    }
    value
}

/// Resolves the optional verified `Written by <artist>` playlist independently.
pub async fn artist_songwriter_browse(
    session: &Session,
    artist_id: &str,
    canonical_artist_name: &str,
) -> Result<Option<SongwriterPlaylist>, String> {
    if artist_id.trim().is_empty() {
        return Ok(None);
    }
    Ok(cached_songwriter_playlist(session, artist_id, canonical_artist_name).await)
}

/// Artist portrait, top tracks, and grouped release catalogue.
pub async fn artist_browse(
    session: &Session,
    id: &str,
) -> Result<ArtistBrowse, String> {
    let uri = spotify_uri("artist", id)?;
    let artist: Artist = spclient_read(|| Artist::get(session, &uri))
        .await
        .map_err(|error| format!("artist fetch of {uri} failed: {error}"))?;
    let artist_uri = uri_of(&artist.id);
    let top_track_uris = artist.top_tracks.for_country(&session.country());
    let groups = artist_release_groups(&artist);
    let (query_overview, visual_identity, top_tracks, page) = tokio::join!(
        cached_artist_overview(session, id, &artist_uri),
        artist_visual_identity(session, &uri),
        fetch_tracks(session, top_track_uris.iter()),
        resolve_initial_artist_release_page(session, &groups),
    );
    let visual_identity = visual_identity
        .inspect_err(|error| eprintln!("{error}"))
        .ok()
        .flatten();
    let mut top_tracks = top_tracks?;
    if let Some(query) = query_overview.as_ref() {
        apply_playcounts(&mut top_tracks, &query.top_playcounts);
    }

    let overview =
        merge_artist_overview(&artist, query_overview.as_ref(), visual_identity.as_ref());
    let page = page?;
    Ok(ArtistBrowse {
        artist: ArtistRef {
            id: id_of(&artist.id),
            uri: artist_uri,
            name: artist.name.clone(),
            cover_url: artist_portrait(&artist).unwrap_or_default(),
        },
        top_tracks,
        releases: page.releases,
        release_counts: ArtistReleaseCounts {
            albums: groups[0].len(),
            singles: groups[1].len(),
            compilations: groups[2].len(),
            appears_on: groups[3].len(),
        },
        releases_next_offset: page.next_offset,
        overview,
    })
}

#[derive(Clone)]
struct CatalogueReleaseSeed {
    header: AlbumBrowse,
    track_uris: Vec<SpotifyUri>,
}

fn parse_catalogue_release_payload(
    entity_uri: &str,
    payload: &[u8],
) -> Option<CatalogueReleaseSeed> {
    let album = parse_album(entity_uri, payload)?;
    Some(CatalogueReleaseSeed {
        header: AlbumBrowse {
            album: album_ref(&album),
            tracks: Vec::new(),
        },
        track_uris: album.tracks().cloned().collect(),
    })
}

const CATALOGUE_MANIFEST_TTL: Duration = Duration::from_secs(30 * 60);
const CATALOGUE_MANIFEST_CACHE_CAPACITY: usize = 8;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CatalogueManifestKey {
    artist_id: String,
    country: String,
    selected_groups: Vec<usize>,
}

static CATALOGUE_MANIFEST_CACHE: LazyLock<
    Mutex<BoundedCache<CatalogueManifestKey, Arc<[SpotifyUri]>>>,
> = LazyLock::new(|| {
    Mutex::new(BoundedCache::new(CATALOGUE_MANIFEST_CACHE_CAPACITY, |_| {
        Some(CATALOGUE_MANIFEST_TTL)
    }))
});

/// Deduplicates selected release groups deterministically (round-robin
/// tie-breaker for multi-group manifests; source order for single groups).
fn interleaved_catalogue_uris(
    groups: &[Vec<SpotifyUri>; 4],
    selected: &[usize],
) -> Vec<SpotifyUri> {
    if selected.len() <= 1 {
        return selected
            .first()
            .map(|&index| {
                let mut seen = HashSet::new();
                groups[index]
                    .iter()
                    .filter(|uri| seen.insert(uri_of(uri)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
    }

    let mut positions = vec![0usize; selected.len()];
    let mut seen = HashSet::new();
    let mut releases = Vec::new();
    loop {
        let mut added = false;
        for (slot, &group) in selected.iter().enumerate() {
            while let Some(uri) = groups[group].get(positions[slot]) {
                positions[slot] += 1;
                if seen.insert(uri_of(uri)) {
                    releases.push(uri.clone());
                    added = true;
                    break;
                }
            }
        }
        if !added {
            break;
        }
    }
    releases
}

fn order_catalogue_manifest(releases: &mut [CatalogueReleaseSeed], selected_group_count: usize) {
    if selected_group_count <= 1 {
        return;
    }
    releases.sort_by(|left, right| {
        right
            .header
            .album
            .year
            .unwrap_or(0)
            .cmp(&left.header.album.year.unwrap_or(0))
    });
}

const ARTIST_DISCOGRAPHY_HASH: &str =
    "5e07d323febb57b4a56a42abbf781490e58764aa45feb6e3dc0591564fc56599";

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistUnionData<T> {
    artistUnion: Option<T>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ArtistDiscographyUnionJson {
    discography: Option<ArtistDiscographyJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ArtistDiscographyJson {
    albums: Option<ArtistDiscographySectionJson>,
    singles: Option<ArtistDiscographySectionJson>,
    compilations: Option<ArtistDiscographySectionJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistDiscographySectionJson {
    #[serde(deserialize_with = "null_as_default")]
    items: Vec<ArtistDiscographyReleaseGroupJson>,
    totalCount: usize,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ArtistDiscographyReleaseGroupJson {
    releases: Items<ArtistDiscographyReleaseJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ArtistDiscographyReleaseJson {
    uri: Option<String>,
    date: Option<ReleaseDateJson>,
}

#[derive(Clone)]
struct OrderedReleaseUri {
    uri: SpotifyUri,
    date: String,
}

fn artist_discography_body(
    artist_uri: &str,
    group: usize,
    offset: usize,
    limit: usize,
) -> Result<String, String> {
    let operation = match group {
        0 => "queryArtistDiscographyAlbums",
        1 => "queryArtistDiscographySingles",
        2 => "queryArtistDiscographyCompilations",
        _ => return Err("the official discography query has no Appears On group".to_owned()),
    };
    Ok(pathfinder_body(
        operation,
        ARTIST_DISCOGRAPHY_HASH,
        serde_json::json!({
            "uri": artist_uri,
            "offset": offset,
            "limit": limit.clamp(1, 300),
            "order": "DATE_DESC",
        }),
    ))
}

fn parse_artist_discography_page(
    payload: &[u8],
    group: usize,
) -> Result<(Vec<OrderedReleaseUri>, usize, usize), String> {
    let response: GqlResponse<ArtistUnionData<ArtistDiscographyUnionJson>> =
        serde_json::from_slice(payload)
            .map_err(|error| format!("unparseable artist discography response: {error}"))?;
    let discography = response.extract(
        |data| data.artistUnion?.discography,
        "artist discography response contained no catalogue",
        "artist discography document was rejected",
    )?;
    let section = match group {
        0 => discography.albums,
        1 => discography.singles,
        2 => discography.compilations,
        _ => None,
    }
    .ok_or_else(|| "artist discography response omitted the requested group".to_owned())?;
    let consumed = section.items.len();
    let releases = section
        .items
        .into_iter()
        .filter_map(|group| {
            let release = group
                .releases
                .items
                .into_iter()
                .find(|release| release.uri.as_deref().is_some_and(|uri| !uri.is_empty()))?;
            let uri = SpotifyUri::from_uri(release.uri.as_deref()?).ok()?;
            let date = release
                .date
                .and_then(|date| {
                    date.isoString
                        .filter(|date| !date.is_empty())
                        .or_else(|| date.year.map(|year| format!("{year:04}")))
                })
                .unwrap_or_default();
            Some(OrderedReleaseUri { uri, date })
        })
        .collect();
    Ok((releases, consumed, section.totalCount))
}

async fn official_discography_group(
    session: &Session,
    artist_uri: &str,
    group: usize,
    expected: usize,
) -> Result<Vec<OrderedReleaseUri>, String> {
    if expected == 0 {
        return Ok(Vec::new());
    }
    let mut offset = 0;
    let mut total = expected;
    let mut releases = Vec::with_capacity(expected);
    loop {
        let limit = total.saturating_sub(offset).clamp(1, 300);
        let body = artist_discography_body(artist_uri, group, offset, limit)?;
        let payload = pathfinder_post(session, &body, "artist discography").await?;
        let (mut page, consumed, reported_total) = parse_artist_discography_page(&payload, group)?;
        total = reported_total;
        releases.append(&mut page);
        if consumed == 0 || offset.saturating_add(consumed) >= total {
            break;
        }
        offset = offset.saturating_add(consumed);
    }
    if expected > 0 && releases.is_empty() {
        return Err("artist discography returned no releases".to_owned());
    }
    Ok(releases)
}

fn merge_official_discography(
    groups: impl IntoIterator<Item = Vec<OrderedReleaseUri>>,
) -> Vec<SpotifyUri> {
    let mut seen = HashSet::new();
    let mut releases = groups
        .into_iter()
        .flatten()
        .filter(|release| seen.insert(uri_of(&release.uri)))
        .collect::<Vec<_>>();
    releases.sort_by(|left, right| right.date.cmp(&left.date));
    releases.into_iter().map(|release| release.uri).collect()
}

async fn official_catalogue_manifest(
    session: &Session,
    artist_uri: &str,
    groups: &[Vec<SpotifyUri>; 4],
    selected: &[usize],
) -> Result<Vec<SpotifyUri>, String> {
    match selected {
        [group @ 0..=2] => Ok(merge_official_discography([official_discography_group(
            session,
            artist_uri,
            *group,
            groups[*group].len(),
        )
        .await?])),
        [0, 1, 2] => {
            let (albums, singles, compilations) = tokio::join!(
                official_discography_group(session, artist_uri, 0, groups[0].len()),
                official_discography_group(session, artist_uri, 1, groups[1].len()),
                official_discography_group(session, artist_uri, 2, groups[2].len()),
            );
            Ok(merge_official_discography([
                albums?,
                singles?,
                compilations?,
            ]))
        }
        _ => Err("unsupported official discography group combination".to_owned()),
    }
}

fn cached_catalogue_manifest(
    artist_id: &str,
    country: &str,
    selected: &[usize],
) -> Option<Arc<[SpotifyUri]>> {
    let key = CatalogueManifestKey {
        artist_id: artist_id.to_owned(),
        country: country.to_owned(),
        selected_groups: selected.to_vec(),
    };
    CATALOGUE_MANIFEST_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
}

async fn catalogue_manifest(
    session: &Session,
    artist_id: &str,
    groups: &[Vec<SpotifyUri>; 4],
    selected: &[usize],
) -> Result<Arc<[SpotifyUri]>, String> {
    let key = CatalogueManifestKey {
        artist_id: artist_id.to_owned(),
        country: session.country(),
        selected_groups: selected.to_vec(),
    };
    if let Some(cached) = CATALOGUE_MANIFEST_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
    {
        return Ok(cached);
    }

    let artist_uri = format!("spotify:artist:{artist_id}");
    let releases = match official_catalogue_manifest(session, &artist_uri, groups, selected).await {
        Ok(releases) if !releases.is_empty() => releases,
        Ok(_) | Err(_) => {
            // Fallback to metadata4 ordering if the persisted discography hash rotated.
            let uris = interleaved_catalogue_uris(groups, selected);
            let mut seeds = fetch_extended(
                session,
                uris.iter(),
                ExtensionKind::ALBUM_V4,
                parse_catalogue_release_payload,
            )
            .await?;
            order_catalogue_manifest(&mut seeds, selected.len());
            seeds
                .into_iter()
                .filter_map(|release| SpotifyUri::from_uri(&release.header.album.uri).ok())
                .collect()
        }
    };

    let releases: Arc<[SpotifyUri]> = releases.into();
    CATALOGUE_MANIFEST_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, Arc::clone(&releases));
    Ok(releases)
}

/// One page of an artist's releases; `refs_only` skips track resolution and play counts.
pub async fn artist_catalogue_browse(
    session: &Session,
    id: &str,
    release_types: &[String],
    offset: usize,
    limit: usize,
    refs_only: bool,
) -> Result<ArtistCataloguePage, String> {
    let selected = if release_types.is_empty() {
        vec![0, 1, 2]
    } else {
        selected_release_group_indices(release_types)?
    };
    let country = session.country();
    let manifest = if let Some(cached) = cached_catalogue_manifest(id, &country, &selected) {
        cached
    } else {
        let uri = spotify_uri("artist", id)?;
        let artist: Artist = spclient_read(|| Artist::get(session, &uri))
            .await
            .map_err(|error| format!("artist fetch of {uri} failed: {error}"))?;
        let groups = artist_release_groups(&artist);
        catalogue_manifest(session, id, &groups, &selected).await?
    };
    let total = manifest.len();
    let limit = limit.clamp(1, 6);
    let end = offset.saturating_add(limit).min(total);
    let page = manifest.get(offset..end).unwrap_or_default();
    let mut seeds = fetch_extended(
        session,
        page.iter(),
        ExtensionKind::ALBUM_V4,
        parse_catalogue_release_payload,
    )
    .await?;
    if refs_only {
        return Ok(ArtistCataloguePage {
            releases: seeds.into_iter().map(|release| release.header).collect(),
            total,
            next_offset: (end < total).then_some(end),
        });
    }
    let wanted_tracks: Vec<SpotifyUri> = seeds
        .iter()
        .flat_map(|release| release.track_uris.iter().cloned())
        .collect();
    let resolved_tracks = fetch_tracks(session, wanted_tracks.iter()).await?;
    let by_uri: HashMap<String, TrackRef> = resolved_tracks
        .into_iter()
        .map(|track| (track.uri.clone(), track))
        .collect();
    const PLAYCOUNT_CONCURRENCY: usize = 4;
    let seeds_ref = seeds.as_slice();
    let playcounts: Vec<(usize, Result<HashMap<String, u64>, String>)> = stream::iter(0..seeds_ref.len())
        .map(|index| {
            let uri = seeds_ref[index].header.album.uri.as_str();
            let track_count = seeds_ref[index].track_uris.len();
            async move { (index, album_playcounts(session, uri, track_count).await) }
        })
        .buffer_unordered(PLAYCOUNT_CONCURRENCY)
        .collect()
        .await;
    let mut counts_by_index: Vec<Option<Result<HashMap<String, u64>, String>>> =
        (0..seeds.len()).map(|_| None).collect();
    for (index, result) in playcounts {
        counts_by_index[index] = Some(result);
    }
    let mut complete = Vec::with_capacity(seeds.len());
    for (mut release, counts) in seeds.drain(..).zip(counts_by_index) {
        release.header.tracks = release
            .track_uris
            .iter()
            .filter_map(|uri| by_uri.get(&uri_of(uri)).cloned())
            .collect();
        if let Some(counts) = counts {
            match counts {
                Ok(counts) => apply_playcounts(&mut release.header.tracks, &counts),
                Err(error) => eprintln!("album play counts unavailable: {error}"),
            }
        }
        complete.push(release.header);
    }
    Ok(ArtistCataloguePage {
        releases: complete,
        total,
        next_offset: (end < total).then_some(end),
    })
}

fn context_page_track_uris(
    page: &librespot_protocol::context_page::ContextPage,
) -> Vec<SpotifyUri> {
    page.tracks
        .iter()
        .filter_map(|track| SpotifyUri::from_uri(track.uri()).ok())
        .collect()
}

fn context_page_next_cursor(
    page: &librespot_protocol::context_page::ContextPage,
) -> Option<String> {
    page.next_page_url
        .clone()
        .filter(|url| !url.is_empty())
        .or_else(|| {
            (page.tracks.is_empty())
                .then(|| page.page_url.clone())
                .flatten()
                .filter(|url| !url.is_empty())
        })
}

async fn liked_song_page_uris(
    session: &Session,
    cursor: Option<&str>,
    what: &str,
) -> Result<(Vec<SpotifyUri>, Option<String>), String> {
    if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
        let payload = spclient_read(|| async { session.spclient().get_next_page(cursor).await })
            .await
            .map_err(|error| format!("{what} page request failed: {error}"))?;
        let json = std::str::from_utf8(&payload)
            .map_err(|error| format!("{what} page was not utf-8: {error}"))?;
        let page = protobuf_json_mapping::parse_from_str::<
            librespot_protocol::context_page::ContextPage,
        >(json)
        .map_err(|error| format!("unparseable {what} page: {error}"))?;
        Ok((
            context_page_track_uris(&page),
            context_page_next_cursor(&page),
        ))
    } else {
        let context_uri = format!("spotify:user:{}:collection", session.username());
        let context = spclient_read(|| async { session.spclient().get_context(&context_uri).await })
            .await
            .map_err(|error| format!("{what} request failed: {error}"))?;
        let uris = context
            .pages
            .iter()
            .flat_map(context_page_track_uris)
            .collect();
        let next_cursor = context.pages.iter().find_map(context_page_next_cursor);
        Ok((uris, next_cursor))
    }
}

/// One explicitly paginated page of Saved Tracks.
pub async fn liked_songs_browse(
    session: &Session,
    cursor: Option<&str>,
) -> Result<LikedSongsPage, String> {
    let (uris, next_cursor) = liked_song_page_uris(session, cursor, "liked songs").await?;
    let tracks = fetch_tracks(session, uris.iter()).await?;
    Ok(LikedSongsPage {
        tracks,
        next_cursor,
    })
}

/// One page of Saved Tracks as bare URIs (no track metadata resolution).
pub async fn liked_song_uris_browse(
    session: &Session,
    cursor: Option<&str>,
) -> Result<LikedUrisPage, String> {
    let (uris, next_cursor) = liked_song_page_uris(session, cursor, "liked song uris").await?;
    Ok(LikedUrisPage {
        uris: uris.iter().map(uri_of).collect(),
        next_cursor,
    })
}

// ---------------------------------------------------------------------------
// shared Pathfinder GraphQL wrappers and helpers
// ---------------------------------------------------------------------------

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn pathfinder_body(operation: &str, hash: &str, variables: serde_json::Value) -> String {
    serde_json::json!({
        "operationName": operation,
        "variables": variables,
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } },
    })
    .to_string()
}

fn json_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    value.and_then(|value| match value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text) => text.parse().ok(),
        _ => None,
    })
}

fn json_u32(value: Option<&serde_json::Value>) -> Option<u32> {
    json_u64(value).and_then(|value| u32::try_from(value).ok())
}

fn positive_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    json_u64(value).filter(|&count| count > 0)
}

#[derive(Deserialize)]
#[serde(default)]
struct GqlResponse<T> {
    data: Option<T>,
    errors: Option<Vec<serde_json::Value>>,
}

impl<T> Default for GqlResponse<T> {
    fn default() -> Self {
        Self { data: None, errors: None }
    }
}

impl<T> GqlResponse<T> {
    fn extract<U>(
        self,
        f: impl FnOnce(T) -> Option<U>,
        missing: &str,
        rejected: &str,
    ) -> Result<U, String> {
        self.data.and_then(f).ok_or_else(|| {
            if self.errors.as_deref().unwrap_or_default().is_empty() {
                missing.to_owned()
            } else {
                rejected.to_owned()
            }
        })
    }
}

#[derive(Deserialize)]
#[serde(default, bound(deserialize = "T: Deserialize<'de>"))]
struct Items<T> {
    #[serde(deserialize_with = "null_as_default")]
    items: Vec<T>,
}

impl<T> Default for Items<T> {
    fn default() -> Self {
        Self { items: Vec::new() }
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct Data<T> {
    data: Option<T>,
}

impl<T> Default for Data<T> {
    fn default() -> Self {
        Self { data: None }
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct Item<T> {
    item: Option<T>,
}

impl<T> Default for Item<T> {
    fn default() -> Self {
        Self { item: None }
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct TrackSlot<T> {
    track: Option<T>,
}

impl<T> Default for TrackSlot<T> {
    fn default() -> Self {
        Self { track: None }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct NamedJson {
    name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct UrlJson {
    url: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ImageSet {
    #[serde(deserialize_with = "null_as_default")]
    sources: Vec<ImageSourceJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ImageSourceJson {
    url: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ReleaseDateJson {
    isoString: Option<String>,
    year: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistVisualsJson {
    avatarImage: Option<ImageSet>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SearchArtistJson {
    uri: Option<String>,
    profile: Option<NamedJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PlaycountTrack {
    uri: Option<String>,
    playcount: Option<serde_json::Value>,
}

// ---------------------------------------------------------------------------
// track credits (queryTrackCreditsGroupedModal)
// ---------------------------------------------------------------------------

fn credit_artist_id(uri: &str) -> String {
    uri.strip_prefix("spotify:artist:")
        .filter(|id| is_base62_id(id))
        .unwrap_or_default()
        .to_owned()
}

/// Songwriter/producer/performer credits for one track (on-demand only).
pub async fn track_credits_browse(session: &Session, id: &str) -> Result<TrackCredits, String> {
    let uri = spotify_uri("track", id)?;
    let track_uri = uri_of(&uri);
    let payload = pathfinder_post(session, &track_credits_body(&track_uri), "credits").await?;
    let parsed: GqlResponse<CreditsDataJson> = serde_json::from_slice(&payload)
        .map_err(|error| format!("unparseable credits response: {error}"))?;
    let credits = track_credits_from_query(&parsed, &track_uri);
    if credits.groups.is_empty() {
        return Err("Spotify returned no credits for this track".to_owned());
    }
    Ok(credits)
}

const TRACK_CREDITS_QUERY_HASH: &str =
    "f135fb9be58a72d041ab5d214d817021a272405d883860468e2627afb01a3ca9";
const TRACK_CREDITS_CONTRIBUTOR_LIMIT: u32 = 100;

fn track_credits_body(track_uri: &str) -> String {
    pathfinder_body(
        "queryTrackCreditsGroupedModal",
        TRACK_CREDITS_QUERY_HASH,
        serde_json::json!({
            "trackUri": track_uri,
            "contributorsLimit": TRACK_CREDITS_CONTRIBUTOR_LIMIT,
            "contributorsOffset": 0,
        }),
    )
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct CreditsDataJson {
    trackUnion: Option<TrackUnionJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct TrackUnionJson {
    name: Option<String>,
    creditsTrait: Option<CreditsTraitJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CreditsTraitJson {
    contributors: Option<Items<ContributorJson>>,
    sources: Option<Items<NamedJson>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ContributorJson {
    name: Option<String>,
    role: Option<String>,
    uri: Option<String>,
    url: Option<String>,
    reference: Option<UrlJson>,
    roleGroup: Option<NamedJson>,
}

/// Groups contributors by `roleGroup` in first-seen order and merges duplicate
/// person entries within each bucket.
fn track_credits_from_query(
    parsed: &GqlResponse<CreditsDataJson>,
    track_uri: &str,
) -> TrackCredits {
    let track = parsed
        .data
        .as_ref()
        .and_then(|data| data.trackUnion.as_ref());
    let credits = track.and_then(|track| track.creditsTrait.as_ref());

    let mut roles: Vec<CreditRole> = Vec::new();
    for item in credits.iter().flat_map(|credits| {
        credits
            .contributors
            .as_ref()
            .map(|contributors| contributors.items.as_slice())
            .unwrap_or_default()
    }) {
        let Some(name) = item.name.clone().filter(|name| !name.is_empty()) else {
            continue;
        };
        let group_title = item
            .roleGroup
            .as_ref()
            .and_then(|group| group.name.clone())
            .unwrap_or_else(|| "Other".to_owned());
        let group = match roles.iter_mut().find(|role| role.title == group_title) {
            Some(existing) => existing,
            None => {
                roles.push(CreditRole {
                    title: group_title,
                    contributors: Vec::new(),
                });
                roles.last_mut().expect("just pushed")
            }
        };

        let role = item.role.clone().unwrap_or_default();
        let uri = item.uri.clone().unwrap_or_default();
        let url = item
            .url
            .clone()
            .or_else(|| {
                item.reference
                    .as_ref()
                    .and_then(|reference| reference.url.clone())
            })
            .unwrap_or_default();
        if let Some(existing) = group.contributors.iter_mut().find(|artist| {
            (!uri.is_empty() && artist.uri == uri)
                || (uri.is_empty() && artist.uri.is_empty() && artist.name == name)
        }) {
            if !role.is_empty() && !existing.subroles.contains(&role) {
                existing.subroles.push(role);
            }
            if existing.url.is_empty() && !url.is_empty() {
                existing.url = url;
            }
            continue;
        }
        group.contributors.push(CreditArtist {
            id: credit_artist_id(&uri),
            uri,
            url,
            name,
            subroles: if role.is_empty() {
                Vec::new()
            } else {
                vec![role]
            },
        });
    }

    TrackCredits {
        track_uri: track_uri.to_owned(),
        track_name: track
            .and_then(|track| track.name.clone())
            .unwrap_or_default(),
        groups: roles,
        source: credits
            .and_then(|credits| credits.sources.as_ref())
            .map(|sources| {
                sources
                    .items
                    .iter()
                    .filter_map(|source| source.name.clone())
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default(),
    }
}

// ---------------------------------------------------------------------------
// search (pathfinder searchDesktop)
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct SearchDesktopData {
    searchV2: Option<SearchV2Json>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct SearchV2Json {
    /// Aliases match the fallback persisted query's pre-V2 section keys.
    #[serde(alias = "topResults")]
    topResultsV2: SearchTopSectionJson,
    tracksV2: Items<Item<Data<TrackHitJson>>>,
    #[serde(alias = "albums")]
    albumsV2: Items<Data<AlbumHitJson>>,
    artists: Items<Data<ArtistHitJson>>,
    playlists: Option<Items<Data<PlaylistHitJson>>>,
    podcasts: Option<Items<SearchPodcastWrapperJson>>,
    episodes: Option<Items<SearchPodcastWrapperJson>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct SearchTopSectionJson {
    #[serde(deserialize_with = "null_as_default")]
    itemsV2: Vec<Item<Data<SearchTopDataJson>>>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum SearchTopDataJson {
    Track(TrackHitJson),
    Album(AlbumHitJson),
    Artist(ArtistHitJson),
    Playlist(PlaylistHitJson),
    Podcast(PodcastHitJson),
    Episode(PodcastHitJson),
    #[serde(other)]
    Unsupported,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SearchPodcastWrapperJson {
    data: Option<PodcastHitJson>,
    item: Option<Data<PodcastHitJson>>,
}

impl SearchPodcastWrapperJson {
    fn hit(&self) -> Option<&PodcastHitJson> {
        self.data
            .as_ref()
            .or_else(|| self.item.as_ref().and_then(|item| item.data.as_ref()))
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct PodcastHitJson {
    uri: Option<String>,
    name: Option<String>,
    publisher: Option<NamedJson>,
    coverArt: Option<ImageSet>,
    description: Option<String>,
    duration: Option<DurationJson>,
    podcastV2: Option<Data<PodcastIdentityJson>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PodcastIdentityJson {
    uri: Option<String>,
    name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct PlaylistHitJson {
    #[serde(rename = "__typename")]
    typename: Option<String>,
    uri: Option<String>,
    name: Option<String>,
    description: Option<String>,
    ownerV2: Option<Data<PlaylistOwnerJson>>,
    images: Option<Items<ImageSet>>,
    content: Option<PlaylistContentJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PlaylistOwnerJson {
    username: Option<String>,
    name: Option<String>,
    uri: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct PlaylistContentJson {
    totalCount: Option<serde_json::Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct TrackHitJson {
    uri: Option<String>,
    name: Option<String>,
    #[serde(deserialize_with = "null_as_default")]
    artists: Items<SearchArtistJson>,
    albumOfTrack: Option<AlbumOfTrackJson>,
    duration: Option<DurationJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct AlbumHitJson {
    uri: Option<String>,
    name: Option<String>,
    #[serde(deserialize_with = "null_as_default")]
    artists: Items<SearchArtistJson>,
    coverArt: Option<ImageSet>,
    date: Option<ReleaseDateJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ArtistHitJson {
    uri: Option<String>,
    name: Option<String>,
    profile: Option<NamedJson>,
    visuals: Option<ArtistVisualsJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct AlbumOfTrackJson {
    uri: Option<String>,
    name: Option<String>,
    coverArt: Option<ImageSet>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct DurationJson {
    totalMilliseconds: Option<serde_json::Value>,
}

fn hit_id(raw_uri: Option<&str>) -> String {
    raw_uri
        .and_then(|uri| uri.rsplit(':').next())
        .unwrap_or_default()
        .to_owned()
}

const HIT_IMAGE_MIN_WIDTH: u32 = 300;

/// Smallest image source at least [`HIT_IMAGE_MIN_WIDTH`] px wide, or the
/// widest available when all sources are smaller (sources arrive unsorted).
fn hit_image(cover: Option<&ImageSet>) -> Option<String> {
    let sources = &cover?.sources;
    let width = |source: &&ImageSourceJson| source.width.unwrap_or(0);
    sources
        .iter()
        .filter(|source| width(source) >= HIT_IMAGE_MIN_WIDTH)
        .min_by_key(width)
        .or_else(|| sources.iter().max_by_key(width))
        .and_then(|source| source.url.clone())
        .filter(|url| !url.is_empty())
}

fn artist_name(artist: &SearchArtistJson) -> String {
    artist
        .profile
        .as_ref()
        .and_then(|profile| profile.name.clone())
        .unwrap_or_default()
}

fn track_ref_from_hit(hit: &TrackHitJson) -> TrackRef {
    let raw_duration = hit.duration.as_ref().and_then(|d| d.totalMilliseconds.as_ref());
    let duration_ms = json_u32(raw_duration).unwrap_or(0);
    let invalid_duration = raw_duration.is_some() && duration_ms == 0;
    TrackRef {
        id: hit_id(hit.uri.as_deref()),
        uri: hit.uri.clone().unwrap_or_default(),
        name: hit.name.clone().unwrap_or_default(),
        artist_names: hit.artists.items.iter().map(artist_name).collect(),
        artist_ids: hit
            .artists
            .items
            .iter()
            .map(|artist| hit_id(artist.uri.as_deref()))
            .collect(),
        artist_id: hit
            .artists
            .items
            .first()
            .map(|artist| hit_id(artist.uri.as_deref()))
            .unwrap_or_default(),
        album_id: hit
            .albumOfTrack
            .as_ref()
            .map(|album| hit_id(album.uri.as_deref()))
            .unwrap_or_default(),
        album_name: hit
            .albumOfTrack
            .as_ref()
            .and_then(|album| album.name.clone())
            .unwrap_or_default(),
        cover_url: hit
            .albumOfTrack
            .as_ref()
            .and_then(|album| hit_image(album.coverArt.as_ref()))
            .unwrap_or_default(),
        duration_ms,
        unavailable: invalid_duration,
        unavailable_reason: invalid_duration.then(|| "invalid track duration".to_owned()),
        ..TrackRef::default()
    }
}

fn album_ref_from_hit(hit: &AlbumHitJson) -> AlbumRef {
    AlbumRef {
        id: hit_id(hit.uri.as_deref()),
        uri: hit.uri.clone().unwrap_or_default(),
        name: hit.name.clone().unwrap_or_default(),
        artist_names: hit.artists.items.iter().map(artist_name).collect(),
        artist_ids: hit
            .artists
            .items
            .iter()
            .map(|artist| hit_id(artist.uri.as_deref()))
            .collect(),
        cover_url: hit_image(hit.coverArt.as_ref()).unwrap_or_default(),
        year: hit
            .date
            .as_ref()
            .and_then(|date| date.year)
            .filter(|year| *year > 0),
    }
}

fn artist_ref_from_hit(hit: &ArtistHitJson) -> ArtistRef {
    ArtistRef {
        id: hit_id(hit.uri.as_deref()),
        uri: hit.uri.clone().unwrap_or_default(),
        name: hit
            .name
            .clone()
            .or_else(|| {
                hit.profile
                    .as_ref()
                    .and_then(|profile| profile.name.clone())
            })
            .unwrap_or_default(),
        cover_url: hit_image(
            hit.visuals
                .as_ref()
                .and_then(|visuals| visuals.avatarImage.as_ref()),
        )
        .unwrap_or_default(),
    }
}

fn playlist_ref_from_hit(hit: &PlaylistHitJson) -> PlaylistRef {
    let owner = hit.ownerV2.as_ref().and_then(|owner| owner.data.as_ref());
    let owner_id = owner
        .and_then(|owner| owner.username.clone())
        .filter(|username| !username.is_empty())
        .or_else(|| owner.map(|owner| hit_id(owner.uri.as_deref())))
        .unwrap_or_default();
    let owner_name = owner
        .and_then(|owner| owner.name.clone())
        .unwrap_or_default();
    PlaylistRef {
        id: hit_id(hit.uri.as_deref()),
        uri: hit.uri.clone().unwrap_or_default(),
        name: hit.name.clone().unwrap_or_default(),
        description: hit
            .description
            .as_deref()
            .and_then(playlist_description)
            .unwrap_or_default(),
        owner: PlaylistRef::display_owner(&owner_id, &owner_name),
        owner_id,
        cover_url: hit
            .images
            .as_ref()
            .and_then(|images| hit_image(images.items.first()))
            .unwrap_or_default(),
        tracks_total: hit
            .content
            .as_ref()
            .and_then(|content| json_u32(content.totalCount.as_ref()))
            .unwrap_or(0),
        ..PlaylistRef::default()
    }
}

/// Drops hits missing an id or name and deduplicates by id in service order.
fn openable_by_id<T>(items: Vec<T>, identity: impl Fn(&T) -> (&str, &str)) -> Vec<T> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| {
            let (id, name) = identity(item);
            !id.is_empty() && !name.is_empty() && seen.insert(id.to_owned())
        })
        .collect()
}

fn top_match_rank(query: &str, name: &str) -> u8 {
    let query = query.trim().to_lowercase();
    let name = name.trim().to_lowercase();
    if query.is_empty() || name.is_empty() {
        return 0;
    }
    if name == query {
        return 3;
    }
    if name.starts_with(&query) {
        return 2;
    }
    if name.split_whitespace().any(|word| word.starts_with(&query)) {
        return 1;
    }
    0
}

fn podcast_show_hit(hit: &PodcastHitJson) -> Option<ShowRef> {
    let uri = hit.uri.as_deref()?;
    let SpotifyUri::Show { id } = SpotifyUri::from_uri(uri).ok()? else {
        return None;
    };
    let name = hit.name.as_deref()?.trim();
    if name.is_empty() {
        return None;
    }
    Some(ShowRef {
        id: id.to_base62().ok()?,
        uri: uri.to_owned(),
        name: name.to_owned(),
        publisher: hit
            .publisher
            .as_ref()
            .and_then(|publisher| publisher.name.clone())
            .unwrap_or_default(),
        description: hit.description.clone().unwrap_or_default(),
        cover_url: hit_image(hit.coverArt.as_ref()).unwrap_or_default(),
    })
}

fn podcast_episode_hit(hit: &PodcastHitJson) -> Option<EpisodeRef> {
    let uri = hit.uri.as_deref()?;
    let SpotifyUri::Episode { id } = SpotifyUri::from_uri(uri).ok()? else {
        return None;
    };
    let name = hit.name.as_deref()?.trim();
    if name.is_empty() {
        return None;
    }
    let id = id.to_base62().ok()?;
    let show = hit.podcastV2.as_ref().and_then(|podcast| podcast.data.as_ref());
    let show_id = show
        .and_then(|show| show.uri.as_deref())
        .and_then(|uri| match SpotifyUri::from_uri(uri).ok()? {
            SpotifyUri::Show { id } => id.to_base62().ok(),
            _ => None,
        })
        .unwrap_or_default();
    let show_name = show.and_then(|show| show.name.clone()).unwrap_or_default();
    let cover_url = hit_image(hit.coverArt.as_ref());
    let duration_ms = hit
        .duration
        .as_ref()
        .and_then(|duration| json_u32(duration.totalMilliseconds.as_ref()))
        .unwrap_or_default();
    Some(EpisodeRef {
        show_id: show_id.clone(),
        show_name: show_name.clone(),
        description: hit.description.clone().unwrap_or_default(),
        track: TrackRef {
            id,
            uri: uri.to_owned(),
            name: name.to_owned(),
            artist_names: (!show_name.is_empty())
                .then(|| show_name.clone())
                .into_iter()
                .collect(),
            album_id: show_id,
            album_name: show_name,
            cover_url: cover_url.unwrap_or_default(),
            duration_ms,
            unavailable: true,
            unavailable_reason: Some("Open this episode to check audio availability".to_owned()),
            ..TrackRef::default()
        },
        ..EpisodeRef::default()
    })
}

/// Picks the best name match from `topResultsV2`, using Spotify's ranking to break ties.
fn search_top_ref(query: &str, section: &SearchTopSectionJson) -> Option<SearchTopRef> {
    section
        .itemsV2
        .iter()
        .filter_map(|entry| entry.item.as_ref()?.data.as_ref())
        .filter_map(|data| {
            let (top, id, name) = match data {
                SearchTopDataJson::Track(hit) => {
                    let r = track_ref_from_hit(hit);
                    let (id, name) = (r.id.clone(), r.name.clone());
                    (SearchTopRef::Track(r), id, name)
                }
                SearchTopDataJson::Album(hit) => {
                    let r = album_ref_from_hit(hit);
                    let (id, name) = (r.id.clone(), r.name.clone());
                    (SearchTopRef::Album(r), id, name)
                }
                SearchTopDataJson::Artist(hit) => {
                    let r = artist_ref_from_hit(hit);
                    let (id, name) = (r.id.clone(), r.name.clone());
                    (SearchTopRef::Artist(r), id, name)
                }
                SearchTopDataJson::Playlist(hit) => {
                    let r = playlist_ref_from_hit(hit);
                    let (id, name) = (r.id.clone(), r.name.clone());
                    (SearchTopRef::Playlist(r), id, name)
                }
                SearchTopDataJson::Podcast(hit) => {
                    let r = podcast_show_hit(hit)?;
                    let (id, name) = (r.id.clone(), r.name.clone());
                    (SearchTopRef::Show(r), id, name)
                }
                SearchTopDataJson::Episode(hit) => {
                    let r = podcast_episode_hit(hit)?;
                    let (id, name) = (r.track.id, r.track.name);
                    (SearchTopRef::Episode { uri: r.track.uri }, id, name)
                }
                SearchTopDataJson::Unsupported => return None,
            };
            (!id.is_empty() && !name.is_empty()).then(|| (top_match_rank(query, &name), top))
        })
        .enumerate()
        .max_by_key(|(index, (rank, _))| (*rank, std::cmp::Reverse(*index)))
        .map(|(_, (_, top))| top)
}

fn openable_playlist_ref(item: &Data<PlaylistHitJson>) -> Option<PlaylistRef> {
    let hit = item.data.as_ref()?;
    if hit.typename.as_deref() != Some("Playlist") {
        return None;
    }
    let reference = playlist_ref_from_hit(hit);
    (!reference.id.is_empty() && !reference.name.is_empty()).then_some(reference)
}

fn artist_pick_from_pinned_item(pinned: &ArtistOverviewPinnedItemJson) -> Option<ArtistPick> {
    let data = pinned.itemV2.as_ref()?.data.as_ref()?;
    let typename = data.get("__typename").and_then(serde_json::Value::as_str)?;
    let item = match typename {
        "Playlist" => {
            let hit: PlaylistHitJson = serde_json::from_value(data.clone()).ok()?;
            ArtistPickItem::Playlist(playlist_ref_from_hit(&hit))
        }
        "Album" => {
            let hit: AlbumHitJson = serde_json::from_value(data.clone()).ok()?;
            ArtistPickItem::Album(album_ref_from_hit(&hit))
        }
        "Track" => {
            let hit: TrackHitJson = serde_json::from_value(data.clone()).ok()?;
            ArtistPickItem::Track(track_ref_from_hit(&hit))
        }
        _ => return None,
    };
    let (id, name) = match &item {
        ArtistPickItem::Playlist(playlist) => (&playlist.id, &playlist.name),
        ArtistPickItem::Album(album) => (&album.id, &album.name),
        ArtistPickItem::Track(track) => (&track.id, &track.name),
    };
    if id.is_empty() || name.is_empty() {
        return None;
    }
    Some(ArtistPick {
        comment: pinned
            .comment
            .as_deref()
            .map(str::trim)
            .filter(|comment| !comment.is_empty())
            .map(str::to_owned),
        item,
    })
}

fn overview_playlist_refs(section: Option<&Items<Data<PlaylistHitJson>>>) -> Vec<PlaylistRef> {
    let mut seen = HashSet::new();
    section
        .map(|section| section.items.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(openable_playlist_ref)
        .filter(|reference| seen.insert(reference.uri.clone()))
        .collect()
}

const SEARCH_DESKTOP_HASHES: &[&str] = &[
    "3c9d3f60dac5dea3876b6db3f534192b1c1d90032c4233c1bbaba526db41eb31",
    "21969b655b795601fb2d2204a4243188e75fdc6d3520e7b9cd3f4db2aff9591e",
];

const PATHFINDER_ENDPOINT: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
const ARTIST_OVERVIEW_SUCCESS_TTL: Duration = Duration::from_secs(5 * 60);
const ARTIST_OVERVIEW_FAILURE_TTL: Duration = Duration::from_secs(30);
const ARTIST_OVERVIEW_CACHE_CAPACITY: usize = 64;

static SONGWRITER_PLAYLIST_CACHE: LazyLock<
    Mutex<BoundedCache<String, Option<SongwriterPlaylist>>>,
> = LazyLock::new(|| {
    Mutex::new(BoundedCache::new(ARTIST_OVERVIEW_CACHE_CAPACITY, option_ttl))
});

/// Persisted `queryArtistOverview` documents newest first with their exact
/// declared variable shapes.
const ARTIST_OVERVIEW_SCHEMAS: &[ArtistOverviewSchema] = &[
    ArtistOverviewSchema {
        hash: "1ac33ddab5d39a3a9c27802774e6d78b9405cc188c6f75aed007df2a32737c72",
        variables: ArtistOverviewVariables::Locale,
    },
    ArtistOverviewSchema {
        hash: "ae0e2958a4ab645b35ca19ac04d0495ae12d9c5d7b7286217674801a9aab281a",
        variables: ArtistOverviewVariables::LocaleAndPreRelease,
    },
    ArtistOverviewSchema {
        hash: "5b9e64f43843fa3a9b6a98543600299b0a2cbbbccfdcdcef2402eb9c1017ca4c",
        variables: ArtistOverviewVariables::PreRelease,
    },
    ArtistOverviewSchema {
        hash: "d66221ea13998b2f81883c5187d174c8646e4041d67f5b1e103bc262d447e3a0",
        variables: ArtistOverviewVariables::UriOnly,
    },
];

#[derive(Clone, Copy)]
struct ArtistOverviewSchema {
    hash: &'static str,
    variables: ArtistOverviewVariables,
}

#[derive(Clone, Copy)]
enum ArtistOverviewVariables {
    LocaleAndPreRelease,
    Locale,
    PreRelease,
    UriOnly,
}

#[derive(Clone, Debug, Default)]
struct ArtistOverviewQuery {
    overview: ArtistOverview,
    top_playcounts: HashMap<String, u64>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ArtistOverviewCacheKey {
    artist_id: String,
    schema_hash: &'static str,
}

static ARTIST_OVERVIEW_CACHE: LazyLock<
    Mutex<BoundedCache<ArtistOverviewCacheKey, Option<ArtistOverviewQuery>>>,
> = LazyLock::new(|| {
    Mutex::new(BoundedCache::new(ARTIST_OVERVIEW_CACHE_CAPACITY, option_ttl))
});

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistOverviewUnionJson {
    profile: Option<ArtistOverviewProfileJson>,
    visuals: Option<ArtistOverviewVisualsJson>,
    stats: Option<ArtistOverviewStatsJson>,
    discography: Option<ArtistOverviewDiscographyJson>,
    relatedContent: Option<ArtistOverviewRelatedContentJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistOverviewProfileJson {
    biography: Option<ArtistBiographyJson>,
    playlistsV2: Option<Items<Data<PlaylistHitJson>>>,
    pinnedItem: Option<ArtistOverviewPinnedItemJson>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistOverviewPinnedItemJson {
    comment: Option<String>,
    itemV2: Option<Data<serde_json::Value>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ArtistBiographyJson {
    text: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistOverviewRelatedContentJson {
    relatedArtists: Option<Items<ArtistHitJson>>,
    discoveredOnV2: Option<Items<Data<PlaylistHitJson>>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistOverviewStatsJson {
    followers: Option<serde_json::Value>,
    monthlyListeners: Option<serde_json::Value>,
    worldRank: Option<serde_json::Value>,
    topCities: Option<Items<ArtistTopCityJson>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistTopCityJson {
    city: Option<String>,
    country: Option<String>,
    region: Option<String>,
    numberOfListeners: Option<serde_json::Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistOverviewDiscographyJson {
    topTracks: Option<Items<TrackSlot<PlaycountTrack>>>,
    popularReleasesAlbums: Option<Items<AlbumHitJson>>,
    popularReleasesSingles: Option<Items<AlbumHitJson>>,
    popularReleasesCompilations: Option<Items<AlbumHitJson>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct ArtistOverviewVisualsJson {
    avatarImage: Option<ImageSet>,
    gallery: Option<Items<ImageSet>>,
}

fn artist_overview_body(artist_uri: &str, schema: ArtistOverviewSchema) -> String {
    let variables = match schema.variables {
        ArtistOverviewVariables::LocaleAndPreRelease => serde_json::json!({
            "uri": artist_uri,
            "locale": "",
            "preReleaseV2": false,
        }),
        ArtistOverviewVariables::Locale => serde_json::json!({
            "uri": artist_uri,
            "locale": "",
        }),
        ArtistOverviewVariables::PreRelease => serde_json::json!({
            "uri": artist_uri,
            "preReleaseV2": false,
        }),
        ArtistOverviewVariables::UriOnly => serde_json::json!({
            "uri": artist_uri,
        }),
    };
    pathfinder_body("queryArtistOverview", schema.hash, variables)
}

/// Widest source of an editorial image, keeping only positive dimensions so
/// missing/zero axes degrade to unmeasured instead of poisoning aspect ratios.
fn overview_largest_image(image: Option<&ImageSet>) -> Option<ArtistImage> {
    let source = image?
        .sources
        .iter()
        .filter(|source| source.url.as_deref().is_some_and(|url| !url.is_empty()))
        .max_by_key(|source| source.width.unwrap_or(0))?;
    Some(ArtistImage {
        url: source.url.clone()?,
        width: source.width.filter(|width| *width > 0),
        height: source.height.filter(|height| *height > 0),
    })
}

fn parse_artist_overview_payload(payload: &[u8]) -> Result<ArtistOverviewQuery, String> {
    let response: GqlResponse<ArtistUnionData<ArtistOverviewUnionJson>> =
        serde_json::from_slice(payload)
            .map_err(|error| format!("unparseable artist overview response: {error}"))?;
    let artist = response.extract(
        |data| data.artistUnion,
        "artist overview response contained no artist",
        "artist overview document was rejected",
    )?;

    let profile = artist.profile.as_ref();
    let stats = artist.stats.as_ref();
    let discography = artist.discography.as_ref();
    let visuals = artist.visuals.as_ref();
    let header_image_url =
        overview_largest_image(visuals.and_then(|v| v.avatarImage.as_ref()))
            .map(|image| image.url);
    let biography_images = visuals
        .and_then(|visuals| visuals.gallery.as_ref())
        .map(|gallery| gallery.items.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|image| overview_largest_image(Some(image)))
        .collect();
    let biography = profile
        .and_then(|profile| profile.biography.as_ref())
        .and_then(|biography| biography.text.as_deref())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let followers = stats.and_then(|stats| positive_u64(stats.followers.as_ref()));
    let monthly_listeners = stats.and_then(|stats| positive_u64(stats.monthlyListeners.as_ref()));
    let world_rank = stats
        .and_then(|stats| positive_u64(stats.worldRank.as_ref()))
        .and_then(|rank| u32::try_from(rank).ok());
    let top_cities = stats
        .and_then(|stats| stats.topCities.as_ref())
        .map(|cities| cities.items.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|city| {
            let city_name = city.city.clone().filter(|name| !name.is_empty())?;
            Some(ArtistTopCity {
                city: city_name,
                country: city.country.clone().unwrap_or_default(),
                region: city.region.clone().unwrap_or_default(),
                listeners: positive_u64(city.numberOfListeners.as_ref()),
            })
        })
        .collect();
    let discovered_on = overview_playlist_refs(
        artist
            .relatedContent
            .as_ref()
            .and_then(|content| content.discoveredOnV2.as_ref()),
    );
    let artist_playlists =
        overview_playlist_refs(profile.and_then(|profile| profile.playlistsV2.as_ref()));
    let artist_pick = profile
        .and_then(|profile| profile.pinnedItem.as_ref())
        .and_then(artist_pick_from_pinned_item);

    // Preserve category and server ranking order; never re-sort popular releases.
    let mut popular_releases = Vec::new();
    let mut seen_releases = HashSet::new();
    if let Some(discography) = discography {
        for section in [
            discography.popularReleasesAlbums.as_ref(),
            discography.popularReleasesSingles.as_ref(),
            discography.popularReleasesCompilations.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            for release in &section.items {
                let release = album_ref_from_hit(release);
                if release.uri.is_empty() || release.name.is_empty() {
                    continue;
                }
                if seen_releases.insert(release.uri.clone()) {
                    popular_releases.push(release);
                }
            }
        }
    }

    let related_artists = artist
        .relatedContent
        .as_ref()
        .and_then(|content| content.relatedArtists.as_ref())
        .map(|artists| artists.items.as_slice())
        .unwrap_or_default()
        .iter()
        .map(artist_ref_from_hit)
        .filter(|artist| !artist.id.is_empty() && !artist.name.is_empty())
        .collect();

    let mut top_playcounts = HashMap::new();
    if let Some(items) = discography.and_then(|d| d.topTracks.as_ref()) {
        collect_playcount_items(items, &mut top_playcounts);
    }

    Ok(ArtistOverviewQuery {
        overview: ArtistOverview {
            biography,
            header_image_url,
            biography_images,
            popularity: None,
            followers,
            monthly_listeners,
            world_rank,
            top_cities,
            popular_releases,
            related_artists,
            discovered_on,
            artist_playlists,
            artist_pick,
        },
        top_playcounts,
    })
}

fn accept_artist_overview_attempt(
    last_error: &mut String,
    attempt: Result<Vec<u8>, String>,
) -> Option<ArtistOverviewQuery> {
    match attempt.and_then(|payload| parse_artist_overview_payload(&payload)) {
        Ok(overview) => Some(overview),
        Err(error) => {
            *last_error = error;
            None
        }
    }
}

async fn fetch_artist_overview(
    session: &Session,
    artist_uri: &str,
) -> Result<ArtistOverviewQuery, String> {
    let mut last_error = String::new();
    for schema in ARTIST_OVERVIEW_SCHEMAS {
        let body = artist_overview_body(artist_uri, *schema);
        let attempt = pathfinder_post(session, &body, "artist overview")
            .await
            .map_err(|error| format!("{}: {error}", schema.hash));
        if let Some(overview) = accept_artist_overview_attempt(&mut last_error, attempt) {
            return Ok(overview);
        }
    }
    Err(format!(
        "all {} artist overview documents failed ({last_error})",
        ARTIST_OVERVIEW_SCHEMAS.len()
    ))
}

async fn cached_artist_overview(
    session: &Session,
    artist_id: &str,
    artist_uri: &str,
) -> Option<ArtistOverviewQuery> {
    let key = ArtistOverviewCacheKey {
        artist_id: artist_id.to_owned(),
        schema_hash: ARTIST_OVERVIEW_SCHEMAS[0].hash,
    };
    if let Some(cached) = ARTIST_OVERVIEW_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
    {
        return cached;
    }

    let fetched = match fetch_artist_overview(session, artist_uri).await {
        Ok(overview) => Some(overview),
        Err(error) => {
            eprintln!("artist overview unavailable: {error}");
            None
        }
    };
    ARTIST_OVERVIEW_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, fetched.clone());
    fetched
}

const ALBUM_TRACKS_QUERY_HASH: &str =
    "b9bfabef66ed756e5e13f68a942deb60bd4125ec1f1be8cc42769dc0259b4b10";
const ALBUM_TRACKS_PAGE_SIZE: usize = 50;

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct AlbumCountsData {
    albumUnion: Option<AlbumCountsUnion>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
#[allow(non_snake_case)]
struct AlbumCountsUnion {
    tracksV2: Option<Items<TrackSlot<PlaycountTrack>>>,
}

fn collect_playcount_items(
    items: &Items<TrackSlot<PlaycountTrack>>,
    counts: &mut HashMap<String, u64>,
) {
    for track in items.items.iter().filter_map(|item| item.track.as_ref()) {
        let Some(uri) = track.uri.as_ref().filter(|uri| !uri.is_empty()) else {
            continue;
        };
        let Some(count) = positive_u64(track.playcount.as_ref()) else {
            continue;
        };
        counts.insert(uri.clone(), count);
    }
}

fn apply_playcounts(tracks: &mut [TrackRef], counts: &HashMap<String, u64>) {
    for track in tracks {
        track.play_count = counts.get(&track.uri).copied();
    }
}

fn album_tracks_body(album_uri: &str, offset: usize, limit: usize) -> String {
    pathfinder_body(
        "queryAlbumTracks",
        ALBUM_TRACKS_QUERY_HASH,
        serde_json::json!({ "uri": album_uri, "offset": offset, "limit": limit }),
    )
}

async fn album_playcounts(
    session: &Session,
    album_uri: &str,
    track_count: usize,
) -> Result<HashMap<String, u64>, String> {
    const ALBUM_PLAYCOUNT_PAGE_CONCURRENCY: usize = 4;
    if track_count == 0 {
        return Ok(HashMap::new());
    }
    let mut pages = Vec::new();
    let mut offset = 0;
    while offset < track_count {
        let limit = (track_count - offset).min(ALBUM_TRACKS_PAGE_SIZE);
        pages.push((offset, limit));
        offset += limit;
    }
    let payloads: Vec<Vec<u8>> = stream::iter(pages)
        .map(|(offset, limit)| async move {
            let body = album_tracks_body(album_uri, offset, limit);
            pathfinder_post(session, &body, "album play counts").await
        })
        .buffer_unordered(ALBUM_PLAYCOUNT_PAGE_CONCURRENCY)
        .try_collect()
        .await?;
    let mut counts = HashMap::new();
    for payload in payloads {
        let parsed: GqlResponse<AlbumCountsData> = serde_json::from_slice(&payload)
            .map_err(|error| format!("unparseable album play-count response: {error}"))?;
        if let Some(items) = parsed
            .data
            .as_ref()
            .and_then(|data| data.albumUnion.as_ref())
            .and_then(|album| album.tracksV2.as_ref())
        {
            collect_playcount_items(items, &mut counts);
        }
    }
    if counts.is_empty() {
        return Err("Spotify returned no play counts for this album".to_owned());
    }
    Ok(counts)
}

fn search_desktop_body(query: &str, limit: usize, hash: &str) -> String {
    pathfinder_body(
        "searchDesktop",
        hash,
        serde_json::json!({
            "searchTerm": query,
            "offset": 0,
            "limit": limit.clamp(1, MAX_SEARCH_LIMIT),
            "numberOfTopResults": 5,
            "includeArtistHasConcertsField": false,
            "includeAudiobooks": false,
            "includeAuthors": false,
            "includePreReleases": false,
        }),
    )
}

struct PathfinderError {
    message: String,
    retry_next_hash: bool,
}

fn pathfinder_http_retries_next_hash(
    kind: librespot_core::error::ErrorKind,
    status: Option<u16>,
) -> bool {
    if browse_error_is_transient(kind, status) {
        return false;
    }
    match status {
        Some(401 | 403) | None => false,
        Some(_) => true,
    }
}

/// POSTs one persisted-query body to Pathfinder with login5 bearer + client
/// token, retrying transient transport/5xx errors with bounded backoff.
async fn pathfinder_post_typed(
    session: &Session,
    body: &str,
    what: &str,
) -> Result<Vec<u8>, PathfinderError> {
    let token = session
        .login5()
        .auth_token()
        .await
        .map_err(|error| PathfinderError {
            message: format!("{what} authentication failed: {error}"),
            retry_next_hash: false,
        })?;
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(PATHFINDER_ENDPOINT)
        .header("Content-Type", "application/json")
        .header(
            "Authorization",
            format!("{} {}", token.token_type, token.access_token),
        );
    if let Ok(client_token) = session.spclient().client_token().await {
        builder = builder.header("client-token", client_token.as_str());
    }
    let request = builder
        .body(Bytes::from(body.to_owned()))
        .map_err(|error| PathfinderError {
            message: format!("{what} request construction failed: {error}"),
            retry_next_hash: false,
        })?;

    let backoffs = backoff_sequence(
        BROWSE_RETRY_ATTEMPTS,
        BROWSE_BACKOFF_BASE_MS,
        BROWSE_BACKOFF_MAX_MS,
    );
    let mut attempt = 0usize;
    loop {
        match session.http_client().request_body(request.clone()).await {
            Ok(bytes) => return Ok(bytes.to_vec()),
            Err(error) => {
                let status = http_status_of(&error);
                let transient = browse_error_is_transient(error.kind, status);
                if !transient || attempt >= backoffs.len() {
                    return Err(PathfinderError {
                        message: format!(
                            "{what} request failed after {} attempt(s) (last error: {error})",
                            attempt + 1,
                        ),
                        retry_next_hash: pathfinder_http_retries_next_hash(error.kind, status),
                    });
                }
                let backoff = backoffs[attempt];
                eprintln!(
                    "{what} request failed ({error}); retrying in {backoff} ms (attempt {}/{})",
                    attempt + 1,
                    backoffs.len() + 1,
                );
                tokio::time::sleep(Duration::from_millis(backoff)).await;
                attempt += 1;
            }
        }
    }
}

async fn pathfinder_post(session: &Session, body: &str, what: &str) -> Result<Vec<u8>, String> {
    pathfinder_post_typed(session, body, what)
        .await
        .map_err(|error| error.message)
}

fn parse_search_desktop_payload(payload: &[u8]) -> Result<SearchV2Json, String> {
    let response: GqlResponse<SearchDesktopData> = serde_json::from_slice(payload)
        .map_err(|error| format!("unparseable search response: {error}"))?;
    response.extract(
        |data| data.searchV2,
        "search response contained no results",
        "search persisted query was rejected",
    )
}

/// Search via Pathfinder `searchDesktop`, falling back across persisted-query hashes.
pub async fn search_browse(
    session: &Session,
    query: &str,
    limit: usize,
) -> Result<SearchBrowse, String> {
    if query.trim().is_empty() {
        return Err("search query must not be empty".to_owned());
    }
    let mut last_error = String::new();
    for hash in SEARCH_DESKTOP_HASHES {
        let body = search_desktop_body(query.trim(), limit, hash);
        let payload = match pathfinder_post_typed(session, &body, "search").await {
            Ok(payload) => payload,
            Err(error) if error.retry_next_hash => {
                last_error = error.message;
                continue;
            }
            Err(error) => return Err(error.message),
        };
        let search = match parse_search_desktop_payload(&payload) {
            Ok(search) => search,
            Err(error) => {
                last_error = error;
                continue;
            }
        };
        let mut shows = search
            .podcasts
            .as_ref()
            .into_iter()
            .flat_map(|section| section.items.iter())
            .filter_map(|item| item.hit().and_then(podcast_show_hit))
            .collect::<Vec<_>>();
        let mut episodes = search
            .episodes
            .as_ref()
            .into_iter()
            .flat_map(|section| section.items.iter())
            .filter_map(|item| item.hit().and_then(podcast_episode_hit))
            .collect::<Vec<_>>();
        for item in &search.topResultsV2.itemsV2 {
            match item.item.as_ref().and_then(|item| item.data.as_ref()) {
                Some(SearchTopDataJson::Podcast(hit)) => shows.extend(podcast_show_hit(hit)),
                Some(SearchTopDataJson::Episode(hit)) => episodes.extend(podcast_episode_hit(hit)),
                _ => {}
            }
        }
        let mut episodes = openable_by_id(episodes, |ep| (ep.track.id.as_str(), ep.track.name.as_str()));
        let episode_uris = episodes
            .iter()
            .filter_map(|episode| SpotifyUri::from_uri(&episode.track.uri).ok())
            .collect::<Vec<_>>();
        if !episode_uris.is_empty() {
            let policy = AvailabilityPolicy::for_session(session);
            if let Ok(resolved) = fetch_extended(
                session,
                episode_uris.iter(),
                ExtensionKind::EPISODE_V4,
                |uri, payload| parse_episode_payload(uri, payload, &policy),
            )
            .await
            {
                let mut by_uri = resolved
                    .into_iter()
                    .map(|episode| (episode.track.uri.clone(), episode))
                    .collect::<HashMap<_, _>>();
                for episode in &mut episodes {
                    if let Some(resolved) = by_uri.remove(&episode.track.uri) {
                        *episode = resolved;
                    }
                }
            }
        }
        return Ok(SearchBrowse {
            top: search_top_ref(query.trim(), &search.topResultsV2),
            tracks: search
                .tracksV2
                .items
                .iter()
                .filter_map(|wrapper| wrapper.item.as_ref()?.data.as_ref())
                .map(track_ref_from_hit)
                .collect(),
            albums: openable_by_id(
                search
                    .albumsV2
                    .items
                    .iter()
                    .filter_map(|wrapper| wrapper.data.as_ref())
                    .map(album_ref_from_hit)
                    .collect(),
                |album| (album.id.as_str(), album.name.as_str()),
            ),
            artists: openable_by_id(
                search
                    .artists
                    .items
                    .iter()
                    .filter_map(|wrapper| wrapper.data.as_ref())
                    .map(artist_ref_from_hit)
                    .collect(),
                |artist| (artist.id.as_str(), artist.name.as_str()),
            ),
            playlists: openable_by_id(
                search
                    .playlists
                    .as_ref()
                    .map(|section| section.items.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(openable_playlist_ref)
                    .collect(),
                |playlist| (playlist.id.as_str(), playlist.name.as_str()),
            ),
            shows: openable_by_id(shows, |show| (show.id.as_str(), show.name.as_str())),
            episodes,
        });
    }
    Err(format!(
        "search failed with all {} persisted-query hashes; last error: {last_error}",
        SEARCH_DESKTOP_HASHES.len()
    ))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use librespot_core::FileId;
    use librespot_core::date::Date;
    use librespot_metadata::album::{AlbumType, Discs};
    use librespot_metadata::artist::{Artists, Biography};
    use librespot_metadata::audio::file::{AudioFileFormat, AudioFiles};
    use librespot_metadata::image::{Image, ImageSize, PictureSize, PictureSizes};
    use librespot_metadata::playlist::attribute::PlaylistAttributes;
    use librespot_metadata::track::Tracks;
    use librespot_metadata::video::VideoFiles;
    use serde_json::json;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let ordinal = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "renderer-browse-test-{}-{ordinal}",
                std::process::id()
            ));
            Self(path)
        }

        fn audio_cache(&self) -> Cache {
            let audio = self.0.join("audio");
            std::fs::create_dir_all(&audio).unwrap();
            Cache::new(None::<&Path>, None::<&Path>, Some(audio.as_path()), None).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn file_id(byte: u8) -> FileId {
        FileId::from_raw(&[byte; 20])
    }

    fn image(size: ImageSize, byte: u8) -> Image {
        Image { id: file_id(byte), size, width: 300, height: 300 }
    }

    fn us_policy(filter_explicit: bool) -> AvailabilityPolicy {
        AvailabilityPolicy {
            country: "US".to_owned(),
            catalogue: "premium".to_owned(),
            filter_explicit,
        }
    }

    fn track_uri_t(id: &str) -> SpotifyUri {
        SpotifyUri::from_uri(&format!("spotify:track:{id}")).unwrap()
    }

    fn album_uri_t(id: &str) -> SpotifyUri {
        SpotifyUri::from_uri(&format!("spotify:album:{id}")).unwrap()
    }

    fn test_artist(id: &str, name: &str) -> Artist {
        Artist {
            id: SpotifyUri::from_uri(&format!("spotify:artist:{id}")).unwrap(),
            name: name.to_owned(),
            popularity: 0,
            top_tracks: Default::default(),
            albums: Default::default(),
            singles: Default::default(),
            compilations: Default::default(),
            appears_on_albums: Default::default(),
            external_ids: Default::default(),
            portraits: Default::default(),
            biographies: Default::default(),
            activity_periods: Default::default(),
            restrictions: Default::default(),
            related: Default::default(),
            is_portrait_album_cover: false,
            portrait_group: Default::default(),
            sales_periods: Default::default(),
            availabilities: Default::default(),
        }
    }

    fn test_album(id: &str, name: &str, artists: Vec<Artist>, covers: Images) -> Album {
        Album {
            id: album_uri_t(id),
            name: name.to_owned(),
            artists: Artists(artists),
            album_type: AlbumType::ALBUM,
            label: String::new(),
            date: Date::from_timestamp_ms(0).unwrap(),
            popularity: 0,
            covers,
            external_ids: Default::default(),
            discs: Discs::default(),
            reviews: Vec::new(),
            copyrights: Default::default(),
            restrictions: Default::default(),
            related: Default::default(),
            sale_periods: Default::default(),
            cover_group: Default::default(),
            original_title: String::new(),
            version_title: String::new(),
            type_str: String::new(),
            availability: Default::default(),
        }
    }

    fn test_track(id: &str, name: &str, duration: i32, album: Album, artists: Vec<Artist>) -> Track {
        Track {
            id: track_uri_t(id),
            name: name.to_owned(),
            album,
            artists: Artists(artists),
            number: 1,
            disc_number: 1,
            duration,
            popularity: 0,
            is_explicit: false,
            external_ids: Default::default(),
            restrictions: Default::default(),
            files: Default::default(),
            alternatives: Tracks::default(),
            sale_periods: Default::default(),
            previews: Default::default(),
            tags: Vec::new(),
            earliest_live_timestamp: Date::from_timestamp_ms(0).unwrap(),
            has_lyrics: false,
            availability: Default::default(),
            licensor: Default::default(),
            language_of_performance: Vec::new(),
            content_ratings: Default::default(),
            original_title: String::new(),
            version_title: String::new(),
            artists_with_role: Default::default(),
        }
    }

    fn test_episode(id: &str, name: &str) -> Episode {
        Episode {
            id: SpotifyUri::from_uri(&format!("spotify:episode:{id}")).unwrap(),
            name: name.to_owned(),
            duration: 12_345,
            audio: AudioFiles::default(),
            description: String::new(),
            number: 1,
            publish_time: Date::from_timestamp_ms(1_700_000_000_000).unwrap(),
            covers: Images::default(),
            language: String::new(),
            is_explicit: false,
            show_name: "A show".to_owned(),
            videos: VideoFiles::default(),
            video_previews: VideoFiles::default(),
            audio_previews: AudioFiles::default(),
            restrictions: Default::default(),
            freeze_frames: Images::default(),
            keywords: Vec::new(),
            allow_background_playback: true,
            availability: Default::default(),
            external_url: String::new(),
            episode_type: Default::default(),
            has_music_and_talk: false,
            content_rating: Default::default(),
            is_audiobook_chapter: false,
        }
    }

    fn search_v2(inner: &str) -> SearchV2Json {
        parse_search_desktop_payload(format!(r#"{{"data":{{"searchV2":{{{inner}}}}}}}"#).as_bytes())
            .unwrap()
    }

    fn search_playlist_section(body: &str) -> Vec<PlaylistRef> {
        let parsed = parse_search_desktop_payload(body.as_bytes()).unwrap();
        openable_by_id(
            parsed
                .playlists
                .as_ref()
                .map(|s| s.items.as_slice())
                .unwrap_or_default()
                .iter()
                .filter_map(openable_playlist_ref)
                .collect(),
            |p| (p.id.as_str(), p.name.as_str()),
        )
    }

    fn rootlist_page(revision: &str, total: usize, offset: usize, uris: &[String]) -> Vec<u8> {
        let items: Vec<_> = uris.iter().map(|uri| json!({"uri": uri})).collect();
        let metas: Vec<_> = uris.iter().map(|uri| json!({"attributes":{"name": uri}})).collect();
        serde_json::to_vec(&json!({
            "revision": revision,
            "length": total,
            "contents": {"pos": offset, "truncated": offset + uris.len() < total, "items": items, "metaItems": metas}
        }))
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn spclient_read_retries_unhandled_server_errors_but_not_native_retry_classes() {
        use std::cell::Cell;
        use librespot_core::http_client::HttpClientError;
        let attempts = Cell::new(0);
        let result = spclient_read(|| {
            let attempt = attempts.get() + 1;
            attempts.set(attempt);
            async move {
                if attempt == 3 {
                    Ok("recovered")
                } else {
                    Err(HttpClientError::StatusCode(http::StatusCode::BAD_GATEWAY).into())
                }
            }
        })
        .await;
        assert_eq!(result.unwrap(), "recovered");
        assert_eq!(attempts.get(), 3);
        for status in [
            http::StatusCode::BAD_GATEWAY,
            http::StatusCode::SERVICE_UNAVAILABLE,
            http::StatusCode::GATEWAY_TIMEOUT,
            http::StatusCode::NOT_FOUND,
            http::StatusCode::UNAUTHORIZED,
            http::StatusCode::TOO_MANY_REQUESTS,
        ] {
            attempts.set(0);
            let result: Result<(), _> = spclient_read(|| {
                attempts.set(attempts.get() + 1);
                async move { Err(HttpClientError::StatusCode(status).into()) }
            })
            .await;
            assert!(result.is_err());
            assert_eq!(
                attempts.get(),
                if status == http::StatusCode::BAD_GATEWAY { BROWSE_RETRY_ATTEMPTS + 1 } else { 1 },
                "HTTP {status} retry boundary"
            );
        }
    }

    #[test]
    fn retry_and_batch_metadata_helpers() {
        use librespot_protocol::entity_extension_data::{
            EntityExtensionData, EntityExtensionDataHeader,
        };
        use librespot_protocol::extended_metadata::EntityExtensionDataArray;
        use protobuf::well_known_types::any::Any;

        assert_eq!(backoff_sequence(3, 250, 2000), vec![250, 500, 1000]);
        assert_eq!(backoff_sequence(4, 250, 2000), vec![250, 500, 1000, 2000]);
        assert!(backoff_sequence(0, 250, 2000).is_empty());

        for (kind, status, expected) in [
            (ErrorKind::Unavailable, None, true),
            (ErrorKind::DeadlineExceeded, None, true),
            (ErrorKind::Unknown, Some(502), true),
            (ErrorKind::Unknown, Some(503), true),
            (ErrorKind::Unavailable, Some(503), true),
            (ErrorKind::Unknown, Some(400), false),
            (ErrorKind::Unknown, None, false),
            (ErrorKind::NotFound, None, false),
            (ErrorKind::ResourceExhausted, None, false),
            (ErrorKind::InvalidArgument, None, false),
        ] {
            assert_eq!(browse_error_is_transient(kind, status), expected);
        }

        let (a, b, c) = (
            track_uri_t("0123456789ABCDEFGHIJKL"),
            track_uri_t("1123456789ABCDEFGHIJKL"),
            track_uri_t("2123456789ABCDEFGHIJKL"),
        );
        let unique = dedupe_uris([&a, &b, &a, &c, &b].into_iter());
        assert_eq!(
            unique.iter().map(uri_of).collect::<Vec<_>>(),
            [uri_of(&a), uri_of(&b), uri_of(&c)]
        );
        let index = build_uri_index(&[a.clone(), b.clone(), a.clone()]);
        assert_eq!(index.get(&uri_of(&a)), Some(&0));
        assert_eq!(index.get(&uri_of(&b)), Some(&1));
        assert_eq!(index.len(), 2);

        assert_eq!(playlist_added_at(0), None);
        assert_eq!(playlist_added_at(-1), None);
        assert_eq!(playlist_added_at(1_725_000_123_456), Some(1_725_000_123_456));

        let uris: Vec<_> = (0..85).map(|i| track_uri_t(&format!("{i:0>21}0"))).collect();
        let chunks = metadata_chunks(&uris, 40);
        assert_eq!(chunks.iter().map(|ch| ch.len()).collect::<Vec<_>>(), [40, 40, 5]);
        assert!(chunks.iter().flat_map(|ch| ch.iter()).eq(uris.iter()));
        assert_eq!(metadata_chunks(&uris, 0).len(), 85);

        let request = build_batched_request(&[a.clone(), b.clone()], ExtensionKind::TRACK_V4, "US");
        assert_eq!(request.header.country, "US");
        assert_eq!(request.entity_request.len(), 2);
        assert_eq!(request.entity_request[0].entity_uri, uri_of(&a));
        assert_eq!(request.entity_request[1].entity_uri, uri_of(&b));
        assert!(request.entity_request.iter().all(|e| {
            e.query[0].extension_kind.enum_value_or(ExtensionKind::UNKNOWN_EXTENSION)
                == ExtensionKind::TRACK_V4
        }));

        let make_entry = |uri: &str, status: i32, payload: Option<Vec<u8>>| EntityExtensionData {
            entity_uri: uri.to_owned(),
            header: protobuf::MessageField::some(EntityExtensionDataHeader {
                status_code: status,
                ..Default::default()
            }),
            extension_data: payload
                .map(|value| {
                    protobuf::MessageField::some(Any {
                        type_url: "type.googleapis.com/spotify.metadata.Track".to_owned(),
                        value,
                        ..Default::default()
                    })
                })
                .unwrap_or_default(),
            ..Default::default()
        };
        let ok = make_entry("spotify:track:aaaaaaaaaaaaaaaaaaaaaa", 200, Some(vec![0xAA, 0xBB]));
        let response = BatchedExtensionResponse {
            extended_metadata: vec![
                EntityExtensionDataArray {
                    extension_kind: EnumOrUnknown::new(ExtensionKind::TRACK_V4),
                    extension_data: vec![
                        ok.clone(),
                        make_entry("spotify:track:bbbbbbbbbbbbbbbbbbbbbb", 404, None),
                        make_entry("spotify:track:cccccccccccccccccccccc", 200, None),
                    ],
                    ..Default::default()
                },
                EntityExtensionDataArray {
                    extension_kind: EnumOrUnknown::new(ExtensionKind::ALBUM_V4),
                    extension_data: vec![ok],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            collect_extension_payloads(&response, ExtensionKind::TRACK_V4).unwrap(),
            vec![("spotify:track:aaaaaaaaaaaaaaaaaaaaaa".to_owned(), vec![0xAA, 0xBB])]
        );
        for status in [500, 502, 503, 504, 429, 401, 403] {
            let err_resp = BatchedExtensionResponse {
                extended_metadata: vec![EntityExtensionDataArray {
                    extension_kind: EnumOrUnknown::new(ExtensionKind::TRACK_V4),
                    extension_data: vec![make_entry("spotify:track:0123456789ABCDEFGHIJKL", status, None)],
                    ..Default::default()
                }],
                ..Default::default()
            };
            let error = collect_extension_payloads(&err_resp, ExtensionKind::TRACK_V4).unwrap_err();
            if status >= 500 {
                assert_eq!(http_status_of(&error), Some(status as u16));
            }
        }
    }

    #[test]
    fn metadata_conversions_and_availability() {
        let images = Images(vec![image(ImageSize::SMALL, 0x11), image(ImageSize::DEFAULT, 0x22)]);
        let url = cover_url(&images).unwrap();
        assert_eq!(url.len(), COVER_BASE.len() + 40);
        assert!(url.starts_with(COVER_BASE) && url.ends_with(&"22".repeat(20)));
        assert!(cover_url(&Images(vec![image(ImageSize::LARGE, 0x33)])).unwrap().ends_with(&"33".repeat(20)));
        assert_eq!(cover_url(&Images::default()), None);

        let artist = test_artist("0123456789ABCDEFGHIJKL", "Test Artist");
        let mut album = test_album(
            "0abcdefghijklmnopqrstu",
            "Test Album",
            vec![artist.clone()],
            Images(vec![image(ImageSize::DEFAULT, 0x5a)]),
        );
        let converted_album = album_ref(&album);
        assert_eq!(converted_album.id, "0abcdefghijklmnopqrstu");
        assert_eq!(converted_album.artist_names, ["Test Artist"]);
        album.date = Date::from_timestamp_ms(1_388_534_400_000).unwrap();
        assert_eq!(album_year(&album), Some(2014));
        assert_eq!(album_ref(&album).year, Some(2014));
        // Year 0 placeholder (719_528 days before epoch) must yield None.
        album.date = Date::from_timestamp_ms(-719_528 * 86_400 * 1_000).unwrap();
        assert_eq!(album.date.as_utc().year(), 0);
        assert_eq!(album_year(&album), None);
        assert_eq!(album_ref(&album).year, None);

        let mut mut_artist = test_artist("0123456789ABCDEFGHIJKL", "Artist");
        assert_eq!(artist_portrait(&mut_artist), None);
        mut_artist.portrait_group = Images(vec![image(ImageSize::DEFAULT, 0xab)]);
        assert_eq!(artist_portrait(&mut_artist).as_deref(), Some(format!("{COVER_BASE}{}", "ab".repeat(20))).as_deref());
        mut_artist.portraits = Images(vec![image(ImageSize::DEFAULT, 0xcd)]);
        assert_eq!(artist_portrait(&mut_artist).as_deref(), Some(format!("{COVER_BASE}{}", "cd".repeat(20))).as_deref());

        let mut track = test_track("2abcdefghijklmnopqrstu", "Test Track", 123_456, album, vec![artist]);
        let tr = track_ref(&track);
        assert_eq!((tr.id.as_str(), tr.uri.as_str(), tr.name.as_str(), tr.artist_id.as_str(), tr.album_id.as_str(), tr.duration_ms),
            ("2abcdefghijklmnopqrstu", "spotify:track:2abcdefghijklmnopqrstu", "Test Track", "0123456789ABCDEFGHIJKL", "0abcdefghijklmnopqrstu", 123_456));
        assert!(tr.cover_url.starts_with(COVER_BASE));

        let policy = us_policy(true);
        assert_eq!(permanent_unavailability(&track, &policy).as_deref(), Some("no playable audio file"));
        track.alternatives = Tracks(vec![track_uri_t("3abcdefghijklmnopqrstu")]);
        assert_eq!(permanent_unavailability(&track, &policy), None);
        track.is_explicit = true;
        assert_eq!(permanent_unavailability(&track, &policy).as_deref(), Some("explicit content is filtered"));
        track.is_explicit = false;
        track.duration = 0;
        assert_eq!(permanent_unavailability(&track, &policy).as_deref(), Some("invalid track duration"));
        track.duration = 123_456;
        let gb_only = librespot_metadata::restriction::Restrictions(vec![
            librespot_metadata::restriction::Restriction {
                catalogues: librespot_metadata::restriction::RestrictionCatalogues(Vec::new()),
                restriction_type: Default::default(),
                catalogue_strs: vec!["premium".to_owned()],
                countries_allowed: Some(vec!["GB".to_owned()]),
                countries_forbidden: None,
            },
        ]);
        track.restrictions = gb_only.clone();
        assert_eq!(permanent_unavailability(&track, &us_policy(false)).as_deref(), Some("not available in your country"));
        track.restrictions = Default::default();
        track.earliest_live_timestamp = Date::from_timestamp_ms(Date::now_utc().as_timestamp_ms() + 60_000).unwrap();
        assert_eq!(permanent_unavailability(&track, &us_policy(false)).as_deref(), Some(RELEASE_EMBARGO_REASON));

        let mut episode = test_episode("0123456789ABCDEFGHIJKL", "An episode");
        episode.audio.insert(AudioFileFormat::OGG_VORBIS_96, file_id(1));
        let available = episode_ref(&episode, String::new(), &policy);
        assert!(!available.track.unavailable && available.track.duration_ms == 12_345);
        episode.audio.clear();
        episode.videos.push(file_id(2));
        assert_eq!(episode_ref(&episode, String::new(), &policy).track.unavailable_reason.as_deref(), Some("Video-only episodes cannot be played as audio"));
        episode.videos.clear();
        episode.external_url = "https://example.com/audio.mp3".to_owned();
        assert_eq!(episode_ref(&episode, String::new(), &policy).track.unavailable_reason.as_deref(), Some("Externally hosted episode has no Spotify audio"));
        episode.audio.insert(AudioFileFormat::OGG_VORBIS_96, file_id(1));
        episode.videos.push(file_id(2));
        assert!(!episode_ref(&episode, String::new(), &policy).track.unavailable);
        episode.videos.clear();
        episode.is_explicit = true;
        assert!(episode_ref(&episode, String::new(), &policy).track.unavailable);
        episode.is_explicit = false;
        episode.restrictions = gb_only;
        assert_eq!(episode_ref(&episode, String::new(), &policy).track.unavailable_reason.as_deref(), Some("not available in your country"));
        episode.restrictions = Default::default();
        episode.availability = librespot_metadata::availability::Availabilities(vec![
            librespot_metadata::availability::Availability {
                catalogue_strs: Vec::new(),
                start: Date::from_timestamp_ms(4_102_444_800_000).unwrap(),
            },
        ]);
        assert_eq!(episode_ref(&episode, String::new(), &policy).track.unavailable_reason.as_deref(), Some(RELEASE_EMBARGO_REASON));
        episode.availability = Default::default();
        episode.is_audiobook_chapter = true;
        assert!(episode_ref(&episode, String::new(), &policy).track.unavailable);
    }

    #[test]
    fn profile_and_playlist_headers() {
        assert_eq!(profile_username_path("a b/+?#%é").unwrap(), "a%20b%2F%2B%3F%23%25%C3%A9");
        for bad in ["", "a\nb", "..", &"a".repeat(257)] {
            assert!(profile_username_path(bad).is_err());
        }

        let profile = parse_user_profile(
            br#"{"name":"A Listener","total_public_playlists_count":2,"image_url":"https://i.scdn.co/image/123"}"#,
            "someone",
        )
        .unwrap();
        assert_eq!((profile.username.as_str(), profile.name.as_str()), ("someone", "A Listener"));
        assert!(profile.playlists.is_empty());
        assert_eq!(parse_user_profile(br#"{"name":"Listener"}"#, "someone").unwrap().name, "Listener");
        assert!(parse_user_profile(br#"{"name":""}"#, "someone").is_err());

        let (playlists, row_count) = parse_profile_playlists(
            br#"{"public_playlists":[
                {"uri":"spotify:playlist:0123456789ABCDEFGHIJKL","name":"Published",
                 "image_url":"https://image-cdn-ak.spotifycdn.com/image/actual",
                 "owner_uri":"spotify:user:curator","owner_name":"The Curator"},
                {"uri":"spotify:playlist:1abcdefghijklmnopqrstu","name":"Image URI",
                 "image_url":"spotify:image:0123456789abcdef0123456789abcdef01234567"},
                {"uri":"spotify:playlist:2abcdefghijklmnopqrstu","name":"No image",
                 "image_url":null,"owner_uri":"spotify:user:other"},
                {"uri":"spotify:playlist:3abcdefghijklmnopqrstu","name":"Unsafe image",
                 "image_url":"http://example.com/image"},
                {"uri":"spotify:artist:0123456789ABCDEFGHIJKL","name":"Wrong kind"}
            ]}"#,
            "listener",
            "Listener",
        )
        .unwrap();
        assert_eq!((playlists.len(), row_count), (4, 5));
        assert_eq!((playlists[0].cover_url.as_str(), playlists[0].owner_id.as_str(), playlists[0].owner.as_str()),
            ("https://image-cdn-ak.spotifycdn.com/image/actual", "curator", "The Curator"));
        assert_eq!((playlists[1].cover_url.as_str(), playlists[1].owner.as_str()),
            ("https://i.scdn.co/image/0123456789abcdef0123456789abcdef01234567", "Listener"));
        assert_eq!((playlists[2].owner_id.as_str(), playlists[2].owner.as_str()), ("other", "other"));
        assert!(playlists[2].cover_url.is_empty() && playlists[3].cover_url.is_empty());

        for empty_body in [br#"{"public_playlists":[]}"#.as_slice(), br#"{}"#.as_slice()] {
            let (empty, rows) = parse_profile_playlists(empty_body, "someone", "Listener").unwrap();
            assert!(empty.is_empty() && rows == 0);
        }
        for bad in [
            br#"{"error":{"status":401}}"#.as_slice(),
            br#"{"errors":[],"public_playlists":[]}"#.as_slice(),
            br#"{"message":"unexpected response"}"#.as_slice(),
            br#"{"public_playlists":{}}"#.as_slice(),
            br#"[]"#.as_slice(),
            br#"null"#.as_slice(),
        ] {
            assert!(parse_profile_playlists(bad, "someone", "Listener").is_err());
        }
        for invalid in ["", "spotify:image:bad", "https://", "javascript:alert(1)", "https://user:password@example.com/image"] {
            assert!(profile_artwork_url(invalid).is_none());
        }

        let reference = PlaylistRef {
            id: "public-id".into(),
            uri: "spotify:playlist:public-id".into(),
            name: "Published title".into(),
            owner_id: "listener".into(),
            owner: "Listener".into(),
            ..PlaylistRef::default()
        };
        let header = parse_profile_playlist_header(
            br#"{"ownerUsername":"curator","length":77,"attributes":{"name":"Cached title","description":"<b>Actual description</b>","picture":"AAECAwQFBgcICQoLDA0ODxAREhM=","pictureSize":[{"url":"https://mosaic.scdn.co/640/actual"}]}}"#,
            &reference,
        )
        .unwrap();
        assert_eq!((header.name.as_str(), header.owner_id.as_str(), header.owner.as_str(), header.tracks_total, header.description.as_str()),
            ("Published title", "curator", "curator", 77, "Actual description"));
        assert_eq!(header.cover_url, "https://i.scdn.co/image/000102030405060708090a0b0c0d0e0f10111213");
        let mut enriched = reference.clone();
        enriched.cover_url = "https://i.scdn.co/image/fresh".into();
        enrich_profile_playlist(&mut enriched, &header);
        assert_eq!((enriched.name.as_str(), enriched.cover_url.as_str(), enriched.owner_id.as_str()),
            ("Published title", "https://i.scdn.co/image/fresh", "curator"));
        for invalid in [br#"{}"#.as_slice(), br#"{"error":{"status":403}}"#.as_slice(), br#"{"attributes":null}"#.as_slice()] {
            assert!(parse_profile_playlist_header(invalid, &reference).is_err());
        }

        let uris = profile_cover_track_uris(br#"{"contents":{"items":[
            {"uri":"spotify:track:0123456789ABCDEFGHIJKL"},
            {"uri":"spotify:local:artist:album:track:123"},
            {"uri":"spotify:episode:1abcdefghijklmnopqrstu"},
            {"uri":"spotify:track:2abcdefghijklmnopqrstu"},
            {"uri":"spotify:track:3abcdefghijklmnopqrstu"}
        ]}}"#)
        .unwrap();
        assert_eq!(uris.iter().map(id_of).collect::<Vec<_>>(), ["0123456789ABCDEFGHIJKL", "2abcdefghijklmnopqrstu"]);
        assert!(profile_cover_track_uris(br#"{"error":{}}"#).is_err());
        assert!(profile_cover_track_uris(br#"{"contents":{"items":[]}}"#).unwrap().is_empty());
        let tracks = ["", "a", "a", "b", "c", "d", "e"].map(|cover| TrackRef { cover_url: cover.to_owned(), ..TrackRef::default() });
        assert_eq!(playlist_track_cover_urls(&tracks), ["a", "b", "c", "d"]);
    }

    #[test]
    fn rootlist_tree_pagination_and_covers() {
        let nested = br#"{"contents":{"items":[
            {"uri":"spotify:folder:family","contents":{"items":[
                {"uri":"spotify:playlist:0123456789ABCDEFGHIJKL"},
                {"uri":"spotify:folder:deeper","contents":{"items":[
                    {"uri":"spotify:playlist:1abcdefghijklmnopqrstu"}
                ],"metaItems":[{"attributes":{"name":"Nested"}}]}}
            ],"metaItems":[{"attributes":{"name":"First"}},{"length":1,"attributes":{"name":"Deeper"}}]}},
            {"uri":"spotify:playlist:2abcdefghijklmnopqrstu"}
        ],"metaItems":[{"length":2,"attributes":{"name":"Family"}},{"attributes":{"name":"Last"}}]}}"#;
        let tree = parse_rootlist_tree(nested).unwrap();
        assert_eq!(tree.len(), 2);
        let mut flat = Vec::new();
        flatten_library_nodes(tree, &mut flat);
        assert_eq!(flat.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["First", "Nested", "Last"]);
        assert!(parse_rootlist_tree(br#"{"contents":{"items":[{"uri":"spotify:folder:hidden"}],"metaItems":[{"length":3}]}}"#).unwrap_err().contains("no child data"));

        let grouped = br#"{"contents":{"items":[
            {"uri":"spotify:start-group:abc:Favorite%20sets"},
            {"uri":"spotify:playlist:0123456789ABCDEFGHIJKL"},
            {"uri":"spotify:start-group:def:Deep"},
            {"uri":"spotify:playlist:1abcdefghijklmnopqrstu"},
            {"uri":"spotify:end-group:def"},
            {"uri":"spotify:end-group:abc"},
            {"uri":"spotify:playlist:2abcdefghijklmnopqrstu"}
        ],"metaItems":[{},{"attributes":{"name":"One"}},{},{"attributes":{"name":"Two"}},{},{},{"attributes":{"name":"Three"}}]}}"#;
        let nodes = parse_rootlist_tree(grouped).unwrap();
        assert!(matches!(&nodes[0], LibraryNode::Folder { id, children, .. } if id == "abc" && children.len() == 2));
        flat.clear();
        flatten_library_nodes(nodes, &mut flat);
        assert_eq!(flat.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["One", "Two", "Three"]);
        assert!(parse_rootlist_tree(br#"{"contents":{"items":[{"uri":"spotify:start-group:abc:F"},{"uri":"spotify:end-group:def"}],"metaItems":[{},{}]}}"#).is_err());

        // Paginated rootlist keeps the 1001st playlist and folders crossing page boundaries.
        let uris: Vec<_> = (0..1001).map(|id| format!("spotify:playlist:{id:022}")).collect();
        let mut snapshot = RootlistSnapshot::default();
        assert!(!snapshot.append(&rootlist_page("AAEC", uris.len(), 0, &uris[..1000])).unwrap());
        assert!(snapshot.append(&rootlist_page("AAEC", uris.len(), 1000, &uris[1000..])).unwrap());
        flat.clear();
        flatten_library_nodes(snapshot.into_nodes().unwrap(), &mut flat);
        assert_eq!((flat.len(), flat[1000].uri.as_str()), (1001, uris[1000].as_str()));

        let cross = vec![
            "spotify:start-group:outer:Outer".to_owned(),
            uris[0].clone(),
            "spotify:start-group:inner:Inner".to_owned(),
            uris[1000].clone(),
            "spotify:end-group:inner".to_owned(),
            "spotify:end-group:outer".to_owned(),
        ];
        let mut snapshot = RootlistSnapshot::default();
        assert!(!snapshot.append(&rootlist_page("AAEC", cross.len(), 0, &cross[..3])).unwrap());
        assert!(snapshot.append(&rootlist_page("AAEC", cross.len(), 3, &cross[3..])).unwrap());
        let nodes = snapshot.into_nodes().unwrap();
        assert!(matches!(&nodes[0], LibraryNode::Folder { id, children, .. } if id == "outer" && children.len() == 2));
        flat.clear();
        flatten_library_nodes(nodes, &mut flat);
        assert_eq!(flat.iter().map(|p| p.uri.as_str()).collect::<Vec<_>>(), [uris[0].as_str(), uris[1000].as_str()]);

        let one = vec!["spotify:playlist:0123456789ABCDEFGHIJKL".to_owned()];
        for next in [
            rootlist_page("AAED", 2, 1, &one),
            rootlist_page("AAEC", 3, 1, &one),
            rootlist_page("AAEC", 2, 0, &one),
            rootlist_page("AAEC", 2, 1, &[]),
        ] {
            let mut s = RootlistSnapshot::default();
            assert!(!s.append(&rootlist_page("AAEC", 2, 0, &one)).unwrap());
            assert!(s.append(&next).is_err());
        }
        let mut incomplete = RootlistSnapshot::default();
        incomplete.append(&rootlist_page("AAEC", 2, 0, &one)).unwrap();
        assert!(incomplete.into_nodes().is_err());
        let mut empty = RootlistSnapshot::default();
        assert!(empty.append(&rootlist_page("AAEC", 0, 0, &[])).unwrap());
        assert!(empty.into_nodes().unwrap().is_empty());
        let mut malformed: serde_json::Value = serde_json::from_slice(&rootlist_page("AAEC", 1, 0, &one)).unwrap();
        malformed["contents"]["metaItems"] = json!([]);
        assert!(RootlistSnapshot::default().append(&serde_json::to_vec(&malformed).unwrap()).is_err());
        malformed["contents"]["metaItems"] = json!([{}]);
        malformed["contents"]["truncated"] = json!(true);
        assert!(RootlistSnapshot::default().append(&serde_json::to_vec(&malformed).unwrap()).is_err());

        for (source_revision, expected) in [
            (json!("AAECAw=="), "00010203"),
            (serde_json::Value::Null, ""),
            (json!(""), ""),
            (json!("not valid base64!"), ""),
        ] {
            let contents = json!({
                "revision": "////",
                "items": [{"uri": "spotify:playlist:0123456789ABCDEFGHIJKL"}],
                "metaItems": [{"revision": source_revision, "ownerUsername": "alice", "attributes": {"name": "Playlist"}}],
            });
            let LibraryNode::Playlist { playlist } = &rootlist_nodes(&contents).unwrap()[0] else { panic!("missing") };
            assert_eq!(playlist.snapshot_id, expected);
        }

        let parallel = br#"{"length":2,"revision":"AAEC","contents":{"pos":0,"truncated":false,
            "items":[{"uri":"spotify:user:alice:playlist:0123456789ABCDEFGHIJKL"},{"uri":"spotify:playlist:1abcdefghijklmnopqrstu"}],
            "metaItems":[
                {"length":42,"ownerUsername":"alice","attributes":{"name":"Road Trip","picture":"EREREREREREREREREREREQ=="}},
                {"length":7,"ownerUsername":"bob","attributes":{"name":"Focus","pictureSize":[{"target_name":"any","url":"https://mosaic.scdn.co/640/abc"}]}}
            ]}}"#;
        flat.clear();
        flatten_library_nodes(parse_rootlist_tree(parallel).unwrap(), &mut flat);
        assert_eq!(flat.len(), 2);
        assert_eq!((flat[0].id.as_str(), flat[0].owner_id.as_str(), flat[0].tracks_total, flat[0].cover_url.as_str()),
            ("0123456789ABCDEFGHIJKL", "alice", 42, "https://i.scdn.co/image/11111111111111111111111111111111"));
        assert_eq!((flat[1].id.as_str(), flat[1].owner_id.as_str(), flat[1].tracks_total, flat[1].cover_url.as_str()),
            ("1abcdefghijklmnopqrstu", "bob", 7, "https://mosaic.scdn.co/640/abc"));

        let fallback = playlist_ref_from_rootlist(
            &RootlistItemJson { uri: Some("spotify:user:alice:playlist:0123456789ABCDEFGHIJKL".into()) },
            &RootlistMetaItemJson { owner_username: Some(String::new()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(fallback.owner_id, "alice");

        let cover = |pic: Option<&str>, urls: &[&str]| {
            rootlist_cover(&RootlistAttributesJson {
                name: None,
                picture: pic.map(str::to_owned),
                picture_size: urls.iter().map(|u| UrlJson { url: Some((*u).to_owned()) }).collect(),
            })
        };
        let hex_cover = Some("https://i.scdn.co/image/11111111111111111111111111111111".to_owned());
        assert_eq!(cover(Some("EREREREREREREREREREREQ=="), &["https://mosaic.scdn.co/640/abc"]), hex_cover);
        assert_eq!(cover(Some("EREREREREREREREREREREQ"), &[]), hex_cover);
        assert_eq!(cover(None, &["https://i.scdn.co/image/direct"]).as_deref(), Some("https://i.scdn.co/image/direct"));
        assert_eq!(cover(Some("!!!not-base64!!!"), &["https://mosaic.scdn.co/640/abc"]).as_deref(), Some("https://mosaic.scdn.co/640/abc"));
        assert_eq!(cover(None, &[]), None);
    }

    #[test]
    fn playlist_membership_and_reorder_completeness() {
        let (a, b) = (track_uri_t("0123456789ABCDEFGHIJKL"), track_uri_t("1123456789ABCDEFGHIJKL"));
        let local = SpotifyUri::from_uri("spotify:local:artist:album:song:123").unwrap();
        let resolved = vec![
            TrackRef { uri: uri_of(&a), ..TrackRef::default() },
            TrackRef { uri: uri_of(&b), ..TrackRef::default() },
        ];
        let items = vec![(a.clone(), Some(1)), (local, None), (b.clone(), Some(3))];
        let tracks = playlist_tracks_from_resolved(&items, &resolved);
        assert_eq!(tracks.iter().map(|r| r.uri.as_str()).collect::<Vec<_>>(), [uri_of(&a), uri_of(&b)]);
        assert!(!playlist_rows_complete(3, items.len(), tracks.len()));

        let unresolved = vec![(a.clone(), None), (b.clone(), None)];
        assert!(!playlist_rows_complete(2, unresolved.len(), playlist_tracks_from_resolved(&unresolved, &resolved[..1]).len()));

        let duplicates = vec![(a.clone(), Some(1)), (b, Some(2)), (a, Some(3))];
        let dup_tracks = playlist_tracks_from_resolved(&duplicates, &resolved);
        assert_eq!((dup_tracks.len(), dup_tracks[0].added_at, dup_tracks[2].added_at), (3, Some(1), Some(3)));
        assert!(playlist_rows_complete(3, duplicates.len(), dup_tracks.len()));
        assert!(!playlist_rows_complete(4, duplicates.len(), dup_tracks.len()));
        assert!(!playlist_rows_complete(-1, 0, 0));

        let page = |items: Vec<serde_json::Value>, length: usize, rev: &str| {
            parse_playlist_membership_page(&serde_json::to_vec(&json!({
                "revision": rev, "length": length, "contents": { "items": items }
            })).unwrap())
            .unwrap()
        };
        let song = "spotify:track:0123456789ABCDEFGHIJKL";
        let last = "spotify:track:1abcdefghijklmnopqrstu";
        let mut raw_items = vec![json!({"uri": "spotify:local:artist:album:song:123"}); 1_000];
        raw_items[0] = json!({"uri": song});
        raw_items[999] = json!({"uri": song});
        let mut membership = PlaylistMembership::default();
        assert_eq!(append_playlist_membership_page(&mut membership, page(raw_items, 1_002, "AQID"), 0).unwrap(), (1_000, false));
        assert_eq!(
            append_playlist_membership_page(
                &mut membership,
                page(vec![json!({"uri": "spotify:episode:0123456789ABCDEFGHIJKL"}), json!({"uri": last})], 1_002, "AQID"),
                1_000,
            )
            .unwrap(),
            (1_002, true)
        );
        assert_eq!((membership.revision.as_str(), membership.uris.as_slice()), ("010203", &[song.into(), song.into(), last.into()][..]));

        let mut bad = PlaylistMembership::default();
        append_playlist_membership_page(&mut bad, page(vec![json!({"uri": song})], 2, "AQID"), 0).unwrap();
        assert!(append_playlist_membership_page(&mut bad, page(Vec::new(), 2, "AQIE"), 1).is_err());
        assert!(append_playlist_membership_page(&mut bad, page(Vec::new(), 2, "AQID"), 1).is_err());
        assert!(parse_playlist_membership_page(br#"{"revision":"bad!","length":0,"contents":{"items":[]}}"#).is_err());
        let mut empty = PlaylistMembership::default();
        let omitted = parse_playlist_membership_page(br#"{"revision":"AQID","length":0,"contents":{}}"#).unwrap();
        assert_eq!(append_playlist_membership_page(&mut empty, omitted, 0).unwrap(), (0, true));
        assert!(empty.uris.is_empty());
    }

    #[test]
    fn canvas_and_visual_identity_wire_codec() {
        let mut expected = vec![0x0a, 15];
        expected.extend_from_slice(b"canvas-disabled");
        expected.extend_from_slice(&[0x12, 3, 0x22, 1, b'0']);
        assert_eq!(update_setting_request(CANVAS_DISABLED, "0"), expected);

        let attrs = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
        };
        assert_eq!(account_canvas(&attrs(&[("canvas-disabled", "0")])), AccountCanvas::On);
        assert_eq!(account_canvas(&attrs(&[("canvas-disabled", "1")])), AccountCanvas::Enable);
        assert_eq!(account_canvas(&attrs(&[])), AccountCanvas::Enable);
        assert_eq!(account_canvas(&attrs(&[("canvas-disabled", "1"), ("lock-canvas-disabled", "1")])), AccountCanvas::Locked);
        assert_eq!(account_canvas(&attrs(&[("canvas-disabled", "0"), ("lock-canvas-disabled", "0")])), AccountCanvas::On);

        let track_uri = "spotify:track:0123456789ABCDEFGHIJKL";
        let req = canvas_request(track_uri);
        assert_eq!(req[0], 0x0a);
        let mut record = canvaz::entity_canvaz_response::Canvaz::new();
        record.url = "https://canvaz.scdn.co/upload/artist/video.mp4".to_owned();
        record.entity_uri = track_uri.to_owned();
        record.type_ = EnumOrUnknown::new(canvaz::Type::VIDEO_LOOPING);
        let response = wire(|out| out.write_bytes(1, &record.write_to_bytes().unwrap()));
        let canvas = parse_canvas_response(&response, track_uri).unwrap().unwrap();
        assert_eq!((canvas.url.as_str(), canvas.canvas_type.as_str()), (record.url.as_str(), "video_looping"));
        assert!(parse_canvas_response(&response, "spotify:track:other").unwrap().is_none());

        let group = |images: &[(&str, u64)]| -> Vec<u8> {
            wire(|out| {
                for &(url, size) in images {
                    let flat = wire(|o| o.write_string(1, url));
                    let inst = wire(|o| { o.write_bytes(1, &flat)?; o.write_uint64(2, size) });
                    out.write_bytes(1, &inst)?;
                }
                Ok(())
            })
        };
        let payload = wire(|out| {
            out.write_bytes(1, &group(&[("avatar", 2)]))?;
            out.write_bytes(2, &group(&[("biography", 2)]))?;
            out.write_bytes(6, &group(&[("header-small", 0), ("header-wide", 2)]))
        });
        let visuals = parse_artist_visual_identity(&payload).unwrap();
        assert_eq!((visuals.header(), visuals.biography()), (Some("header-wide"), Some("biography")));
        assert_ne!(visuals.header(), visuals.square_cover.as_deref());
    }

    #[test]
    fn search_desktop_parsing_ranking_and_tolerance() {
        // Podcast shows, episodes, and top-result ranking.
        let pod = search_v2(r#"
            "podcasts":{"items":[{"data":{"uri":"spotify:show:0123456789ABCDEFGHIJKL","name":"A show","publisher":{"name":"A publisher"},"coverArt":{"sources":[{"width":300,"url":"https://i.scdn.co/image/show"}]}}}]},
            "episodes":{"items":[{"data":{"uri":"spotify:episode:1abcdefghijklmnopqrstu","name":"An episode","duration":{"totalMilliseconds":12000},"description":"A description","podcastV2":{"data":{"uri":"spotify:show:0123456789ABCDEFGHIJKL","name":"A show"}}}}]},
            "topResultsV2":{"itemsV2":[{"item":{"data":{"__typename":"Episode","uri":"spotify:episode:1abcdefghijklmnopqrstu","name":"An episode"}}}]}
        "#);
        let show = podcast_show_hit(pod.podcasts.as_ref().unwrap().items[0].hit().unwrap()).unwrap();
        assert_eq!((show.publisher.as_str(), show.cover_url.as_str()), ("A publisher", "https://i.scdn.co/image/show"));
        let ep = podcast_episode_hit(pod.episodes.as_ref().unwrap().items[0].hit().unwrap()).unwrap();
        assert_eq!((ep.track.album_id.as_str(), ep.track.album_name.as_str(), ep.track.duration_ms), (show.id.as_str(), "A show", 12000));
        assert!(ep.track.unavailable);
        assert!(podcast_episode_hit(pod.podcasts.as_ref().unwrap().items[0].hit().unwrap()).is_none());
        assert!(matches!(search_top_ref("An episode", &pod.topResultsV2), Some(SearchTopRef::Episode { uri }) if uri == ep.track.uri));

        // Top-result name-match ranking & cross-kind selection.
        let exact = top_match_rank("kygo", "Kygo");
        let prefix = top_match_rank("taylor", "Taylor Swift");
        let word = top_match_rank("rhapsody", "Bohemian Rhapsody");
        let none = top_match_rank("psod", "Bohemian Rhapsody");
        assert!(exact > prefix && prefix > word && word > none);
        assert_eq!((top_match_rank("", "Kygo"), top_match_rank("kygo", "")), (none, none));

        let top_section: SearchTopSectionJson = serde_json::from_str(r#"{"itemsV2":[
            {"item":{"data":{"__typename":"Track","uri":"spotify:track:1abcdefghijklmnopqrstu","name":"Style"}}},
            {"item":{"data":{"__typename":"Artist","uri":"spotify:artist:2abcdefghijklmnopqrstu","profile":{"name":"Taylor Swift"}}}}
        ]}"#).unwrap();
        assert!(matches!(search_top_ref("taylor", &top_section), Some(SearchTopRef::Artist(a)) if a.name == "Taylor Swift"));
        assert!(matches!(search_top_ref("style", &top_section), Some(SearchTopRef::Track(t)) if t.name == "Style"));
        assert!(matches!(search_top_ref("zzzz", &top_section), Some(SearchTopRef::Track(t)) if t.name == "Style"));

        let playlist_top = search_v2(r#"
            "topResultsV2":{"itemsV2":[{"item":{"data":{"__typename":"Playlist","uri":"spotify:playlist:1abcdefghijklmnopqrstu","name":"Top 50 - Deutschland","ownerV2":{"data":{"name":"Spotify","username":"spotify"}}}}}]},
            "artists":{"items":[{"data":{"__typename":"Artist","uri":"spotify:artist:0123456789ABCDEFGHIJKL","profile":{"name":"Some Artist"}}}]}
        "#);
        assert!(matches!(search_top_ref("top 50", &playlist_top.topResultsV2), Some(SearchTopRef::Playlist(p)) if p.id == "1abcdefghijklmnopqrstu"));

        let skip_top = search_v2(r#""topResultsV2":{"itemsV2":[
            {"item":{"data":{"__typename":"Podcast","uri":"spotify:show:2abcdefghijklmnopqrstu","name":"A Show"}}},
            {"item":{"data":{"__typename":"Artist","uri":"spotify:artist:0123456789ABCDEFGHIJKL","profile":{"name":"Real Answer"}}}}
        ]}"#);
        assert!(matches!(search_top_ref("real answer", &skip_top.topResultsV2), Some(SearchTopRef::Artist(a)) if a.name == "Real Answer"));
        assert!(search_top_ref("anything", &search_v2("").topResultsV2).is_none());

        // Full tracks, albums, artists mapping + pre-V2 aliases + picture-less artists.
        let full = search_v2(r#"
            "tracksV2":{"items":[{"item":{"data":{
                "__typename":"Track","uri":"spotify:track:2abcdefghijklmnopqrstu","name":"Search Track",
                "artists":{"items":[{"uri":"spotify:artist:0123456789ABCDEFGHIJKL","profile":{"name":"Search Artist"}}]},
                "albumOfTrack":{"uri":"spotify:album:0abcdefghijklmnopqrstu","name":"Search Album",
                    "coverArt":{"sources":[{"width":64,"url":"https://i.scdn.co/image/small"},{"width":300,"url":"https://i.scdn.co/image/mid"}]}},
                "duration":{"totalMilliseconds":211000}
            }}}]},
            "albumsV2":{"items":[{"data":{
                "uri":"spotify:album:1abcdefghijklmnopqrstu","name":"Album Hit",
                "artists":{"items":[{"profile":{"name":"Album Artist"}}]},
                "coverArt":{"sources":[{"url":"https://i.scdn.co/image/tiny","width":64}]},"date":{"year":2014}
            }}]},
            "artists":{"items":[
                {"data":{"uri":"spotify:artist:3abcdefghijklmnopqrstu","profile":{"name":"Artist Hit"},
                    "visuals":{"avatarImage":{"sources":[
                        {"width":640,"url":"https://i.scdn.co/image/w640"},
                        {"width":160,"url":"https://i.scdn.co/image/w160"},
                        {"width":320,"url":"https://i.scdn.co/image/w320"}
                    ]}}}},
                {"data":{"uri":"spotify:artist:4abcdefghijklmnopqrstu","profile":{"name":"No Picture"},"visuals":{"avatarImage":null}}},
                {"data":{"uri":"spotify:artist:5abcdefghijklmnopqrstu","profile":{"name":"No Visuals"}}}
            ]}
        "#);
        let track = track_ref_from_hit(full.tracksV2.items[0].item.as_ref().unwrap().data.as_ref().unwrap());
        assert_eq!((track.id.as_str(), track.artist_id.as_str(), track.album_id.as_str(), track.cover_url.as_str(), track.duration_ms),
            ("2abcdefghijklmnopqrstu", "0123456789ABCDEFGHIJKL", "0abcdefghijklmnopqrstu", "https://i.scdn.co/image/mid", 211_000));
        let album = album_ref_from_hit(full.albumsV2.items[0].data.as_ref().unwrap());
        assert_eq!((album.id.as_str(), album.cover_url.as_str(), album.year), ("1abcdefghijklmnopqrstu", "https://i.scdn.co/image/tiny", Some(2014)));
        for raw in [r#"{"uri":"spotify:album:9abcdefghijklmnopqrstu"}"#, r#"{"uri":"spotify:album:9abcdefghijklmnopqrstu","date":{"year":0}}"#] {
            assert_eq!(album_ref_from_hit(&serde_json::from_str::<AlbumHitJson>(raw).unwrap()).year, None);
        }
        let artists: Vec<_> = full.artists.items.iter().filter_map(|w| w.data.as_ref()).map(artist_ref_from_hit).collect();
        assert_eq!((artists[0].cover_url.as_str(), artists[1].cover_url.as_str(), artists[2].cover_url.as_str()),
            ("https://i.scdn.co/image/w320", "", ""));

        let pre_v2 = search_v2(r#"
            "albums":{"items":[{"data":{"__typename":"Album","uri":"spotify:album:5abcdefghijklmnopqrstu","name":"Old Shape"}}]},
            "topResults":{"itemsV2":[{"item":{"data":{"__typename":"Artist","uri":"spotify:artist:6abcdefghijklmnopqrstu","profile":{"name":"Old Shape Artist"}}}}]}
        "#);
        assert_eq!(album_ref_from_hit(pre_v2.albumsV2.items[0].data.as_ref().unwrap()).name, "Old Shape");
        assert!(matches!(search_top_ref("old shape artist", &pre_v2.topResultsV2), Some(SearchTopRef::Artist(_))));

        // Playlists metadata, HTML sanitization, junk/duplicate filtering, and openable_by_id.
        let playlists = search_playlist_section(r#"{"data":{"searchV2":{"playlists":{"items":[
            {"data":{"__typename":"Playlist","uri":"spotify:playlist:0123456789ABCDEFGHIJKL","name":"Public Mix",
             "description":"<p>The essential <b>tracks</b>, all in <a href='https://example.invalid'>one playlist</a>.</p>",
             "ownerV2":{"data":{"name":"Alice Example","username":"alice","uri":"spotify:user:alice"}},
             "images":{"items":[{"sources":[{"url":"https://i.scdn.co/image/small","width":64},{"url":"https://i.scdn.co/image/cover","width":300}]}]},
             "content":{"totalCount":"42"}}},
            {"data":{"__typename":"Playlist","uri":"spotify:playlist:1abcdefghijklmnopqrstu","name":"Owner URI fallback",
             "ownerV2":{"data":{"uri":"spotify:user:bob"}}}}
        ]}}}}"#);
        assert_eq!(playlists.len(), 2);
        assert_eq!((playlists[0].description.as_str(), playlists[0].owner_id.as_str(), playlists[0].owner.as_str(), playlists[0].tracks_total, playlists[0].cover_url.as_str()),
            ("The essential tracks, all in one playlist.", "alice", "Alice Example", 42, "https://i.scdn.co/image/cover"));
        assert_eq!((playlists[1].owner_id.as_str(), playlists[1].tracks_total), ("bob", 0));

        let mixed = search_playlist_section(r#"{"data":{"searchV2":{"playlists":{"items":[
            {"data":{"__typename":"NotFound"}},
            {"data":{"__typename":"Playlist"}},
            {"data":{"__typename":"PseudoPlaylist","uri":"spotify:collection:tracks","name":"Liked Songs"}},
            {"data":{"__typename":"Playlist","uri":"spotify:playlist:4abcdefghijklmnopqrstu","name":"A Real Playlist"}},
            {"data":{"__typename":"Playlist","uri":"spotify:playlist:4abcdefghijklmnopqrstu","name":"A Real Playlist"}}
        ]}}}}"#);
        assert_eq!(mixed.len(), 1);
        assert_eq!(mixed[0].name, "A Real Playlist");
        for empty_case in [
            r#"{"data":{"searchV2":{}}}"#,
            r#"{"data":{"searchV2":{"playlists":null}}}"#,
            r#"{"data":{"searchV2":{"playlists":{"items":null}}}}"#,
            r#"{"data":{"searchV2":{"playlists":{"items":[{"data":null}]}}}}"#,
            r#"{"data":{"searchV2":{"playlists":{"items":[{"data":{"__typename":"NotFound"}},{"data":{"__typename":"Playlist"}},{"data":{"__typename":"Playlist","uri":"spotify:playlist:x"}}]}}}}"#,
        ] {
            assert!(search_playlist_section(empty_case).is_empty());
        }

        let filtered = search_v2(r#"
            "albumsV2":{"items":[
                {"data":{"__typename":"Album","name":"No URI"}},
                {"data":{"__typename":"Album","uri":"spotify:album:1abcdefghijklmnopqrstu"}},
                {"data":{"__typename":"Album","uri":"spotify:album:2abcdefghijklmnopqrstu","name":"Real Record"}}
            ]},
            "artists":{"items":[
                {"data":{"__typename":"Artist","profile":{"name":"No URI"}}},
                {"data":{"__typename":"Artist","uri":"spotify:artist:3abcdefghijklmnopqrstu","profile":{"name":"Real Artist"}}}
            ]}
        "#);
        let albums = openable_by_id(filtered.albumsV2.items.iter().filter_map(|w| w.data.as_ref()).map(album_ref_from_hit).collect(), |a| (a.id.as_str(), a.name.as_str()));
        let artists = openable_by_id(filtered.artists.items.iter().filter_map(|w| w.data.as_ref()).map(artist_ref_from_hit).collect(), |a| (a.id.as_str(), a.name.as_str()));
        assert_eq!((albums.len(), albums[0].name.as_str(), artists.len(), artists[0].name.as_str()), (1, "Real Record", 1, "Real Artist"));

        // hit_image selection, hit_id, unknown shapes, error classification, and request body.
        let mk_img = |widths: &[u32]| ImageSet {
            sources: widths.iter().map(|w| ImageSourceJson { url: Some(format!("w{w}")), width: Some(*w), height: Some(*w) }).collect(),
        };
        assert_eq!(hit_image(Some(&mk_img(&[640, 160, 320]))).as_deref(), Some("w320"));
        assert_eq!(hit_image(Some(&mk_img(&[300, 64, 640]))).as_deref(), Some("w300"));
        assert_eq!(hit_image(Some(&mk_img(&[64, 160]))).as_deref(), Some("w160"));
        let unsized_img = ImageSet { sources: vec![ImageSourceJson { url: Some("unsized".into()), width: None, height: None }] };
        assert_eq!(hit_image(Some(&unsized_img)).as_deref(), Some("unsized"));
        assert_eq!((hit_image(None), hit_image(Some(&mk_img(&[])))), (None, None));

        assert_eq!(hit_id(Some("spotify:user:alice:playlist:0123456789ABCDEFGHIJKL")), "0123456789ABCDEFGHIJKL");
        assert_eq!(hit_id(Some("spotify:track:1abcdefghijklmnopqrstu")), "1abcdefghijklmnopqrstu");
        assert_eq!(hit_id(None), "");

        let weird = parse_search_desktop_payload(br#"{"weird":true,"data":{"searchV2":{"tracksV2":{"somethingElse":[1,2]}}}}"#).unwrap();
        assert!(weird.tracksV2.items.is_empty() && weird.albumsV2.items.is_empty() && weird.artists.items.is_empty());
        let bare = search_v2(r#""tracksV2":{"items":[{"item":{"data":{"uri":"spotify:track:2abcdefghijklmnopqrstu"}}}]}"#);
        let bare_track = track_ref_from_hit(bare.tracksV2.items[0].item.as_ref().unwrap().data.as_ref().unwrap());
        assert_eq!((bare_track.id.as_str(), bare_track.name.as_str(), bare_track.duration_ms), ("2abcdefghijklmnopqrstu", "", 0));

        for rejected in [
            br#"{"errors":[{"message":"PersistedQueryNotFound"}]}"#.as_slice(),
            br#"{"data":null,"errors":[{"message":"bad hash"}]}"#.as_slice(),
            br#"{"data":{}}"#.as_slice(),
            b"not json".as_slice(),
        ] {
            assert!(parse_search_desktop_payload(rejected).is_err());
        }
        for (kind, status, expected) in [
            (ErrorKind::FailedPrecondition, Some(400), true),
            (ErrorKind::NotFound, Some(404), true),
            (ErrorKind::Unauthenticated, Some(401), false),
            (ErrorKind::PermissionDenied, Some(403), false),
            (ErrorKind::Unavailable, Some(503), false),
            (ErrorKind::Unavailable, Some(429), false),
            (ErrorKind::Unavailable, None, false),
        ] {
            assert_eq!(pathfinder_http_retries_next_hash(kind, status), expected);
        }
        assert_eq!(json_u32(serde_json::from_str::<DurationJson>(r#"{"totalMilliseconds":184000}"#).unwrap().totalMilliseconds.as_ref()), Some(184_000));
        assert_eq!(json_u32(serde_json::from_str::<DurationJson>(r#"{"totalMilliseconds":"bad"}"#).unwrap().totalMilliseconds.as_ref()), None);

        let body: serde_json::Value = serde_json::from_str(&search_desktop_body("fire & ice?", 10, SEARCH_DESKTOP_HASHES[0])).unwrap();
        assert_eq!((&body["operationName"], &body["extensions"]["persistedQuery"]["sha256Hash"], &body["variables"]["searchTerm"], &body["variables"]["limit"]),
            (&json!("searchDesktop"), &json!(SEARCH_DESKTOP_HASHES[0]), &json!("fire & ice?"), &json!(10)));
        let clamped: serde_json::Value = serde_json::from_str(&search_desktop_body("q", 5000, SEARCH_DESKTOP_HASHES[0])).unwrap();
        assert_eq!(clamped["variables"]["limit"], 50);
    }

    #[test]
    fn songwriter_discovery_and_limits() {
        assert_eq!(normalize_playlist_title(" \u{2003}Written\u{00a0}BY  BÉYONCÉ\u{202f} "), "written by béyoncé");
        assert_eq!(songwriter_playlist_title("  BÉYONCÉ  ").as_deref(), Some("Written by BÉYONCÉ"));

        let mk = |uri: &str, name: &str, owner_id: &str| PlaylistRef {
            uri: uri.to_owned(),
            name: name.to_owned(),
            owner_id: owner_id.to_owned(),
            ..PlaylistRef::default()
        };
        let official = mk("spotify:user:spotify:playlist:0123456789ABCDEFGHIJKL", " Written\u{00a0}by  BEYONCÉ ", "spotify");
        let selected = official_songwriter_candidate(&[official.clone()], "Beyoncé").unwrap().unwrap();
        assert_eq!((selected.id.as_str(), selected.uri.as_str()), ("0123456789ABCDEFGHIJKL", "spotify:user:spotify:playlist:0123456789ABCDEFGHIJKL"));
        assert_eq!(official_songwriter_candidate(&[official.clone(), official.clone()], "Beyoncé").unwrap().unwrap().id, selected.id);
        assert!(official_songwriter_candidate(&[
            mk("spotify:user:alice:playlist:0123456789ABCDEFGHIJKL", "Written by Beyoncé", "alice"),
            mk("https://open.spotify.com/playlist/not-a-uri", "Written by Beyoncé", "spotify"),
            mk("spotify:album:0123456789ABCDEFGHIJKL", "Written by Beyoncé", "spotify"),
        ], "Beyoncé").unwrap().is_none());
        let second = mk("spotify:user:spotify:playlist:1123456789ABCDEFGHIJKL", "Written by Beyoncé", "spotify");
        assert!(official_songwriter_candidate(&[official, second], "Beyoncé").unwrap_err().contains("ambiguous"));
        assert_eq!(official_playlist_owner(&SpotifyUri::from_uri("spotify:user:spotify:playlist:0123456789ABCDEFGHIJKL").unwrap()), Some("spotify"));
        assert!(official_playlist_owner(&SpotifyUri::from_uri("spotify:user:alice:playlist:0123456789ABCDEFGHIJKL").unwrap()).is_none());

        let ids = [
            "2abcdefghijklmnopqrstu", "3abcdefghijklmnopqrstu", "4abcdefghijklmnopqrstu",
            "5abcdefghijklmnopqrstu", "6abcdefghijklmnopqrstu", "7abcdefghijklmnopqrstu",
            "0abcdefghijklmnopqrstu", "0bcdefghijklmnopqrstuv", "0cdefghijklmnopqrstuvw",
            "0defghijklmnopqrstuvwx", "0efghijklmnopqrstuvwxy",
        ];
        let items: Vec<_> = ids.iter().map(|id| (track_uri_t(id), None)).collect();
        let resolved: Vec<_> = items.iter().rev().enumerate().map(|(rev_i, (uri, _))| TrackRef {
            id: id_of(uri),
            uri: uri_of(uri),
            name: format!("Song {}", ids.len() - rev_i - 1),
            ..TrackRef::default()
        }).collect();
        let tracks = playlist_tracks_from_resolved(&limited_playlist_items(&items, SONGWRITER_TRACK_LIMIT), &resolved);
        assert_eq!(tracks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["Song 0", "Song 1", "Song 2", "Song 3", "Song 4", "Song 5", "Song 6", "Song 7", "Song 8", "Song 9"]);
    }

    #[test]
    fn track_credits_grouping_and_ids() {
        let body = r#"{"data":{"trackUnion":{"__typename":"Track","name":"Cruel Summer","creditsTrait":{
            "contributors":{"items":[
                {"name":"Taylor Swift","role":"main artist","uri":"spotify:artist:06HL4z0CvFAxyc27GXpf02","roleGroup":{"name":"Performers"}},
                {"name":"Annie Clark","role":"composer","uri":"spotify:artist:2XecPkCBJp99480lrtKlIp","roleGroup":{"name":"Writers"}},
                {"name":"Annie Clark","role":"lyricist","uri":"spotify:artist:2XecPkCBJp99480lrtKlIp","url":"https://artists.spotify.com/songwriter/1pTJCipDqvUaFmILQLnMsC","roleGroup":{"name":"Writers"}},
                {"name":"Annie Clark","role":"composer","uri":"spotify:artist:06HL4z0CvFAxyc27GXpf02","roleGroup":{"name":"Writers"}},
                {"name":"Uncredited Ghost","role":"composer","roleGroup":{"name":"Writers"}},
                {"name":"Linked By Reference","role":"producer","reference":{"url":"https://example.invalid/ref"},"roleGroup":{"name":"Producers"}},
                {"name":"Ungrouped Person","role":"engineer"},
                {"role":"nameless","roleGroup":{"name":"Writers"}}
            ]},
            "sources":{"items":[{"name":"Republic Records"},{"name":"Big Machine"}]}
        }}}}"#;
        let parsed: GqlResponse<CreditsDataJson> = serde_json::from_str(body).unwrap();
        let credits = track_credits_from_query(&parsed, "spotify:track:1BxfuPKGuaTgP7aM0Bbdwr");
        assert_eq!((credits.track_name.as_str(), credits.source.as_str()), ("Cruel Summer", "Republic Records, Big Machine"));
        assert_eq!(credits.groups.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["Performers", "Writers", "Producers", "Other"]);
        let writers = &credits.groups[1].contributors;
        assert_eq!(writers.len(), 3);
        assert_eq!((writers[0].name.as_str(), writers[0].subroles.as_slice(), writers[0].id.as_str(), writers[0].url.as_str()),
            ("Annie Clark", &["composer".into(), "lyricist".into()][..], "2XecPkCBJp99480lrtKlIp", "https://artists.spotify.com/songwriter/1pTJCipDqvUaFmILQLnMsC"));
        assert_eq!((writers[1].id.as_str(), writers[2].id.as_str(), writers[2].url.as_str()), ("06HL4z0CvFAxyc27GXpf02", "", ""));
        assert_eq!(credits.groups[2].contributors[0].url, "https://example.invalid/ref");

        assert_eq!(credit_artist_id("spotify:artist:2XecPkCBJp99480lrtKlIp"), "2XecPkCBJp99480lrtKlIp");
        for bad in ["spotify:songwriter:1pTJCipDqvUaFmILQLnMsC", "spotify:artist:x", "spotify:artist:bad/id"] {
            assert_eq!(credit_artist_id(bad), "");
        }
    }

    #[test]
    fn artist_overview_pick_playcounts_and_catalogue() {
        // Artist Pick union arms & unknown rejection.
        let pinned = |comment: &str, item: &str| {
            let body = format!(r#"{{"data":{{"artistUnion":{{"profile":{{"pinnedItem":{{"comment":{comment},"itemV2":{{"data":{item}}}}}}}}}}}}}"#);
            parse_artist_overview_payload(body.as_bytes()).unwrap().overview.artist_pick
        };
        let track_pick = pinned(r#""  On repeat all summer.  ""#, r#"{
            "__typename":"Track","uri":"spotify:track:5aAx2yzptFyBCsvcXQqvcc","name":"Salt Flats",
            "artists":{"items":[{"uri":"spotify:artist:1a2b3c4d5e6f7g8h9i0jkl","profile":{"name":"Mora Vex"}}]},
            "albumOfTrack":{"uri":"spotify:album:0abcdefghijklmnopqrstu","name":"Salt Flats","coverArt":{"sources":[{"url":"cover","width":640}]}},
            "duration":{"totalMilliseconds":214000}
        }"#).unwrap();
        assert_eq!(track_pick.comment.as_deref(), Some("On repeat all summer."));
        assert!(matches!(track_pick.item, ArtistPickItem::Track(t) if t.name == "Salt Flats" && t.duration_ms == 214_000 && t.cover_url == "cover"));

        let album_pick = pinned("null", r#"{
            "__typename":"Album","uri":"spotify:album:0abcdefghijklmnopqrstu","name":"Low Country",
            "artists":{"items":[{"uri":"spotify:artist:1a2b3c4d5e6f7g8h9i0jkl","profile":{"name":"Mora Vex"}}]},
            "coverArt":{"sources":[{"url":"sleeve","width":640}]},"date":{"year":2024}
        }"#).unwrap();
        assert!(album_pick.comment.is_none());
        assert!(matches!(album_pick.item, ArtistPickItem::Album(a) if a.name == "Low Country" && a.year == Some(2024)));

        let pl_pick = pinned(r#""""#, r#"{
            "__typename":"Playlist","uri":"spotify:playlist:0abcdefghijklmnopqrstu","name":"Late Shift",
            "ownerV2":{"data":{"name":"Mora Vex","uri":"spotify:user:moravex"}},
            "images":{"items":[{"sources":[{"url":"tile","width":640}]}]},"content":{"totalCount":46}
        }"#).unwrap();
        assert!(pl_pick.comment.is_none());
        assert!(matches!(pl_pick.item, ArtistPickItem::Playlist(p) if p.name == "Late Shift" && p.tracks_total == 46));
        for drop_item in [r#"{"__typename":"PreRelease","uri":"spotify:prerelease:x"}"#, r#"{"__typename":"Track","name":"No id"}"#, "null"] {
            assert!(pinned("null", drop_item).is_none());
        }

        // Album playcount query body, parsing, and null tolerance.
        let aq: serde_json::Value = serde_json::from_str(&album_tracks_body("spotify:album:abc", 300, 17)).unwrap();
        assert_eq!((&aq["operationName"], &aq["extensions"]["persistedQuery"]["sha256Hash"], &aq["variables"]["uri"], &aq["variables"]["offset"], &aq["variables"]["limit"]),
            (&json!("queryAlbumTracks"), &json!(ALBUM_TRACKS_QUERY_HASH), &json!("spotify:album:abc"), &json!(300), &json!(17)));
        let parsed: GqlResponse<AlbumCountsData> = serde_json::from_str(r#"{"data":{"albumUnion":{"tracksV2":{"items":[
            {"track":{"uri":"spotify:track:one","playcount":"1234567"}},
            {"track":{"uri":"spotify:track:two","playcount":42}},
            {"track":{"uri":"spotify:track:zero","playcount":"0"}},
            {"track":{"uri":"spotify:track:missing"}},
            {"track":null}
        ]}}}}"#).unwrap();
        let mut counts = HashMap::new();
        collect_playcount_items(parsed.data.as_ref().unwrap().albumUnion.as_ref().unwrap().tracksV2.as_ref().unwrap(), &mut counts);
        let mut rows = vec![
            TrackRef { uri: "spotify:track:one".into(), ..TrackRef::default() },
            TrackRef { uri: "spotify:track:two".into(), ..TrackRef::default() },
            TrackRef { uri: "spotify:track:zero".into(), ..TrackRef::default() },
        ];
        apply_playcounts(&mut rows, &counts);
        assert_eq!((rows[0].play_count, rows[1].play_count, rows[2].play_count), (Some(1_234_567), Some(42), None));
        for null_body in [r#"{"data":null}"#, r#"{"data":{"albumUnion":null}}"#, r#"{"data":{"albumUnion":{"tracksV2":null}}}"#, r#"{"data":{"albumUnion":{"tracksV2":{"items":null}}}}"#] {
            let p: GqlResponse<AlbumCountsData> = serde_json::from_str(null_body).unwrap();
            let mut c = HashMap::new();
            if let Some(items) = p.data.as_ref().and_then(|d| d.albumUnion.as_ref()).and_then(|a| a.tracksV2.as_ref()) {
                collect_playcount_items(items, &mut c);
            }
            assert!(c.is_empty());
        }

        // Artist overview full parse, gallery zero-dimension degradation, rotation, schemas, and metadata4 fallback.
        let overview = parse_artist_overview_payload(br#"{"data":{"artistUnion":{
            "profile":{"biography":{"text":"  A real biography.\nSecond paragraph.  "}},
            "visuals":{
                "avatarImage":{"sources":[{"url":"header-small","width":320,"height":320},{"url":"header-large","width":1200,"height":1200}]},
                "gallery":{"items":[
                    {"sources":[{"url":"bio-small","width":400,"height":268},{"url":"bio-large","width":1600,"height":1072}]},
                    {"sources":[{"url":"bio-second","width":1800}]},
                    {"sources":[{"url":"zeroed","width":0,"height":0}]}
                ]}
            },
            "stats":{"followers":1200,"monthlyListeners":"3400","worldRank":42,"topCities":{"items":[
                {"city":"London","country":"GB","region":"England","numberOfListeners":900},
                {"city":"Sparse City","country":null,"numberOfListeners":null},
                {"city":null,"numberOfListeners":1}
            ]}},
            "discography":{
                "topTracks":{"items":[{"track":{"uri":"spotify:track:first","playcount":"99"}},{"track":null},{"track":{"uri":"spotify:track:zero","playcount":0}}]},
                "popularReleasesAlbums":{"items":[
                    {"uri":"spotify:album:first","name":"Album One","date":{"year":2024},
                     "coverArt":{"sources":[{"url":"small","width":64},{"url":"cover-one","width":300}]},
                     "artists":{"items":[{"uri":"spotify:artist:owner","profile":{"name":"Owner"}}]}},
                    {"uri":"spotify:album:second","name":"Album Two"}
                ]},
                "popularReleasesSingles":{"items":[{"uri":"spotify:album:single","name":"Single One"}]},
                "popularReleasesCompilations":null
            },
            "relatedContent":{"relatedArtists":{"items":[
                {"uri":"spotify:artist:related","profile":{"name":"Related"},
                 "visuals":{"avatarImage":{"sources":[{"url":"related-large","width":640},{"url":"related-right","width":320}]}}},
                {"uri":null,"profile":{"name":"Not a card"}}
            ]}}
        }}}"#).unwrap();
        assert_eq!(overview.overview.biography.as_deref(), Some("A real biography.\nSecond paragraph."));
        assert_eq!(overview.overview.header_image_url.as_deref(), Some("header-large"));
        assert_eq!(overview.overview.biography_images, vec![
            ArtistImage { url: "bio-large".into(), width: Some(1600), height: Some(1072) },
            ArtistImage { url: "bio-second".into(), width: Some(1800), height: None },
            ArtistImage { url: "zeroed".into(), width: None, height: None },
        ]);
        assert_eq!((overview.overview.followers, overview.overview.monthly_listeners, overview.overview.world_rank), (Some(1200), Some(3400), Some(42)));
        assert_eq!((overview.overview.top_cities.len(), overview.overview.top_cities[1].country.as_str(), overview.overview.top_cities[1].listeners), (2, "", None));
        assert_eq!(overview.overview.popular_releases.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Album One", "Album Two", "Single One"]);
        assert_eq!((overview.overview.popular_releases[0].cover_url.as_str(), overview.overview.related_artists.len(), overview.overview.related_artists[0].cover_url.as_str()),
            ("cover-one", 1, "related-right"));
        assert_eq!((overview.top_playcounts.get("spotify:track:first"), overview.top_playcounts.get("spotify:track:zero")), (Some(&99), None));

        let mut last_error = String::new();
        assert!(accept_artist_overview_attempt(&mut last_error, Ok(br#"{"errors":[{"message":"PersistedQueryNotFound"}]}"#.to_vec())).is_none());
        assert!(last_error.contains("rejected"));
        let sparse = accept_artist_overview_attempt(
            &mut last_error,
            Ok(br#"{"data":{"artistUnion":{"profile":null,"stats":null,"discography":{"popularReleasesAlbums":{"items":[{"uri":"spotify:album:sparse","name":null,"coverArt":{"sources":null},"artists":{"items":null}}]}}}}}"#.to_vec()),
        ).unwrap();
        assert!(sparse.overview.biography.is_none() && sparse.overview.popular_releases.is_empty() && sparse.top_playcounts.is_empty());

        let bodies: Vec<serde_json::Value> = ARTIST_OVERVIEW_SCHEMAS
            .iter()
            .map(|s| serde_json::from_str(&artist_overview_body("spotify:artist:id", *s)).unwrap())
            .collect();
        assert_eq!(bodies[0]["variables"], json!({"uri": "spotify:artist:id", "locale": ""}));
        assert_eq!(bodies[1]["variables"], json!({"uri": "spotify:artist:id", "locale": "", "preReleaseV2": false}));
        assert_eq!(bodies[2]["variables"], json!({"uri": "spotify:artist:id", "preReleaseV2": false}));
        assert_eq!(bodies[3]["variables"], json!({"uri": "spotify:artist:id"}));

        let mut artist = test_artist("0123456789ABCDEFGHIJKL", "Artist");
        artist.popularity = 73;
        artist.portrait_group = Images(vec![image(ImageSize::SMALL, 0xa1), image(ImageSize::LARGE, 0xa2)]);
        artist.biographies.0.push(Biography {
            text: "Metadata biography".into(),
            portraits: Images(vec![image(ImageSize::SMALL, 0xb1), image(ImageSize::LARGE, 0xb2)]),
            portrait_group: Vec::new(),
        });
        let mut rel = test_artist("1123456789ABCDEFGHIJKL", "Related");
        rel.portrait_group = Images(vec![image(ImageSize::DEFAULT, 0xef)]);
        artist.related = Artists(vec![rel]);
        let fallback = merge_artist_overview(&artist, None, None).unwrap();
        assert_eq!((fallback.biography.as_deref(), fallback.popularity, fallback.related_artists.len()), (Some("Metadata biography"), Some(73), 1));
        assert_eq!(fallback.biography_images, vec![ArtistImage { url: format!("{COVER_BASE}{}", "b2".repeat(20)), width: Some(300), height: Some(300) }]);

        // Catalogue release selection, round-robin paging, year sorting, and official discography dates.
        assert_eq!(selected_release_group_indices(&[]).unwrap(), [0, 1, 2, 3]);
        assert_eq!(selected_release_group_indices(&["singles".into(), "albums".into()]).unwrap(), [1, 0]);
        assert!(selected_release_group_indices(&["podcasts".into()]).is_err());

        let groups = [
            vec![album_uri_t("0abcdefghijklmnopqrst0"), album_uri_t("0abcdefghijklmnopqrst1"), album_uri_t("0abcdefghijklmnopqrst2")],
            vec![album_uri_t("0abcdefghijklmnopqrst3"), album_uri_t("0abcdefghijklmnopqrst4"), album_uri_t("0abcdefghijklmnopqrst5")],
            vec![album_uri_t("0abcdefghijklmnopqrst6"), album_uri_t("0abcdefghijklmnopqrst7"), album_uri_t("0abcdefghijklmnopqrst8")],
            vec![album_uri_t("0abcdefghijklmnopqrst9"), album_uri_t("0abcdefghijklmnopqrstA"), album_uri_t("0abcdefghijklmnopqrstB")],
        ];
        let rr = balanced_artist_release_page(&groups, INITIAL_ARTIST_RELEASES);
        assert_eq!(rr.iter().map(|(_, u)| id_of(u)).collect::<Vec<_>>(), [
            "0abcdefghijklmnopqrst0", "0abcdefghijklmnopqrst3", "0abcdefghijklmnopqrst6", "0abcdefghijklmnopqrst9",
            "0abcdefghijklmnopqrst1", "0abcdefghijklmnopqrst4", "0abcdefghijklmnopqrst7", "0abcdefghijklmnopqrstA",
            "0abcdefghijklmnopqrst2", "0abcdefghijklmnopqrst5", "0abcdefghijklmnopqrst8", "0abcdefghijklmnopqrstB",
        ]);
        let sparse_groups = [vec![album_uri_t("0abcdefghijklmnopqrstu"), album_uri_t("1abcdefghijklmnopqrstu")], Vec::new(), vec![album_uri_t("2abcdefghijklmnopqrstu")], Vec::new()];
        let sp_page = balanced_artist_release_page(&sparse_groups, INITIAL_ARTIST_RELEASES);
        assert_eq!(sp_page.iter().map(|(g, u)| (*g, id_of(u))).collect::<Vec<_>>(),
            [(0, "0abcdefghijklmnopqrstu".into()), (2, "2abcdefghijklmnopqrstu".into()), (0, "1abcdefghijklmnopqrstu".into())]);

        let seed = |name: &str, year| CatalogueReleaseSeed {
            header: AlbumBrowse { album: AlbumRef { name: name.into(), year, ..Default::default() }, ..Default::default() },
            track_uris: Vec::new(),
        };
        let mut releases = vec![seed("old album", Some(2010)), seed("new single", Some(2024)), seed("recent album", Some(2023)), seed("new album", Some(2024)), seed("undated", None)];
        order_catalogue_manifest(&mut releases, 3);
        assert_eq!(releases.iter().map(|r| r.header.album.name.as_str()).collect::<Vec<_>>(), ["new single", "new album", "recent album", "old album", "undated"]);
        let mut single_group = releases.clone();
        single_group.reverse();
        let before: Vec<_> = single_group.iter().map(|r| r.header.album.name.clone()).collect();
        order_catalogue_manifest(&mut single_group, 1);
        assert_eq!(single_group.iter().map(|r| r.header.album.name.clone()).collect::<Vec<_>>(), before);

        let (albums_p, consumed, total) = parse_artist_discography_page(br#"{"data":{"artistUnion":{"discography":{"albums":{"totalCount":2,"items":[
            {"releases":{"items":[{"uri":"spotify:album:0abcdefghijklmnopqrstu","date":{"isoString":"2025-10-03T00:00:00Z","year":2025}},{"uri":"spotify:album:1abcdefghijklmnopqrstu","date":{"isoString":"2025-10-03T00:00:00Z","year":2025}}]}},
            {"releases":{"items":[{"uri":"spotify:album:2abcdefghijklmnopqrstu","date":{"isoString":"2024-04-19T00:00:00Z","year":2024}}]}}
        ]}}}}}"#, 0).unwrap();
        assert_eq!((consumed, total), (2, 2));
        let (singles_p, _, _) = parse_artist_discography_page(br#"{"data":{"artistUnion":{"discography":{"singles":{"totalCount":2,"items":[
            {"releases":{"items":[{"uri":"spotify:album:3abcdefghijklmnopqrstu","date":{"isoString":"2025-10-03T00:00:00Z","year":2025}}]}},
            {"releases":{"items":[{"uri":"spotify:album:4abcdefghijklmnopqrstu","date":{"isoString":"2025-09-01T00:00:00Z","year":2025}}]}}
        ]}}}}}"#, 1).unwrap();
        assert_eq!(merge_official_discography([albums_p, singles_p]).iter().map(id_of).collect::<Vec<_>>(),
            ["0abcdefghijklmnopqrstu", "3abcdefghijklmnopqrstu", "4abcdefghijklmnopqrstu", "2abcdefghijklmnopqrstu"]);
        let disc_body: serde_json::Value = serde_json::from_str(&artist_discography_body("spotify:artist:id", 1, 20, 40).unwrap()).unwrap();
        assert_eq!((&disc_body["operationName"], &disc_body["variables"]["order"], &disc_body["extensions"]["persistedQuery"]["sha256Hash"]),
            (&json!("queryArtistDiscographySingles"), &json!("DATE_DESC"), &json!(ARTIST_DISCOGRAPHY_HASH)));
    }

    #[test]
    fn radio_and_apollo_parsers() {
        let InspiredBySource::Tracks(tracks) = parse_inspired_by(br#"{"mediaItems":[
            {"uri":"spotify:track:0123456789ABCDEFGHIJKL"},{"uri":7},
            {"uri":"spotify:episode:0123456789ABCDEFGHIJKL"},{"uri":"spotify:track:1123456789ABCDEFGHIJKL"}
        ],"futureField":true}"#).unwrap() else { panic!("expected tracks") };
        assert_eq!(tracks.iter().map(uri_of).collect::<Vec<_>>(), ["spotify:track:0123456789ABCDEFGHIJKL", "spotify:track:1123456789ABCDEFGHIJKL"]);
        let InspiredBySource::Playlist(pl) = parse_inspired_by(br#"{"result":{"context":{"uri":"spotify:playlist:2123456789ABCDEFGHIJKL"}}}"#).unwrap() else { panic!("expected playlist") };
        assert_eq!(uri_of(&pl), "spotify:playlist:2123456789ABCDEFGHIJKL");
        assert!(parse_inspired_by(br#"{"mediaItems":[{"uri":null}]}"#).is_err() && parse_inspired_by(b"not json").is_err());

        let attrs = |picture, picture_sizes| PlaylistAttributes {
            name: String::new(), description: String::new(), picture, is_collaborative: false,
            pl3_version: String::new(), is_deleted_by_owner: false, client_id: String::new(),
            format: String::new(), format_attributes: Default::default(), picture_sizes,
        };
        let sizes = PictureSizes(vec![PictureSize { target_name: "default".into(), url: "https://i.scdn.co/image/from-size".into() }]);
        assert_eq!(playlist_attributes_cover(&attrs(vec![0xAB, 0xCD], sizes.clone())).as_deref(), Some("https://i.scdn.co/image/abcd"));
        assert_eq!(playlist_attributes_cover(&attrs(Vec::new(), sizes)).as_deref(), Some("https://i.scdn.co/image/from-size"));
        assert_eq!(playlist_attributes_cover(&attrs(Vec::new(), PictureSizes(vec![PictureSize { target_name: "default".into(), url: String::new() }]))), None);

        let apollo = parse_apollo_tracks(br#"{"tracks":[
            {"original_gid":"0123456789ABCDEFGHIJKL"},
            {"original_gid":"00000000000000000000000000000001"},
            {"uri":"spotify:track:1123456789ABCDEFGHIJKL"},
            {"original_gid":"bad","uri":"spotify:episode:2123456789ABCDEFGHIJKL"},
            {"future":"ignored"}
        ]}"#).unwrap();
        assert_eq!((apollo.len(), uri_of(&apollo[0]).as_str(), uri_of(&apollo[2]).as_str()),
            (3, "spotify:track:0123456789ABCDEFGHIJKL", "spotify:track:1123456789ABCDEFGHIJKL"));
        assert!(matches!(apollo[1], SpotifyUri::Track { .. }) && parse_apollo_tracks(br#"{"tracks":"wrong"}"#).is_err());

        assert!(matches!(parse_radio_seed("0123456789ABCDEFGHIJKL").unwrap(), RadioSeed::Track(u) if uri_of(&u) == "spotify:track:0123456789ABCDEFGHIJKL"));
        assert!(matches!(parse_radio_seed("artist:0123456789ABCDEFGHIJKL").unwrap(), RadioSeed::Artist(u) if uri_of(&u) == "spotify:artist:0123456789ABCDEFGHIJKL"));
        assert!(parse_radio_seed("artist:not-an-id").is_err());

        let mk = |id: &str| TrackRef { id: id.into(), uri: format!("spotify:track:{id}"), name: id.into(), ..TrackRef::default() };
        let mut ranked = vec![mk("first"), mk("seed"), mk("first"), mk("second")];
        ranked.extend((0..60).map(|i| mk(&format!("rank-{i}"))));
        let list = ranked_radio_tracks(mk("seed"), ranked);
        assert_eq!((list.len(), list[0].id.as_str(), list[1].id.as_str(), list[2].id.as_str()), (MAX_RADIO_RECOMMENDATIONS + 1, "seed", "first", "second"));
        assert_eq!(list.iter().filter(|t| t.id == "seed").count(), 1);
        assert_eq!(list.iter().filter(|t| t.id == "first").count(), 1);
    }

    #[test]
    fn bounded_cache_and_eviction_suite() {
        let now = Instant::now();
        let mut cache: BoundedCache<String, Option<u32>> = BoundedCache::new(4, option_ttl);
        cache.insert_at("pos".into(), Some(42), now);
        assert_eq!(cache.get_at(&"pos".into(), now + Duration::from_secs(60)), Some(Some(42)));
        assert_eq!(cache.get_at(&"pos".into(), now + ARTIST_OVERVIEW_SUCCESS_TTL), None);

        cache.insert_at("neg".into(), None, now);
        assert_eq!(cache.get_at(&"neg".into(), now + ARTIST_OVERVIEW_FAILURE_TTL - Duration::from_millis(1)), Some(None));
        assert_eq!(cache.get_at(&"neg".into(), now + ARTIST_OVERVIEW_FAILURE_TTL), None);

        // Refresh never evicts; fresh key at capacity evicts the stalest resident.
        let mut bounded: BoundedCache<String, Option<u32>> = BoundedCache::new(4, option_ttl);
        for i in 0..4u64 {
            bounded.insert_at(format!("k-{i}"), None, now + Duration::from_millis(i));
        }
        bounded.insert_at("k-1".into(), None, now + Duration::from_millis(4));
        assert_eq!(bounded.entries.len(), 4);
        assert!(bounded.entries.contains_key("k-0"));
        bounded.insert_at("k-new".into(), None, now + Duration::from_millis(5));
        assert_eq!(bounded.entries.len(), 4);
        assert!(!bounded.entries.contains_key("k-0") && bounded.entries.contains_key("k-new"));

        // Batched stalest-first eviction + batch clamping.
        let mut batch_map: HashMap<String, Instant> = (0..64)
            .map(|i| (i.to_string(), now + Duration::from_secs(i as u64)))
            .collect();
        evict_oldest_for_fresh_key(&mut batch_map, 64, 8, true, |stamp| *stamp);
        assert_eq!(batch_map.len(), 56);
        for i in 0..64 {
            assert_eq!(batch_map.contains_key(&i.to_string()), i >= 8);
        }
        let mut small: HashMap<String, Instant> = [("only".into(), now)].into_iter().collect();
        evict_oldest_for_fresh_key(&mut small, 1, FILE_IDS_EVICTION_BATCH, true, |stamp| *stamp);
        assert!(small.is_empty());
    }

    #[test]
    fn file_index_and_playlist_memo() {
        let dir = TempDir::new();
        let cache = dir.audio_cache();

        // Episodes are never marked downloaded even with files on disk.
        let (ep_audio, ep_video) = (file_id(0x7b), file_id(0x7c));
        let mut ep = test_episode("1123456789ABCDEFGHIJKL", "Cached episode");
        ep.audio.insert(AudioFileFormat::OGG_VORBIS_96, ep_audio);
        ep.videos.push(ep_video);
        let mut ep_row = episode_ref(&ep, String::new(), &us_policy(false)).track;
        for (fid, bytes) in [(ep_video, b"video".as_slice()), (ep_audio, b"audio".as_slice())] {
            let p = cache.file_path(fid).unwrap();
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        assert!(cached_track_ids(&[ep_row.id.clone()], Some(&cache)).is_empty() && !ep_row.cached);
        ep_row.cached = true;
        let memo = PlaylistMemo { rows: vec![ep_row].into(), files: HashMap::new() };
        assert!(!memo.rows_with_marks(Some(&cache), &FILE_IDS)[0].cached);
        assert!(cached_track_ids(&["1indexDDDDDDDDDDDDDDDD".into()], None).is_empty());

        // Alternatives and played regional files are preserved across metadata refreshes.
        let mut region = test_track("1indexAAAAAAAAAAAAAAAA", "Region", 1000, test_album("1indexBBBBBBBBBBBBBBBB", "A", Vec::new(), Default::default()), Vec::new());
        region.alternatives = Tracks(vec![track_uri_t("1indexCCCCCCCCCCCCCCCC")]);
        remember_track_files("1indexAAAAAAAAAAAAAAAA", &region);
        {
            let idx = FILE_IDS.read().unwrap();
            let entry = idx.get("1indexAAAAAAAAAAAAAAAA").unwrap();
            assert!(entry.files.is_empty() && entry.alternatives == ["1indexCCCCCCCCCCCCCCCC"]);
        }

        let (orig, sel) = (file_id(0xa1), file_id(0xa2));
        let mut replaced = test_track("2indexAAAAAAAAAAAAAAAA", "Replaced", 1000, test_album("2indexCCCCCCCCCCCCCCCC", "A", Vec::new(), Default::default()), Vec::new());
        replaced.files.insert(AudioFileFormat::OGG_VORBIS_96, orig);
        replaced.alternatives = Tracks(vec![track_uri_t("2indexBBBBBBBBBBBBBBBB")]);
        remember_track_files("2indexAAAAAAAAAAAAAAAA", &replaced);
        remember_cached_file("2indexAAAAAAAAAAAAAAAA", sel);
        remember_cached_file("2indexAAAAAAAAAAAAAAAA", sel);
        remember_cached_file("2indexAAAAAAAAAAAAAAAA", orig);
        {
            let idx = FILE_IDS.read().unwrap();
            let entry = idx.get("2indexAAAAAAAAAAAAAAAA").unwrap();
            assert_eq!((entry.files.as_slice(), entry.alternatives.as_slice()), (&[orig, sel][..], &["2indexBBBBBBBBBBBBBBBB".to_owned()][..]));
        }

        let reg_file = file_id(0xa3);
        let reg_track = test_track("3indexAAAAAAAAAAAAAAAA", "Reg", 1000, test_album("3indexBBBBBBBBBBBBBBBB", "A", Vec::new(), Default::default()), Vec::new());
        cache.save_file(reg_file, &mut std::io::Cursor::new(b"complete regional file")).unwrap();
        remember_cached_file("3indexAAAAAAAAAAAAAAAA", reg_file);
        remember_track_files("3indexAAAAAAAAAAAAAAAA", &reg_track);
        assert_eq!(cached_track_ids(&["3indexAAAAAAAAAAAAAAAA".into()], Some(&cache)), ["3indexAAAAAAAAAAAAAAAA"]);
        assert!(missing_cached_track_ids(&["3indexAAAAAAAAAAAAAAAA".into()], &cache).is_empty());

        // track_is_cached records hits into cache_index.
        let idx_file = file_id(0x5c);
        let idx_path = cache.file_path(idx_file).unwrap();
        std::fs::create_dir_all(idx_path.parent().unwrap()).unwrap();
        std::fs::write(&idx_path, b"cached before index").unwrap();
        crate::cache_index::install(dir.0.join("audio-index.json"), HashSet::from([idx_file]));
        assert_eq!(crate::cache_index::cached_among(["4indexAAAAAAAAAAAAAAAA"], &cache), None);
        assert!(track_is_cached("4indexAAAAAAAAAAAAAAAA", &[idx_file], &cache));
        assert_eq!(crate::cache_index::cached_among(["4indexAAAAAAAAAAAAAAAA"], &cache), Some(vec!["4indexAAAAAAAAAAAAAAAA".into()]));
        crate::cache_index::uninstall();

        // Playlist rows key & revision/policy memoization + mark re-derivation.
        let policy = us_policy(false);
        let key = playlist_rows_key("me", "abc", &policy).unwrap();
        assert_eq!(playlist_rows_key("me", "abc", &policy), Some(key.clone()));
        assert_ne!(playlist_rows_key("me", "abd", &policy), Some(key.clone()));
        assert_ne!(playlist_rows_key("you", "abc", &policy), Some(key.clone()));
        assert_eq!(playlist_rows_key("me", "", &policy), None);
        for moved in [
            AvailabilityPolicy { country: "DE".into(), ..policy.clone() },
            AvailabilityPolicy { catalogue: "free".into(), ..policy.clone() },
            AvailabilityPolicy { filter_explicit: true, ..policy.clone() },
        ] {
            assert_ne!(playlist_rows_key("me", "abc", &moved), Some(key.clone()));
        }

        let memo = Mutex::new(BoundedCache::new(4, no_ttl));
        let hit = |policy: &AvailabilityPolicy, user: &str, id: &str, revision: &str| {
            memo_playlist_tracks(&memo, playlist_tracks_key(policy, user, id, revision).as_ref())
        };
        let remember = |user, id, revision, items: &[_], rows: &[TrackRef]| {
            remember_playlist_tracks(
                &memo, playlist_tracks_key(&policy, user, id, revision), items,
                &rows.to_vec().into(), std::iter::empty(),
            );
        };
        let stored = TrackRef { uri: "spotify:track:0123456789ABCDEFGHIJKL".into(), ..TrackRef::default() };
        let items = |n: usize| vec![(track_uri_t("0123456789ABCDEFGHIJKL"), None); n];
        remember("memo-user", "1memoPlaylist", "rev-a", &items(1), std::slice::from_ref(&stored));
        assert!(hit(&policy, "memo-user", "1memoPlaylist", "rev-a").is_some());

        // Refuses moved revision, user, changed policy, empty revision, partial resolve, and embargo.
        assert!(hit(&policy, "memo-user", "1memoPlaylist", "rev-b").is_none());
        assert!(hit(&policy, "other-user", "1memoPlaylist", "rev-a").is_none());
        for changed in [
            AvailabilityPolicy { country: "DE".into(), ..policy.clone() },
            AvailabilityPolicy { catalogue: "free".into(), ..policy.clone() },
            AvailabilityPolicy { filter_explicit: true, ..policy.clone() },
        ] {
            assert!(hit(&changed, "memo-user", "1memoPlaylist", "rev-a").is_none());
        }
        remember("memo-user", "1memoEmpty", "", &items(1), &[stored]);
        assert!(hit(&policy, "memo-user", "1memoEmpty", "").is_none());

        let rows = [
            TrackRef { id: "1partialAAAAAAAAAAAAAAA".into(), ..TrackRef::default() },
            TrackRef { id: "1partialBBBBBBBBBBBBBBB".into(), ..TrackRef::default() },
        ];
        remember("partial-user", "1partialPl", "rev-a", &items(2), &rows[..1]);
        assert!(hit(&policy, "partial-user", "1partialPl", "rev-a").is_none());
        remember("partial-user", "1partialPl", "rev-a", &items(2), &rows);
        assert!(hit(&policy, "partial-user", "1partialPl", "rev-a").is_some());
        let dup_rows = [rows[0].clone(), rows[0].clone(), rows[1].clone()];
        remember("partial-user", "1partialDup", "rev-a", &items(3), &dup_rows);
        assert!(hit(&policy, "partial-user", "1partialDup", "rev-a").is_some());
        remember("partial-user", "1partialDupLoss", "rev-a", &items(3), &dup_rows[..2]);
        assert!(hit(&policy, "partial-user", "1partialDupLoss", "rev-a").is_none());

        let embargoed = [TrackRef { id: "1embargoAAAAAAAAAAAAAA".into(), unavailable: true, unavailable_reason: Some(RELEASE_EMBARGO_REASON.into()), ..TrackRef::default() }];
        remember("embargo-user", "1embargoPl", "rev-a", &items(1), &embargoed);
        assert!(hit(&policy, "embargo-user", "1embargoPl", "rev-a").is_none());
        let settled = [TrackRef { id: "1embargoAAAAAAAAAAAAAA".into(), unavailable: true, unavailable_reason: Some("not available in your country".into()), ..TrackRef::default() }];
        remember("embargo-user", "1embargoSettled", "rev-a", &items(1), &settled);
        assert!(hit(&policy, "embargo-user", "1embargoSettled", "rev-a").is_some());
    }

    #[test]
    fn warm_playlist_marks_survive_file_index_eviction_and_follow_disk_hits() {
        let dir = TempDir::new();
        let cache = dir.audio_cache();
        let id = "0123456789ABCDEFGHIJKL";
        let track = track_uri_t(id);
        let episode = SpotifyUri::from_uri(&format!("spotify:episode:{id}")).unwrap();
        let items = [(track.clone(), Some(1)), (episode.clone(), None), (track.clone(), Some(3))];
        let (original, playback) = (file_id(0x5a), file_id(0x5b));
        let mut index = HashMap::new();
        let now = Instant::now();
        remember_playback_file(&mut index, id, original, now);
        let memo = Mutex::new(BoundedCache::new(4, no_ttl));
        let key = playlist_tracks_key(&us_policy(false), "warm-user", "warm-playlist", "rev-a");
        let rows = [
            TrackRef { id: id.into(), uri: uri_of(&track), unavailable: true, ..TrackRef::default() },
            TrackRef { id: id.into(), uri: uri_of(&episode), ..TrackRef::default() },
        ];
        let rows = playlist_tracks_from_resolved(&items, &rows).into();
        remember_playlist_tracks(&memo, key.clone(), &items, &rows, [
            (id.to_owned(), Arc::clone(&index[id].files)),
        ]);

        let newer = now + Duration::from_secs(1);
        for i in 0..FILE_IDS_CAPACITY {
            remember_playback_file(&mut index, &format!("unrelated-{i}"), original, newer);
        }
        assert!(!index.contains_key(id));
        let file_index = RwLock::new(index);
        let cached = || memo_playlist_tracks(&memo, key.as_ref()).unwrap();

        let write_file = |file_id| {
            let path = cache.file_path(file_id).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"audio").unwrap();
            path
        };
        let original_path = write_file(original);
        let marked = cached().rows_with_marks(Some(&cache), &file_index);
        assert_eq!(marked.iter().map(|row| (row.added_at, row.unavailable, row.cached)).collect::<Vec<_>>(),
            [(Some(1), true, true), (None, false, false), (Some(3), true, true)]);
        assert_eq!(cached().held_marks(&cache, &file_index), [id]);

        std::fs::remove_file(original_path).unwrap();
        remember_playback_file(&mut file_index.write().unwrap(), id, playback, newer);
        assert!(cached().held_marks(&cache, &file_index).is_empty(), "a remembered ID alone is not a disk hit");
        let playback_path = write_file(playback);
        assert_eq!(cached().held_marks(&cache, &file_index), [id]);
        assert!(cached().rows_with_marks(Some(&cache), &file_index)[0].cached);
        std::fs::remove_file(playback_path).unwrap();
        assert!(cached().held_marks(&cache, &file_index).is_empty());
        assert!(!cached().rows_with_marks(Some(&cache), &file_index)[0].cached);
    }

    #[test]
    fn track_lyrics_id_normalization_and_parsing() {
        assert_eq!(
            normalize_lyrics_track_id("spotify:track:1BxfuPKGuaTgP7aM0Bbdwr").unwrap(),
            "1BxfuPKGuaTgP7aM0Bbdwr"
        );
        assert_eq!(
            normalize_lyrics_track_id("  1BxfuPKGuaTgP7aM0Bbdwr  ").unwrap(),
            "1BxfuPKGuaTgP7aM0Bbdwr"
        );
        for bad in ["", "short", "spotify:episode:1BxfuPKGuaTgP7aM0Bbdwr", "1BxfuPKGuaTgP7aM0Bbdw/"] {
            assert!(normalize_lyrics_track_id(bad).is_err(), "expected error for {bad:?}");
        }

        // Line-synced JSON with both string and numeric startTimeMs, unsorted order, musical interlude, and trailing blank line.
        let synced_body = br#"{
            "lyrics": {
                "syncType": "LINE_SYNCED",
                "lines": [
                    {"startTimeMs": 22500, "words": "Second line"},
                    {"startTimeMs": "12000", "words": "  First line  "},
                    {"startTimeMs": "31000", "words": "\u266a"},
                    {"startTimeMs": "42000", "words": "   "}
                ],
                "provider": "MusixMatch",
                "providerDisplayName": "Musixmatch",
                "isRtlLanguage": false
            }
        }"#;
        let synced = parse_track_lyrics(synced_body).unwrap().unwrap();
        assert_eq!(synced.sync_type, "LINE_SYNCED");
        assert_eq!(synced.provider, "Musixmatch");
        assert!(!synced.is_rtl);
        assert_eq!(synced.lines, vec![
            LyricLine { start_time_ms: 12_000, words: "First line".into() },
            LyricLine { start_time_ms: 22_500, words: "Second line".into() },
            LyricLine { start_time_ms: 31_000, words: "♪".into() },
        ]);

        // Unsynced JSON with RTL flag and provider fallback when providerDisplayName is empty.
        let unsynced_body = br#"{
            "lyrics": {
                "syncType": "UNSYNCED",
                "lines": [
                    {"startTimeMs": "0", "words": "Line one"},
                    {"startTimeMs": "0", "words": "Line two"}
                ],
                "provider": "LyricFind",
                "providerDisplayName": "   ",
                "isRtlLanguage": true
            }
        }"#;
        let unsynced = parse_track_lyrics(unsynced_body).unwrap().unwrap();
        assert_eq!(unsynced.sync_type, "UNSYNCED");
        assert_eq!(unsynced.provider, "LyricFind");
        assert!(unsynced.is_rtl);
        assert_eq!(unsynced.lines.len(), 2);

        // Empty body, error flag, missing lyrics object, and blank-only lines resolve cleanly to Ok(None).
        for empty in [
            b"".as_slice(),
            b"   \n\t ".as_slice(),
            br#"{"error":true,"message":"not found"}"#.as_slice(),
            br#"{}"#.as_slice(),
            br#"{"lyrics":{"syncType":"LINE_SYNCED","lines":[]}}"#.as_slice(),
            br#"{"lyrics":{"syncType":"LINE_SYNCED","lines":[{"startTimeMs":"0","words":"  "}]}}"#.as_slice(),
        ] {
            assert_eq!(parse_track_lyrics(empty).unwrap(), None);
        }
    }
}
