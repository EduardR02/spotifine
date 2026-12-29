//! Tauri command layer: frontend-facing commands plus the background tasks
//! that keep `AppState`, the disk caches, and the frontend events in sync.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::app::{
    apply_device_volume_switch, carry_local_fields, clear_cache_directory, compute_cache_stats,
    data_dir, flush_app_settings, insert_created_playlist, is_followed_playlist,
    load_account_library_from_disk, load_app_settings, load_playlist_tracks_entry,
    normalize_output_device, now_secs, order_by_last_activity, playlist_detail_from_cache,
    playlist_qualifies, record_device_volume, remove_from_tracks_index, remove_membership,
    remove_playlist_tracks_files, remember_last_account, save_membership, save_playlist_list,
    save_playlist_list_fast, save_playlist_tracks_entry,
    touch_playlist_activity as stamp_playlist_activity, touch_playlist_played, update_app_settings,
    update_app_settings_async, update_app_settings_deferred, upsert_membership, upsert_playlist,
    upsert_tracks_index, AppSettings, AppState, MembershipEntry, PlaylistListCache,
    PlaylistRefreshOwner, PlaylistTracksEntry, PlaylistTracksIndexEntry, RefreshCause,
    CACHE_STATS_TTL_SECS, unmark_cached_rows, LIBRARY_PAGE_SIZE, LIKED_MEMBERSHIP_ID,
};
use crate::engine_host::{EngineHost, PlayedPlaylistRow, PlaylistRowStart, RestoreSnapshot, StateLine};
use crate::log;
use crate::media_keys;
use crate::personal_api::{
    Authorization as PersonalAuthorization, PersonalApi, Status as PersonalStatus,
};
use crate::playback_router::{Action as PlaybackAction, DeviceDiscovery, PlaybackRouter};
use crate::presentation;
use crate::soloist::{SoloistManager, SoloistStatus, SoloistUpdateOutcome};
use crate::soloist_quality::{self, SoloistQuality};
use crate::types::{
    default_history_page_size, AlbumDetail, AppState as AppStateSnapshot, Artist,
    ArtistCataloguePage, ArtistDetail, AudioOutputDevice, CacheStats, Canvas, EpisodeDetail,
    HistoryPage, HistoryQuery, HistorySort, LibraryItem, LibraryNodeDetail, LikedSongsPage,
    LoopRange, PlaybackEvent, PlaybackState, Playlist, PlaylistDetail, PlaylistRead,
    PlaylistRecommendations, PlaylistRows, PlaylistUnchanged, PositionHeartbeat, RadioDetail,
    SearchResult, Show, ShowDetail, SongwriterPlaylist, TimeRange, Track, TrackCredits,
    TrackEditDefinition, TrackEditStatus, TrackLyrics, TrackPlaylistRef, UserProfile,
    METADATA_BATCH_SIZE,
};
use parking_lot::Mutex;
use renderer_engine::{browse, collection, edits, follow};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};

/// The Windows updater exits directly after starting the installer; checkpoint
/// playback state there without shutting down the engine or destroying windows.
#[tauri::command]
pub async fn check_for_update(webview: tauri::Webview) -> Result<Option<Value>, String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = webview.updater_builder();
    #[cfg(windows)]
    let updater = {
        let app = webview.app_handle().clone();
        updater.on_before_exit(move || {
            crate::checkpoint_soloist_cursor(&app);
            if let Some(soloist) = app.try_state::<Arc<SoloistManager>>() {
                soloist.shutdown_sync();
            }
            if let Some(client) = app.try_state::<Arc<EngineHost>>() {
                crate::release_runtime_worker(|| client.checkpoint_for_update());
            }
            if let Err(error) = flush_app_settings() {
                log::warn(&format!("could not flush settings before update exit: {error}"));
            }
        })
    };
    let updater = updater.build().map_err(|error| error.to_string())?;
    let Some(update) = updater.check().await.map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    // The plugin already parsed/validated pub_date as RFC3339. Retain that
    // spelling for JS instead of adding a second date formatter dependency.
    let mut metadata = json!({
        "currentVersion": update.current_version,
        "version": update.version,
        "date": update.raw_json.get("pub_date").and_then(Value::as_str),
        "body": update.body,
        "rawJson": update.raw_json,
    });
    metadata["rid"] = json!(webview.resources_table().add(update));
    Ok(Some(metadata))
}

/// Shuts down the playback engine and flushes durable playback state before
/// restarting the application (e.g. after installing a macOS update).
#[tauri::command]
pub async fn relaunch_app(app: AppHandle) -> Result<(), String> {
    let shutdown_handle = app.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        crate::shutdown_for_exit(&shutdown_handle);
    })
    .await
    {
        log::warn(&format!("could not shut down engine before restart: {error}"));
    }
    app.restart()
}

// ---------------------------------------------------------------------------
// Playback commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn play(app: AppHandle, router: State<'_, Arc<PlaybackRouter>>) -> Result<(), String> {
    router.run(&app, PlaybackAction::Play).await
}

/// Whether the window can be seen, which decides how often a selected Spotify
/// device is read; `refresh` (on focus) reads it at once.
#[tauri::command]
pub async fn set_window_visible(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    visible: bool,
    refresh: bool,
) -> Result<(), String> {
    router.set_visible(visible, refresh);
    #[cfg(not(windows))]
    window_minimized_changed(&app, !visible);
    #[cfg(windows)]
    let _ = app;
    Ok(())
}

#[tauri::command]
pub async fn pause(app: AppHandle, router: State<'_, Arc<PlaybackRouter>>) -> Result<(), String> {
    router.run(&app, PlaybackAction::Pause).await
}

#[tauri::command]
pub async fn next(app: AppHandle, router: State<'_, Arc<PlaybackRouter>>) -> Result<(), String> {
    router.run(&app, PlaybackAction::Next).await
}

#[tauri::command]
pub async fn previous(app: AppHandle, router: State<'_, Arc<PlaybackRouter>>) -> Result<(), String> {
    router.run(&app, PlaybackAction::Previous).await
}

#[tauri::command]
pub async fn seek(app: AppHandle, router: State<'_, Arc<PlaybackRouter>>, position_ms: u32) -> Result<(), String> {
    router.run(&app, PlaybackAction::Seek(position_ms)).await
}

#[tauri::command]
pub async fn set_volume(app: AppHandle, router: State<'_, Arc<PlaybackRouter>>, percent: u8) -> Result<(), String> {
    router.run(&app, PlaybackAction::Volume(percent)).await
}

#[tauri::command]
pub async fn set_shuffle(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    enabled: bool,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::Shuffle(enabled)).await
}

#[tauri::command]
pub async fn set_repeat(app: AppHandle, router: State<'_, Arc<PlaybackRouter>>, mode: String) -> Result<(), String> {
    router.run(&app, PlaybackAction::Repeat(mode)).await
}

#[tauri::command]
pub async fn set_playback_speed(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    speed: f32,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::Speed(speed)).await
}

/// `automatic_start` is optional so clients built before the preference
/// existed keep direct-play semantics (`false`) when they omit it.
/// `start_paused` (default `false`) installs the queue with its chosen row
/// loaded paused, in one step: a start the user paused before it landed never
/// sounds, here or on a Spotify device.
#[tauri::command]
pub async fn play_queue(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    queue: Vec<Track>,
    index: usize,
    context: String,
    automatic_start: Option<bool>,
    start_paused: Option<bool>,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::Queue(queue, index, context,
        automatic_start.unwrap_or(false), start_paused.unwrap_or(false))).await
}

#[tauri::command]
pub async fn play_playlist_row(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    selection: PlaylistRows<Vec<Track>>,
    index: usize,
    context: String,
    automatic_start: Option<bool>,
    force_shuffle: Option<bool>,
    occurrences: Option<Vec<usize>>,
) -> Result<Option<PlayedPlaylistRow>, String> {
    let force_shuffle = force_shuffle.unwrap_or(false);
    let start = PlaylistRowStart {
        automatic: force_shuffle || automatic_start.unwrap_or(false), force_shuffle, occurrences,
    };
    router
        .play_playlist_row(&app, selection, index, context, start)
        .await
}

#[tauri::command]
pub async fn playlist_queue_status(
    client: State<'_, Arc<EngineHost>>,
    playlist_id: String,
) -> Result<&'static str, String> {
    client.playlist_queue_status(playlist_id).await
}

#[tauri::command]
pub async fn resume_playlist_queue(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    playlist_id: String,
    members: Option<Vec<(String, Option<i64>)>>,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::ResumePlaylistQueue(playlist_id, members)).await
}

#[tauri::command]
pub async fn play_only_track(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    track: Track,
    context: String,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::PlayOnlyTrack(track, context)).await
}

#[tauri::command]
pub async fn preview_track_edit(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    track: Track,
    cuts: Vec<TimeRange>,
    loop_range: Option<LoopRange>,
    position_ms: u32,
    preview_lease_id: u64,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::Preview(track, cuts, loop_range, position_ms, preview_lease_id)).await
}

#[tauri::command]
pub async fn restore_preview(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    preview_lease_id: u64,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::RestorePreview(preview_lease_id)).await
}

#[tauri::command]
pub async fn play_queue_index(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    index: usize,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::Index(index)).await
}

#[tauri::command]
pub async fn add_queue(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    track: Track,
    context: String,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::Add(track, context)).await
}

#[tauri::command]
pub async fn add_queue_batch(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    tracks: Vec<Track>,
    context: String,
    background: Option<bool>,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::AddBatch(tracks, context, background.unwrap_or(false))).await
}

#[tauri::command]
pub async fn play_next(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    track: Track,
    context: String,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::PlayNext(track, context)).await
}

#[tauri::command]
pub async fn play_next_batch(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    tracks: Vec<Track>,
    context: String,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::PlayNextBatch(tracks, context)).await
}

#[tauri::command]
pub async fn remove_queue(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    index: usize,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::Remove(index)).await
}

#[tauri::command]
pub async fn remove_queue_batch(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    indices: Vec<usize>,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::RemoveBatch(indices)).await
}

#[tauri::command]
pub async fn move_queue(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    from: usize,
    to: usize,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::Move(from, to)).await
}

#[tauri::command]
pub async fn move_upcoming(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    from: usize,
    to: usize,
    target_priority: Option<bool>,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::MoveUpcoming(from, to, target_priority)).await
}

#[tauri::command]
pub async fn clear_upcoming(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    priority_only: Option<bool>,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::ClearUpcoming(priority_only.unwrap_or(false))).await
}

#[tauri::command]
pub async fn get_history(
    client: State<'_, Arc<EngineHost>>,
    offset: Option<usize>,
    limit: Option<usize>,
    query: Option<String>,
    sort: Option<String>,
) -> Result<HistoryPage, String> {
    let sort = HistorySort::parse(sort.as_deref().unwrap_or("recent"))?;
    client
        .get_history(HistoryQuery {
            offset: offset.unwrap_or(0),
            limit: limit.unwrap_or_else(default_history_page_size),
            query: query.unwrap_or_default(),
            sort,
        })
        .await
}

#[tauri::command]
pub async fn clear_history(client: State<'_, Arc<EngineHost>>) -> Result<(), String> {
    client.clear_history().await
}

#[tauri::command]
pub async fn get_track_waveform(
    client: State<'_, Arc<EngineHost>>,
    track_id: String,
) -> Result<tauri::ipc::Response, String> {
    let frame = client.get_track_waveform_sfwf(&track_id).await?;
    Ok(tauri::ipc::Response::new(frame))
}

#[tauri::command]
pub async fn cancel_track_waveform(
    client: State<'_, Arc<EngineHost>>,
    track_id: String,
) -> Result<(), String> {
    client.cancel_track_waveform(&track_id).await
}

#[tauri::command]
pub async fn get_track_edit(
    client: State<'_, Arc<EngineHost>>,
    track_id: String,
    playlist_id: Option<String>,
) -> Result<TrackEditStatus, String> {
    client
        .track_edit_status(&track_id, playlist_id.as_deref())
        .await
}

#[tauri::command]
pub async fn save_track_edit(
    client: State<'_, Arc<EngineHost>>,
    track_id: String,
    duration_ms: u32,
    cuts: Vec<TimeRange>,
    loop_range: Option<LoopRange>,
) -> Result<TrackEditDefinition, String> {
    client
        .save_track_edit(&track_id, duration_ms, &cuts, loop_range)
        .await
}

#[tauri::command]
pub async fn delete_track_edit(
    client: State<'_, Arc<EngineHost>>,
    track_id: String,
) -> Result<(), String> {
    client.delete_track_edit(&track_id).await
}

#[tauri::command]
pub async fn set_playlist_track_edit_enabled(
    client: State<'_, Arc<EngineHost>>,
    playlist_id: String,
    track_id: String,
    enabled: bool,
) -> Result<(), String> {
    client
        .set_playlist_track_edit_enabled(&playlist_id, &track_id, enabled)
        .await
}

#[tauri::command]
pub async fn set_playlist_track_excluded(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    client: State<'_, Arc<EngineHost>>,
    playlist_id: String,
    track_id: String,
    excluded: bool,
) -> Result<(), String> {
    run_playlist_edit(&app, playlist_id.clone(), async {
        client
            .set_playlist_track_excluded(&playlist_id, &track_id, excluded)
            .await
    })
    .await?;
    // Exclusion is saved; remote eligibility update is best-effort.
    router.eligibility_changed(&app).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Browse commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn search(
    client: State<'_, Arc<EngineHost>>,
    query: String,
    limit: Option<usize>,
) -> Result<SearchResult, String> {
    let limit = limit.unwrap_or(10).clamp(1, 50);
    let session = client.session().await?;
    browse::search_browse(&session, &query, limit).await
}

/// Awaits completion of the current account's asynchronous startup disk load
/// (`playlist_membership.json` and `tracks/index.json`). Fast-path returns
/// immediately with zero allocation once loaded.
async fn wait_account_disk_load(state: &Mutex<AppState>) {
    loop {
        let mut rx = {
            let guard = state.lock();
            if *guard.account_disk_load.borrow() {
                return;
            }
            guard.account_disk_load.subscribe()
        };
        let _ = rx.wait_for(|ready| *ready).await;
    }
}

fn cached_playlist_detail(state: &AppState, id: &str) -> Option<((u64, u64), PlaylistDetail)> {
    if !is_followed_playlist(&state.playlists, id) { return None; }
    let entry = state.active_tracks.as_ref().filter(|entry| entry.id == id)?.clone();
    Some(((state.library_generation, state.playlist_generation(id)),
        playlist_detail_from_cache(state, entry)))
}

fn superseded_playlist_error(guard: &AppState, id: &str) -> String {
    if guard.playlists.iter().any(|playlist| playlist.id == id) {
        "playlist detail request was superseded by a newer library generation".to_owned()
    } else {
        "playlist not found".to_owned()
    }
}

#[derive(Clone, serde::Serialize)]
pub struct PlaylistPage {
    #[serde(flatten)]
    detail: PlaylistDetail,
    /// Cached rows are useful for browsing, but cannot prove a saved occurrence was removed.
    membership_fresh: bool,
}

/// Opens a followed playlist from the per-playlist disk cache on demand and
/// refreshes it in the background; otherwise fetches from the engine.
#[tauri::command]
pub async fn browse_playlist(
    app: AppHandle,
    state: State<'_, Mutex<AppState>>,
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<PlaylistPage, String> {
    wait_account_disk_load(&state).await;
    enum CacheLookup {
        Hit(((u64, u64), PlaylistDetail)),
        Disk { generation: u64, playlist_generation: u64, dir: std::path::PathBuf },
        Miss,
    }
    let lookup = {
        let guard = state.lock();
        if let Some(hit) = cached_playlist_detail(&guard, &id) {
            CacheLookup::Hit(hit)
        } else if is_followed_playlist(&guard.playlists, &id)
            && guard.tracks_index.iter().any(|entry| entry.id == id)
        {
            CacheLookup::Disk {
                generation: guard.library_generation,
                playlist_generation: guard.playlist_generation(&id),
                dir: guard.library_dir(),
            }
        } else {
            CacheLookup::Miss
        }
    };
    let cached = match lookup {
        CacheLookup::Hit(hit) => Some(hit),
        CacheLookup::Disk { generation, playlist_generation, dir } => {
            let cache_generation = client.cache_generation();
            let load_id = id.clone();
            let loaded = tokio::task::spawn_blocking(move || load_playlist_tracks_entry(&dir, &load_id))
                .await
                .ok()
                .flatten();
            if let Some(mut entry) = loaded {
                client.reconcile_cached_rows(&mut entry.tracks, cache_generation);
                let mut guard = state.lock();
                if library_generation_is_current(&guard, generation)
                    && guard.playlist_read_is_current(&id, playlist_generation)
                    && is_followed_playlist(&guard.playlists, &id)
                {
                    guard.active_tracks = Some(entry.clone());
                    Some(((generation, playlist_generation), playlist_detail_from_cache(&guard, entry)))
                } else {
                    return Err(superseded_playlist_error(&guard, &id));
                }
            } else {
                None
            }
        }
        CacheLookup::Miss => None,
    };
    if let Some(((generation, playlist_generation), detail)) = cached {
        let guard = state.lock();
        if !library_generation_is_current(&guard, generation)
            || !guard.playlist_read_is_current(&id, playlist_generation)
        {
            return Err(superseded_playlist_error(&guard, &id));
        }
        drop(guard);
        spawn_refresh_playlist(app, id, RefreshCause::Reopen);
        return Ok(PlaylistPage { detail, membership_fresh: false });
    }
    let PlaylistFetched::Changed(mut result) = fetch_playlist(&app, &state, &client, &id, None, false).await? else {
        return Err("the engine vouched for rows that were never offered".to_owned());
    };
    let guard = state.lock();
    if result.applied
        && library_generation_is_current(&guard, result.generation)
        && guard.playlist_read_is_current(&id, result.playlist_generation)
    {
        drop(guard);
        client.reconcile_cached_rows(&mut result.detail.tracks, result.cache_generation);
        Ok(PlaylistPage { detail: result.detail, membership_fresh: true })
    } else {
        Err(superseded_playlist_error(&guard, &id))
    }
}

#[tauri::command]
pub async fn browse_radio(
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<RadioDetail, String> {
    let session = client.session().await?;
    browse::radio_browse(&session, &id).await
}

/// Optional and strictly on-demand: never called from `browse_playlist` or cached.
#[tauri::command]
pub async fn browse_playlist_recommendations(
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<PlaylistRecommendations, String> {
    let session = client.session().await?;
    browse::playlist_recommendations_browse(&session, &id).await
}

#[tauri::command]
pub async fn browse_track(
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<Track, String> {
    let session = client.session().await?;
    browse::track_browse(&session, &id).await
}

#[tauri::command]
pub async fn browse_album(
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<AlbumDetail, String> {
    let session = client.session().await?;
    browse::album_browse(&session, &id).await
}

#[tauri::command]
pub async fn browse_artist(
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<ArtistDetail, String> {
    let session = client.session().await?;
    browse::artist_browse(&session, &id).await
}

#[tauri::command]
pub async fn browse_artist_songwriter(
    client: State<'_, Arc<EngineHost>>,
    id: String,
    name: String,
) -> Result<Option<SongwriterPlaylist>, String> {
    let session = client.session().await?;
    browse::artist_songwriter_browse(&session, &id, &name).await
}

#[tauri::command]
pub async fn browse_artist_catalogue(
    client: State<'_, Arc<EngineHost>>,
    id: String,
    release_types: Option<Vec<String>>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<ArtistCataloguePage, String> {
    let session = client.session().await?;
    browse::artist_catalogue_browse(
        &session,
        &id,
        release_types.as_deref().unwrap_or_default(),
        offset.unwrap_or(0),
        limit.unwrap_or(4).clamp(1, 7),
        false,
    )
    .await
}

#[tauri::command]
pub async fn browse_liked_songs(
    client: State<'_, Arc<EngineHost>>,
    cursor: Option<String>,
) -> Result<LikedSongsPage, String> {
    let session = client.session().await?;
    browse::liked_songs_browse(&session, cursor.as_deref()).await
}

/// One immutable browse result, owned by the webview that opened the show.
/// Row numbers only have meaning within this resource, never across accounts
/// or reopens. The renderer owns its locale-sensitive ordering, not the rows.
struct OpenShow {
    id: String,
    generation: u64,
    episode_ids: Vec<String>,
    rows: tokio::sync::OnceCell<Vec<EpisodeDetail>>,
    search: std::sync::OnceLock<Vec<(String, String)>>,
}

impl tauri::Resource for OpenShow {}

fn open_show(webview: &tauri::Webview, rid: u32) -> Result<Arc<OpenShow>, String> {
    let page = webview.resources_table().get::<OpenShow>(rid).map_err(|e| e.to_string())?;
    webview.state::<Mutex<AppState>>().lock().check_account_generation(page.generation)?;
    Ok(page)
}

impl OpenShow {
    fn ready(&self) -> Result<&[EpisodeDetail], String> {
        self.rows.get().map(Vec::as_slice).ok_or_else(|| "Episode index is not ready".to_owned())
    }

    fn row(&self, at: usize) -> Result<&EpisodeDetail, String> {
        self.ready()?.get(at).ok_or_else(|| "Episode no longer exists in this show".to_owned())
    }

    fn matching(&self, query: &str) -> Result<Vec<usize>, String> {
        let rows = self.ready()?;
        let index = self.search.get_or_init(|| rows.iter()
            .map(|e| (e.track.name.to_lowercase(), e.description.to_lowercase())).collect());
        Ok(index.iter().enumerate().filter_map(|(i, (name, description))|
            (name.contains(query) || description.contains(query)).then_some(i)).collect())
    }

    fn queue(&self, indices: Vec<usize>, index: usize) -> Result<PlaybackAction, String> {
        if index >= indices.len() { return Err("Episode selection is outside the queue".into()); }
        let queue = indices.into_iter().map(|i| {
            let track = &self.row(i)?.track;
            if track.unavailable { return Err("The selected episode is unavailable".to_owned()); }
            Ok(track.clone())
        }).collect::<Result<_, _>>()?;
        Ok(PlaybackAction::Queue(queue, index, format!("show:{}", self.id), false, false))
    }
}

// Serialize borrowed rows directly rather than cloning their artwork, title
// and descriptions to satisfy the command's owned return lifetime.
fn show_json(value: &impl serde::Serialize) -> Result<tauri::ipc::Response, String> {
    serde_json::to_string(value).map(tauri::ipc::Response::new).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn browse_show(
    webview: tauri::Webview,
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<ShowDetail, String> {
    let generation = library_account_generation(webview.app_handle());
    let session = client.session().await?;
    let header = browse::show_browse(&session, &id).await?;
    webview.state::<Mutex<AppState>>().lock().check_account_generation(generation)?;
    let episode_count = header.episode_ids.len();
    let rid = webview.resources_table().add(OpenShow {
        id,
        generation,
        episode_ids: header.episode_ids,
        rows: Default::default(),
        search: Default::default(),
    });
    Ok(ShowDetail { show: header.show, episode_count, rid })
}

#[tauri::command]
pub async fn show_episode_index(
    webview: tauri::Webview,
    client: State<'_, Arc<EngineHost>>,
    rid: u32,
) -> Result<tauri::ipc::Response, String> {
    let page = open_show(&webview, rid)?;
    let rows = page.rows.get_or_try_init(|| async {
        let mut rows = Vec::with_capacity(page.episode_ids.len());
        let session = client.session().await?;
        for ids in page.episode_ids.chunks(METADATA_BATCH_SIZE * 4) {
            open_show(&webview, rid)?;
            rows.extend(browse::show_episodes(&session, &page.id, ids).await?);
        }
        Ok::<_, String>(rows)
    }).await?;
    open_show(&webview, rid)?;
    use serde::Serializer;
    let mut bytes = Vec::new();
    serde_json::Serializer::new(&mut bytes)
        .collect_seq(rows.iter().map(|e| (&e.track.name, e.published_at, !e.track.unavailable)))
        .map_err(|e| e.to_string())?;
    let json = String::from_utf8(bytes).map_err(|e| e.to_string())?;
    Ok(tauri::ipc::Response::new(json))
}

#[tauri::command]
pub async fn search_show_episodes(webview: tauri::Webview, rid: u32, query: String) -> Result<Vec<usize>, String> {
    open_show(&webview, rid)?.matching(&query)
}

#[tauri::command]
pub async fn show_episode_rows(webview: tauri::Webview, rid: u32, indices: Vec<usize>) -> Result<tauri::ipc::Response, String> {
    let page = open_show(&webview, rid)?;
    #[derive(serde::Serialize)]
    struct Window<'a> { episodes: Vec<&'a EpisodeDetail> }
    let episodes = indices.into_iter().map(|i| page.row(i)).collect::<Result<_, _>>()?;
    show_json(&Window { episodes })
}

#[tauri::command]
pub async fn play_show_episodes(webview: tauri::Webview, router: State<'_, Arc<PlaybackRouter>>, rid: u32, indices: Vec<usize>, index: usize) -> Result<(), String> {
    let action = open_show(&webview, rid)?.queue(indices, index)?;
    router.run(webview.app_handle(), action).await
}

#[tauri::command]
pub async fn close_show(webview: tauri::Webview, rid: u32) -> Result<(), String> {
    webview.resources_table().take::<OpenShow>(rid).map(|_| ()).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn browse_episode(client: State<'_, Arc<EngineHost>>, id: String) -> Result<EpisodeDetail, String> {
    let session = client.session().await?;
    browse::episode_browse(&session, &id).await
}

#[tauri::command]
pub async fn browse_profile(
    client: State<'_, Arc<EngineHost>>,
    state: State<'_, Mutex<AppState>>,
    username: String,
) -> Result<UserProfile, String> {
    if presentation::active() && username == state.lock().me_id {
        return Err(presentation::REFUSAL.to_owned());
    }
    let known_playlists = UserProfile::library_artwork_refs(&state.lock().playlists);
    let session = client.session().await?;
    let mut profile = browse::user_profile_browse(&session, &username, &known_playlists).await?;
    profile.enrich_library_metadata(&state.lock().playlists);
    Ok(profile)
}

/// Hydrates missing covers for up to 32 visible rootlist rows and coalesces disk writes.
#[tauri::command]
pub async fn hydrate_library_covers(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    state: State<'_, Mutex<AppState>>,
    ids: Vec<String>,
) -> Result<Vec<Playlist>, String> {
    if ids.len() > 32 {
        return Err("at most 32 visible playlist covers may be requested at once".to_owned());
    }
    let (generation, references) = {
        let guard = state.lock();
        let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let references: Vec<_> = guard
            .playlists
            .iter()
            .filter(|playlist| wanted.contains(playlist.id.as_str()))
            .cloned()
            .collect();
        (guard.library_generation, references)
    };
    if references.is_empty() {
        return Ok(Vec::new());
    }
    let session = client.session().await?;
    let resolved = browse::playlist_covers_browse(&session, references).await?;
    let (schedule_flush, account_generation, summaries) = {
        let mut guard = state.lock();
        if !library_generation_is_current(&guard, generation) {
            return Ok(Vec::new());
        }
        let by_id: std::collections::HashMap<_, _> = resolved
            .iter()
            .map(|playlist| (playlist.id.as_str(), playlist))
            .collect();
        let mut summaries = Vec::new();
        let mut changed = false;
        for playlist in &mut guard.playlists {
            let Some(metadata) = by_id.get(playlist.id.as_str()) else { continue };
            changed |= playlist.fill_artwork(metadata);
            summaries.push(playlist.clone());
        }
        let schedule_flush = if changed && !guard.cover_hydration_flush_scheduled {
            guard.cover_hydration_flush_scheduled = true;
            true
        } else {
            false
        };
        (schedule_flush, guard.account_generation, summaries)
    };
    if schedule_flush {
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let state = app.state::<Mutex<AppState>>();
            let persistence = state.lock().playlist_persistence.clone();
            let _serialize = persistence.lock().await;
            let flush = {
                let mut guard = state.lock();
                guard.cover_hydration_flush_scheduled = false;
                (guard.account_generation == account_generation)
                    .then(|| (guard.library_dir(), library_list_cache(&guard)))
            };
            if let Some((dir, cache)) = flush {
                let _ = tokio::task::spawn_blocking(move || save_playlist_list_fast(&dir, &cache)).await;
            }
        });
    }
    Ok(summaries)
}

#[tauri::command]
pub async fn browse_track_credits(
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<TrackCredits, String> {
    let session = client.session().await?;
    browse::track_credits_browse(&session, &id).await
}

#[tauri::command]
pub async fn browse_track_lyrics(
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<Option<TrackLyrics>, String> {
    let session = client.session().await?;
    browse::track_lyrics_browse(&session, &id).await
}

#[tauri::command]
pub async fn browse_canvas(
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<Option<Canvas>, String> {
    let session = client.session().await?;
    browse::canvas_browse(&session, &id).await
}

#[tauri::command]
pub async fn enable_account_canvas(client: State<'_, Arc<EngineHost>>) -> Result<bool, String> {
    let session = client.session().await?;
    browse::enable_account_canvas(&session).await
}

// ---------------------------------------------------------------------------
// Follow commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn browse_followed_artists(
    client: State<'_, Arc<EngineHost>>,
) -> Result<Vec<Artist>, String> {
    if let Some(presentation) = presentation::get() {
        return presentation.artists(&client).await;
    }
    let session = client.session().await?;
    follow::followed_artists(&session).await
}

#[tauri::command]
pub async fn browse_saved_shows(
    client: State<'_, Arc<EngineHost>>,
) -> Result<Vec<Show>, String> {
    if presentation::active() {
        return Ok(Vec::new());
    }
    let session = client.session().await?;
    collection::saved_shows(&session).await
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// Playlist edit commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn create_playlist(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    name: String,
) -> Result<Playlist, String> {
    let account_generation = library_account_generation(&app);
    let session = client.session().await?;
    let reference = edits::create_playlist(&session, &name).await?;
    let playlist = commit_library_edit(&app, account_generation, |guard| {
        insert_created_playlist(&mut guard.playlists, reference, now_secs())
    })
    .await?;
    spawn_refresh_library(app);
    Ok(playlist)
}

#[tauri::command]
pub async fn rename_playlist(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    id: String,
    name: String,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    let session = client.session().await?;
    edits::rename_playlist(&session, &id, &name).await?;
    commit_library_edit(&app, account_generation, |guard| {
        guard.record_playlist_rename(&id, &name);
    })
    .await?;
    spawn_refresh_library(app);
    Ok(())
}

#[tauri::command]
pub async fn delete_playlist(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    let session = client.session().await?;
    edits::delete_playlist(&session, &id).await?;
    forget_library_playlists(&app, account_generation, |tree| {
        remove_tree_playlist(tree, &id);
        vec![id.clone()]
    })
    .await?;
    spawn_refresh_library(app);
    Ok(())
}

/// Drops removed playlists from every local store and disk under the persistence fence.
async fn forget_library_playlists(
    app: &AppHandle,
    account_generation: u64,
    edit_tree: impl FnOnce(&mut Vec<LibraryNodeDetail>) -> Vec<String>,
) -> Result<(), String> {
    let state = app.state::<Mutex<AppState>>();
    wait_account_disk_load(&state).await;
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, list_cache, removed_tracks, membership) = {
        let mut guard = state.lock();
        guard.check_account_generation(account_generation)?;
        guard.library_generation = guard.library_generation.wrapping_add(1);
        let ids = edit_tree(&mut guard.playlist_tree);
        let gone: HashSet<&str> = ids.iter().map(String::as_str).collect();
        guard.playlists.retain(|playlist| !gone.contains(playlist.id.as_str()));
        if guard.active_tracks.as_ref().is_some_and(|entry| gone.contains(entry.id.as_str())) {
            guard.active_tracks = None;
        }
        let mut removed_track_ids = Vec::new();
        for id in &ids {
            if remove_from_tracks_index(&mut guard.tracks_index, id) {
                removed_track_ids.push(id.clone());
            }
        }
        let removed_tracks = (!removed_track_ids.is_empty())
            .then(|| (removed_track_ids, guard.tracks_index.clone()));
        let mut removed = false;
        for id in &ids {
            removed |= remove_membership(&mut guard.memberships, id);
        }
        let membership = removed.then(|| guard.memberships.clone());
        (
            guard.library_dir(),
            library_list_cache(&guard),
            removed_tracks,
            membership,
        )
    };
    let _ = tokio::task::spawn_blocking(move || {
        save_playlist_list(&dir, &list_cache);
        if let Some((removed_ids, index)) = removed_tracks {
            remove_playlist_tracks_files(&dir, &removed_ids, &index);
        }
        if let Some(entries) = membership {
            save_membership(&dir, &entries);
        }
    })
    .await;
    Ok(())
}

fn library_list_cache(state: &AppState) -> PlaylistListCache {
    PlaylistListCache {
        version: 1,
        fetched_at: state.playlists_fetched_at,
        me_id: state.me_id.clone(),
        playlists: state.playlists.clone(),
        playlist_tree: state.playlist_tree.clone(),
    }
}

async fn run_playlist_edit(
    app: &AppHandle,
    id: String,
    edit: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let account_generation = library_account_generation(app);
    edit.await?;
    let state = app.state::<Mutex<AppState>>();
    wait_account_disk_load(&state).await;
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, remove) = {
        let mut guard = state.lock();
        guard.check_account_generation(account_generation)?;
        let changed = guard.record_playlist_edit(&id);
        (guard.library_dir(), changed.then(|| (id.clone(), guard.tracks_index.clone())))
    };
    if let Some((removed_id, index)) = remove {
        let _ = tokio::task::spawn_blocking(move || {
            remove_playlist_tracks_files(&dir, &[removed_id], &index);
        })
        .await;
    }
    spawn_refresh_playlist(app.clone(), id, RefreshCause::Edit);
    Ok(())
}

fn library_account_generation(app: &AppHandle) -> u64 {
    app.state::<Mutex<AppState>>().lock().account_generation
}

/// Applies a landed library edit to memory and disk under the persistence fence.
async fn commit_library_edit<R>(
    app: &AppHandle,
    account_generation: u64,
    edit: impl FnOnce(&mut AppState) -> R,
) -> Result<R, String> {
    let state = app.state::<Mutex<AppState>>();
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, cache, result) = {
        let mut guard = state.lock();
        guard.check_account_generation(account_generation)?;
        guard.library_generation = guard.library_generation.wrapping_add(1);
        let result = edit(&mut guard);
        (guard.library_dir(), library_list_cache(&guard), result)
    };
    let _ = tokio::task::spawn_blocking(move || save_playlist_list(&dir, &cache)).await;
    Ok(result)
}

#[tauri::command]
pub async fn follow_playlist(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    playlist: Playlist,
) -> Result<Playlist, String> {
    let account_generation = library_account_generation(&app);
    let session = client.session().await?;
    edits::follow_playlist(&session, &playlist.id).await?;
    let row = commit_library_edit(&app, account_generation, |guard| {
        insert_created_playlist(&mut guard.playlists, playlist, now_secs())
    })
    .await?;
    spawn_refresh_library(app);
    Ok(row)
}

#[tauri::command]
pub async fn create_folder(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    name: String,
    parent: Option<String>,
) -> Result<LibraryNodeDetail, String> {
    let account_generation = library_account_generation(&app);
    let name = name.trim().to_owned();
    let session = client.session().await?;
    let id = edits::create_folder(&session, &name, parent.as_deref()).await?;
    let folder = LibraryNodeDetail::Folder {
        id,
        name,
        children: Vec::new(),
        last_activity: Some(now_secs()),
    };
    commit_library_edit(&app, account_generation, |guard| {
        LibraryNodeDetail::insert_first(&mut guard.playlist_tree, parent.as_deref(), folder.clone());
    })
    .await?;
    spawn_refresh_library(app);
    Ok(folder)
}

#[tauri::command]
pub async fn rename_folder(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    id: String,
    name: String,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    let name = name.trim().to_owned();
    let session = client.session().await?;
    edits::rename_folder(&session, &id, &name).await?;
    commit_library_edit(&app, account_generation, |guard| {
        if let Some(LibraryNodeDetail::Folder { name: current, .. }) =
            LibraryNodeDetail::folder_mut(&mut guard.playlist_tree, &id)
        {
            *current = name;
        }
    })
    .await?;
    spawn_refresh_library(app);
    Ok(())
}

#[tauri::command]
pub async fn delete_folder(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    id: String,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    let session = client.session().await?;
    edits::delete_folder(&session, &id).await?;
    forget_library_playlists(&app, account_generation, |tree| {
        let mut inside = Vec::new();
        if let Some(folder) = LibraryNodeDetail::take(tree, &LibraryItem::Folder { id }) {
            folder.playlist_ids(&mut inside);
        }
        inside
    })
    .await?;
    spawn_refresh_library(app);
    Ok(())
}

#[tauri::command]
pub async fn move_library_item(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    item: LibraryItem,
    folder: Option<String>,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    let session = client.session().await?;
    edits::move_library_item(&session, &item, folder.as_deref()).await?;
    commit_library_edit(&app, account_generation, |guard| {
        LibraryNodeDetail::move_to(&mut guard.playlist_tree, &item, folder.as_deref());
    })
    .await?;
    spawn_refresh_library(app);
    Ok(())
}

#[tauri::command]
pub async fn add_playlist_tracks(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    id: String,
    uris: Vec<String>,
) -> Result<(), String> {
    run_playlist_edit(&app, id.clone(), async {
        let session = client.session().await?;
        edits::add_tracks(&session, &id, &uris).await
    })
    .await
}

#[tauri::command]
pub async fn remove_playlist_tracks(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    id: String,
    uris: Vec<String>,
    expected_snapshot_id: Option<String>,
) -> Result<(), String> {
    run_playlist_edit(&app, id.clone(), async {
        let session = client.session().await?;
        edits::remove_tracks(&session, &id, &uris, expected_snapshot_id.as_deref()).await
    })
    .await
}

#[tauri::command]
pub async fn reorder_playlist_tracks(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    id: String,
    from: usize,
    to: usize,
    row_count: usize,
) -> Result<(), String> {
    run_playlist_edit(&app, id.clone(), async {
        let session = client.session().await?;
        edits::reorder_tracks(&session, &id, from, to, row_count).await
    })
    .await
}

// ---------------------------------------------------------------------------
// Session commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn login(client: State<'_, Arc<EngineHost>>) -> Result<(), String> {
    client.login().await
}

#[tauri::command]
pub async fn set_normalisation(
    client: State<'_, Arc<EngineHost>>,
    soloist: State<'_, Arc<SoloistManager>>,
    enabled: bool,
) -> Result<AppSettings, String> {
    let settings = soloist_quality::change(&client, &soloist, move |settings| settings.normalisation = enabled).await?;
    client.set_normalisation(enabled).await?;
    Ok(settings)
}

#[tauri::command]
pub async fn set_soloist_quality(
    client: State<'_, Arc<EngineHost>>,
    soloist: State<'_, Arc<SoloistManager>>,
    quality: SoloistQuality,
) -> Result<AppSettings, String> {
    soloist_quality::change(&client, &soloist, move |settings| settings.soloist_quality = quality).await
}

#[tauri::command]
pub async fn set_freshness_shuffle(
    client: State<'_, Arc<EngineHost>>,
    enabled: bool,
) -> Result<AppSettings, String> {
    let settings = update_app_settings_async(move |settings| settings.freshness_shuffle = enabled).await?;
    client.set_freshness_shuffle(enabled).await?;
    Ok(settings)
}

fn current_builtin_volume(state: &Mutex<AppState>, client: &EngineHost) -> u8 {
    client
        .current_state()
        .map(|s| s.volume)
        .unwrap_or_else(|| state.lock().playback.volume)
        .min(100)
}

async fn ensure_active_audio_endpoint(
    state: &Mutex<AppState>,
    selected: Option<String>,
) -> Option<String> {
    if let Some(existing) = state.lock().active_audio_endpoint.clone() {
        return Some(existing);
    }
    let resolved = tokio::task::spawn_blocking(move || {
        renderer_engine::resolve_active_output_key(selected.as_deref())
    })
    .await
    .ok()
    .flatten();
    if let Some(ref endpoint) = resolved {
        let mut guard = state.lock();
        if guard.active_audio_endpoint.is_none() {
            guard.active_audio_endpoint = Some(endpoint.clone());
        }
    }
    resolved
}

fn schedule_device_volume_flush(app: &AppHandle) {
    {
        let managed = app.state::<Mutex<AppState>>();
        let mut guard = managed.lock();
        if guard.device_volume_flush_scheduled {
            return;
        }
        guard.device_volume_flush_scheduled = true;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        app.state::<Mutex<AppState>>()
            .lock()
            .device_volume_flush_scheduled = false;
        let result = tokio::task::spawn_blocking(flush_app_settings)
            .await
            .map_err(|error| error.to_string())
            .and_then(|res| res);
        if let Err(error) = result {
            log::warn(&format!("could not persist per-device volume settings: {error}"));
        }
    });
}

#[tauri::command]
pub async fn list_audio_output_devices() -> Result<Vec<AudioOutputDevice>, String> {
    tokio::task::spawn_blocking(renderer_engine::list_audio_output_devices)
        .await
        .map_err(|error| format!("could not list audio output devices: {error}"))?
}

#[tauri::command]
pub async fn set_audio_output_device(
    state: State<'_, Mutex<AppState>>,
    client: State<'_, Arc<EngineHost>>,
    router: State<'_, Arc<PlaybackRouter>>,
    device: Option<String>,
) -> Result<AppSettings, String> {
    let normalized = normalize_output_device(device);
    let previous_selected = load_app_settings().audio_output_device;
    let outgoing = ensure_active_audio_endpoint(&state, previous_selected).await;
    let incoming = tokio::task::spawn_blocking({
        let normalized = normalized.clone();
        move || renderer_engine::resolve_active_output_key(normalized.as_deref())
    })
    .await
    .ok()
    .flatten();

    let builtin_active = !router.owns_playback();
    let current_vol = current_builtin_volume(&state, &client);
    let target_volume = Arc::new(Mutex::new(None::<u8>));
    let target_volume_slot = Arc::clone(&target_volume);
    let normalized_for_settings = normalized.clone();
    let incoming_for_settings = incoming.clone();
    let settings = update_app_settings_async(move |settings| {
        settings.audio_output_device = normalized_for_settings;
        if builtin_active {
            let (_, target) = apply_device_volume_switch(
                settings.remember_device_volume,
                &mut settings.device_volumes,
                outgoing.as_deref(),
                incoming_for_settings.as_deref(),
                current_vol,
            );
            *target_volume_slot.lock() = target;
        }
    })
    .await?;

    state.lock().active_audio_endpoint = incoming;
    let remembered_volume = *target_volume.lock();
    // Lower volume BEFORE opening the incoming device (e.g. Speakers 80% -> Headphones 25%)
    // so the new device never briefly blasts at the old level; raise volume AFTER switching
    // so the outgoing quieter device never spikes before closing.
    let lower_before_switch = builtin_active
        && remembered_volume.is_some_and(|percent| percent < current_vol);
    if lower_before_switch {
        if let Some(percent) = remembered_volume {
            if let Err(error) = client.set_volume(percent).await {
                log::warn(&format!("could not apply remembered device volume: {error}"));
            }
        }
    }
    client.set_output_device(normalized).await?;
    if builtin_active && !lower_before_switch {
        if let Some(percent) = remembered_volume {
            if let Err(error) = client.set_volume(percent).await {
                log::warn(&format!("could not apply remembered device volume: {error}"));
            }
        }
    }
    Ok(settings)
}

#[tauri::command]
pub async fn set_remember_device_volume(
    state: State<'_, Mutex<AppState>>,
    client: State<'_, Arc<EngineHost>>,
    router: State<'_, Arc<PlaybackRouter>>,
    enabled: bool,
) -> Result<AppSettings, String> {
    let seed = if enabled && !router.owns_playback() {
        let selected = load_app_settings().audio_output_device;
        let endpoint = ensure_active_audio_endpoint(&state, selected).await;
        endpoint.map(|ep| (ep, current_builtin_volume(&state, &client)))
    } else {
        None
    };
    update_app_settings_async(move |settings| {
        settings.remember_device_volume = enabled;
        if let Some((endpoint, volume)) = seed {
            record_device_volume(true, &mut settings.device_volumes, Some(&endpoint), volume);
        }
    })
    .await
}

#[derive(serde::Serialize)]
pub struct ListeningPreferenceUpdate {
    settings: AppSettings,
    apply_error: Option<String>,
}

#[tauri::command]
pub async fn set_spotify_listening_enabled(
    client: State<'_, Arc<EngineHost>>,
    enabled: bool,
) -> Result<ListeningPreferenceUpdate, String> {
    let settings = update_app_settings_async(move |settings| settings.spotify_listening_enabled = enabled).await?;
    let apply_error = client.set_spotify_listening_enabled(enabled).await.err().map(|error| {
        format!("Preference saved, but the running player's state could not be confirmed. Restart Spotifine before relying on this change: {error}")
    });
    Ok(ListeningPreferenceUpdate { settings, apply_error })
}

#[tauri::command]
pub async fn logout(
    app: AppHandle,
    client: State<'_, Arc<EngineHost>>,
    personal: State<'_, Arc<PersonalApi>>,
) -> Result<(), String> {
    app.state::<Arc<PlaybackRouter>>().disconnect(&app).await;
    personal.disconnect(&app).await?;
    client.logout().await?;
    select_library_account(&app, "").await;
    Ok(())
}

#[tauri::command]
pub async fn personal_api_status(app: AppHandle, personal: State<'_, Arc<PersonalApi>>) -> Result<PersonalStatus, String> {
    personal.status(&app).await
}

#[tauri::command]
pub async fn personal_api_configure(
    app: AppHandle,
    personal: State<'_, Arc<PersonalApi>>,
    client_id: String,
) -> Result<PersonalStatus, String> {
    app.state::<Arc<PlaybackRouter>>().disconnect(&app).await;
    personal.configure(&app, client_id).await
}

#[tauri::command]
pub async fn personal_api_authorize(
    app: AppHandle,
    personal: State<'_, Arc<PersonalApi>>,
    enable_devices: bool,
) -> Result<PersonalAuthorization, String> {
    personal.authorize(app, enable_devices).await
}

#[tauri::command]
pub async fn personal_api_disconnect(app: AppHandle, personal: State<'_, Arc<PersonalApi>>, router: State<'_, Arc<PlaybackRouter>>) -> Result<PersonalStatus, String> {
    router.disconnect(&app).await;
    personal.disconnect(&app).await
}

#[tauri::command]
pub async fn personal_api_contains(
    app: AppHandle,
    personal: State<'_, Arc<PersonalApi>>,
    uris: Vec<String>,
) -> Result<Vec<bool>, String> {
    personal.contains(&app, uris).await
}

#[tauri::command]
pub async fn personal_api_set_saved(
    app: AppHandle,
    personal: State<'_, Arc<PersonalApi>>,
    state: State<'_, Mutex<AppState>>,
    uris: Vec<String>,
    saved: bool,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    personal.set_saved(&app, uris.clone(), saved).await?;
    // Ensure startup membership loading has finished before applying the edit.
    wait_account_disk_load(&state).await;
    // The write landed. The membership index answers "is this in Liked
    // Songs" everywhere, so it takes the change now rather than at the next
    // reconcile pass, and the UI hears about it through the one event every
    // other index change uses (which also drops the cached Liked Songs page).
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let written = {
        let mut guard = state.lock();
        guard.check_account_generation(account_generation)?;
        guard.record_liked_write(&uris, saved)
            .then(|| (guard.library_dir(), guard.memberships.clone()))
    };
    if let Some((dir, entries)) = written {
        let _ = tokio::task::spawn_blocking(move || save_membership(&dir, &entries)).await;
        let _ = app.emit("memberships_changed", json!({"saved_tracks": true, "uris": uris, "saved": saved}));
    }
    Ok(())
}

#[tauri::command]
pub async fn personal_api_devices(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
) -> Result<DeviceDiscovery, String> {
    router.devices(&app).await
}

#[tauri::command]
pub async fn select_output(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    device_id: Option<String>,
) -> Result<(), String> {
    router.select(&app, device_id).await
}

// ---------------------------------------------------------------------------
// State + covers
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn get_state(
    state: State<'_, Mutex<AppState>>,
    client: State<'_, Arc<EngineHost>>,
    router: State<'_, Arc<PlaybackRouter>>,
) -> Result<AppStateSnapshot, String> {
    let wait_preview = {
        let guard = state.lock();
        guard.library_visible()
            && guard.playback.auth_state == "authenticating"
            && guard.playback.queue.is_empty()
    };
    if wait_preview {
        client.wait_for_startup_restore().await;
    }
    let guard = state.lock();
    let library_visible = guard.library_visible();
    let mut playback = router
        .snapshot()
        .filter(|remote| {
            remote.username == guard.playback.username
                && !matches!(guard.playback.auth_state.as_str(), "logged_out" | "needs_login")
        })
        .unwrap_or_else(|| guard.playback.clone());
    if library_visible {
        client.apply_startup_playback_preview(&mut playback);
    }
    Ok(AppStateSnapshot {
        playback,
        playlists: if library_visible { guard.playlists.clone() } else { Vec::new() },
        playlist_tree: if library_visible { guard.playlist_tree.clone() } else { Vec::new() },
        settings: load_app_settings(),
        library_fresh: library_visible && guard.library_fresh,
        me_id: if library_visible { guard.me_id.clone() } else { String::new() },
    })
}

#[tauri::command]
pub fn get_presentation() -> Option<String> {
    presentation::get().map(|presentation| presentation.name.clone())
}

async fn stamp_playlist(state: &Mutex<AppState>, id: &str, played: bool) -> Result<(), String> {
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, cache) = {
        let mut guard = state.lock();
        let now = now_secs();
        let updated = if played {
            touch_playlist_played(&mut guard.playlists, id, now)
        } else {
            stamp_playlist_activity(&mut guard.playlists, id, now)
        };
        if !updated {
            return Ok(());
        }
        (guard.library_dir(), library_list_cache(&guard))
    };
    let _ = tokio::task::spawn_blocking(move || save_playlist_list(&dir, &cache)).await;
    Ok(())
}

#[tauri::command]
pub async fn touch_playlist(state: State<'_, Mutex<AppState>>, id: String) -> Result<(), String> {
    stamp_playlist(&state, &id, true).await
}

#[tauri::command]
pub async fn touch_playlist_activity(
    state: State<'_, Mutex<AppState>>,
    id: String,
) -> Result<(), String> {
    stamp_playlist(&state, &id, false).await
}

/// Which of the user's own containers hold `uri` — the data behind the
/// player bar's saved mark. Pure in-memory lookup: the index is maintained
/// by [`fetch_playlist`] and the reconciliation chain, so a track change
/// costs one IPC round trip and no network. Liked Songs leads the list;
/// playlists follow in current library order with names resolved live from
/// that library, so a rename is reflected without touching the index.
#[tauri::command]
pub async fn get_track_playlists(
    state: State<'_, Mutex<AppState>>,
    uri: String,
) -> Result<Vec<TrackPlaylistRef>, String> {
    let uri = uri.trim();
    if uri.is_empty() {
        return Ok(Vec::new());
    }
    wait_account_disk_load(&state).await;
    let guard = state.lock();
    let mut refs = Vec::new();
    let containing: HashSet<&str> = guard.memberships.iter()
        .filter(|entry| entry.contains(uri)).map(|entry| entry.id.as_str()).collect();
    if containing.contains(LIKED_MEMBERSHIP_ID) {
        refs.push(TrackPlaylistRef {
            id: LIKED_MEMBERSHIP_ID.to_owned(),
            name: "Liked Songs".to_owned(),
        });
    }
    for playlist in &guard.playlists {
        if containing.contains(playlist.id.as_str()) {
            refs.push(TrackPlaylistRef {
                id: playlist.id.clone(),
                name: playlist.name.clone(),
            });
        }
    }
    Ok(refs)
}

/// Ensures the OS registration reflects `enabled`, returning the prior
/// registration state so a later disk-write failure can be rolled back.
fn set_autostart_registration(app: &AppHandle, enabled: bool) -> Result<bool, String> {
    let was_enabled = crate::autostart::is_enabled(app)
        .map_err(|error| format!("could not read launch-at-login registration: {error}"))?;
    if was_enabled == enabled {
        return Ok(was_enabled);
    }

    crate::autostart::set_enabled(app, enabled).map_err(|error| {
        let action = if enabled { "enable" } else { "disable" };
        format!("could not {action} launch at login: {error}")
    })?;
    Ok(was_enabled)
}

fn restore_autostart_registration(app: &AppHandle, enabled: bool) -> Result<(), String> {
    crate::autostart::set_enabled(app, enabled).map_err(|error| {
        let action = if enabled {
            "restore enabled"
        } else {
            "restore disabled"
        };
        format!("could not {action} launch-at-login registration: {error}")
    })
}

#[tauri::command]
pub async fn set_audio_cache_limit(
    soloist: State<'_, Arc<SoloistManager>>,
    mb: u64,
) -> Result<AppSettings, String> {
    if !matches!(mb, 0 | 1024 | 2048 | 4096 | 8192) {
        return Err("audio cache limit must be 1, 2, 4, or 8 GiB, or unlimited".to_owned());
    }
    let settings = update_app_settings_async(move |settings| settings.audio_cache_limit_mb = mb).await?;
    soloist.set_cache_limit_mb(mb);
    Ok(settings)
}

// ---------------------------------------------------------------------------
// Spotify Soloist backend commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn soloist_status(
    soloist: State<'_, Arc<SoloistManager>>,
) -> Result<SoloistStatus, String> {
    Ok(soloist.status())
}

#[derive(serde::Serialize)]
pub struct BackendUpdate {
    settings: AppSettings,
    soloist: SoloistStatus,
}

#[tauri::command]
pub async fn set_playback_backend(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    backend: String,
) -> Result<BackendUpdate, String> {
    let normalized = match backend.trim() {
        "builtin" => "builtin",
        "soloist" => "soloist",
        _ => return Err("Playback engine must be 'builtin' or 'soloist'.".to_owned()),
    };
    let use_soloist = normalized == "soloist";
    if use_soloist && crate::soloist::platform_build().is_none() {
        return Err("Spotify Soloist has no official build for this platform.".to_owned());
    }
    let backend_owned = normalized.to_owned();
    let router = router.inner().clone();
    // Keep ownership of the transition through persistence and daemon setup
    // even if the IPC caller disappears while the settings write is running.
    tauri::async_runtime::spawn(async move {
        let (settings, soloist) = router.set_soloist_backend(
            &app,
            use_soloist,
            update_app_settings_async(move |s| s.playback_backend = backend_owned),
        ).await?;
        Ok(BackendUpdate { settings, soloist })
    })
    .await
    .map_err(|error| format!("could not switch playback engine: {error}"))?
}

#[tauri::command]
pub async fn soloist_set_api_key(
    soloist: State<'_, Arc<SoloistManager>>,
    key: String,
) -> Result<SoloistStatus, String> {
    soloist.inner().set_api_key(key).await
}

#[tauri::command]
pub async fn soloist_clear_api_key(
    soloist: State<'_, Arc<SoloistManager>>,
) -> Result<SoloistStatus, String> {
    soloist.inner().clear_api_key().await
}

#[tauri::command]
pub async fn soloist_install_or_update(
    soloist: State<'_, Arc<SoloistManager>>,
) -> Result<SoloistUpdateOutcome, String> {
    soloist.inner().install_or_update().await
}

#[tauri::command]
pub async fn soloist_reset_session(
    soloist: State<'_, Arc<SoloistManager>>,
) -> Result<SoloistStatus, String> {
    soloist.inner().reset_session().await
}

/// Updates the OS registration before persisting the preference. If writing
/// the preference fails, restore the registration to its previous state.
#[tauri::command]
pub async fn set_launch_at_login(app: AppHandle, enabled: bool) -> Result<AppSettings, String> {
    tokio::task::spawn_blocking(move || {
        let was_enabled = set_autostart_registration(&app, enabled)?;

        let updated = update_app_settings(|settings| settings.launch_at_login = enabled);
        if let Err(error) = updated.as_ref() {
            if was_enabled != enabled {
                if let Err(rollback_error) = restore_autostart_registration(&app, was_enabled) {
                    return Err(format!(
                        "{error}; could not roll back launch-at-login registration: {rollback_error}"
                    ));
                }
            }
            return Err(error.clone());
        }
        updated
    })
    .await
    .map_err(|error| format!("could not update launch-at-login setting: {error}"))?
}

#[tauri::command]
pub async fn set_start_minimized(enabled: bool) -> Result<AppSettings, String> {
    update_app_settings_async(move |settings| settings.start_minimized = enabled).await
}

#[tauri::command]
pub async fn set_minimize_to_tray(app: AppHandle, enabled: bool) -> Result<AppSettings, String> {
    #[cfg(windows)]
    {
        crate::tray::set_enabled(&app, enabled).await
    }
    #[cfg(not(windows))]
    {
        let _ = (app, enabled);
        Err("Minimize to tray is only available on Windows.".into())
    }
}

#[tauri::command]
pub async fn set_animated_canvas(enabled: bool) -> Result<AppSettings, String> {
    update_app_settings_async(move |settings| settings.animated_canvas = enabled).await
}

/// Spotify devices on or off, locally: the grant stays. Saved first, so a
/// failed write changes nothing; then the router follows, and off brings
/// playback on a device back here, paused, before it goes quiet.
#[tauri::command]
pub async fn set_devices_enabled(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    enabled: bool,
) -> Result<AppSettings, String> {
    let settings = update_app_settings_async(move |settings| settings.devices_enabled = enabled).await?;
    router.set_devices_enabled(&app, enabled).await;
    Ok(settings)
}

/// File count and total bytes of the audio and cover caches, memoized for [`CACHE_STATS_TTL_SECS`].
#[tauri::command]
pub async fn get_cache_stats(state: State<'_, Mutex<AppState>>) -> Result<CacheStats, String> {
    measure_caches(&state, scan_caches).await
}

async fn scan_caches() -> Result<CacheStats, String> {
    tauri::async_runtime::spawn_blocking(compute_cache_stats)
        .await
        .map_err(|error| format!("could not measure the caches: {error}"))
}

async fn measure_caches<F, Fut>(state: &Mutex<AppState>, mut scan: F) -> Result<CacheStats, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<CacheStats, String>>,
{
    let lock = state.lock().cache_stats.lock();
    let mut memo = lock.lock().await;
    if let Some((at, stats)) = *memo {
        if now_secs() - at < CACHE_STATS_TTL_SECS {
            return Ok(stats);
        }
    }
    let stats = scan().await?;
    *memo = Some((now_secs(), stats));
    Ok(stats)
}

async fn clear_and_measure_caches<F, S, Fut>(
    state: &Mutex<AppState>,
    clear: F,
    mut scan: S,
) -> Result<CacheStats, String>
where
    F: Future<Output = Result<(), String>>,
    S: FnMut() -> Fut,
    Fut: Future<Output = Result<CacheStats, String>>,
{
    let lock = state.lock().cache_stats.lock();
    let mut memo = lock.lock().await;
    *memo = None;
    clear.await?;
    let stats = scan().await?;
    *memo = Some((now_secs(), stats));
    Ok(stats)
}

#[tauri::command]
pub async fn clear_cache(
    app: AppHandle,
    kind: String,
    client: State<'_, Arc<EngineHost>>,
) -> Result<CacheStats, String> {
    if !matches!(kind.as_str(), "audio" | "covers") {
        return Err("cache kind must be 'audio' or 'covers'".to_owned());
    }
    let client = client.inner().clone();
    // Owned task survives IPC waiter cancellation so the cache mutex is held until deletion finishes.
    tauri::async_runtime::spawn(async move {
        let state = app.state::<Mutex<AppState>>();
        let soloist = app.try_state::<Arc<SoloistManager>>().map(|s| s.inner().clone());
        clear_and_measure_caches(
            &state,
            async move {
                match kind.as_str() {
                    "audio" => {
                        client.clear_audio_cache().await?;
                        let clear = async {
                            tauri::async_runtime::spawn_blocking(move || {
                                for dir in [
                                    crate::app::soloist_dir().join("cache"),
                                    crate::app::soloist_dir().join("data").join("cache").join("Storage"),
                                ] {
                                    if dir.exists() {
                                        clear_cache_directory(&dir, &[])?;
                                    }
                                }
                                Ok(())
                            })
                            .await
                            .map_err(|error| format!("could not clear Soloist cache: {error}"))?
                        };
                        if let Some(soloist) = soloist {
                            soloist.with_cache_stopped(clear).await
                        } else {
                            clear.await
                        }
                    }
                    _ => {
                        let root = data_dir().join("covers");
                        let result = tauri::async_runtime::spawn_blocking(move || {
                            clear_cache_directory(&root, &[])
                        })
                        .await
                        .map_err(|error| format!("could not clear the covers cache: {error}"))?;
                        crate::covers::clear_memory_cache();
                        crate::covers::reset_cache_size_estimate(result.is_ok());
                        result
                    }
                }
            },
            scan_caches,
        )
        .await
    })
    .await
    .map_err(|error| format!("could not complete cache clearing: {error}"))?
}

// ---------------------------------------------------------------------------
// Background tasks
// ---------------------------------------------------------------------------

fn patch_cache_marks(rows: &mut Arc<[Track]>, ids: &HashSet<&str>, cached: bool) {
    if rows.iter().any(|track| track.cached != cached && ids.contains(track.id.as_str())) {
        for track in Arc::make_mut(rows) {
            if ids.contains(track.id.as_str()) {
                track.cached = cached;
            }
        }
    }
}

fn apply_active_track_cache_marks(snapshot: &mut AppState, ids: &[String], cached: bool) {
    if ids.is_empty() {
        return;
    }
    let Some(entry) = snapshot.active_tracks.as_mut() else {
        return;
    };
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    patch_cache_marks(&mut entry.tracks, &ids, cached);
}

fn apply_cache_marks(snapshot: &mut AppState, ids: &[String], cached: bool) {
    if ids.is_empty() {
        return;
    }
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    patch_cache_marks(&mut snapshot.playback.queue, &ids, cached);
    if let Some(entry) = snapshot.active_tracks.as_mut() {
        patch_cache_marks(&mut entry.tracks, &ids, cached);
    }
}

fn reset_cache_marks(snapshot: &mut AppState) {
    snapshot.playback.cached_ids = None;
    snapshot.playback.uncached_ids = None;
    unmark_cached_rows(&mut snapshot.playback.queue);
    if let Some(entry) = snapshot.active_tracks.as_mut() {
        unmark_cached_rows(&mut entry.tracks);
    }
}

fn apply_position_heartbeat(snapshot: &mut AppState, heartbeat: PositionHeartbeat) {
    snapshot.playback.position_ms = heartbeat.position_ms;
    snapshot.playback.duration_ms = heartbeat.duration_ms;
}

fn apply_volume_line(snapshot: &mut AppState, volume: u8) {
    snapshot.playback.volume = volume;
}

fn volume_state_payload(volume: u8) -> Value {
    json!({ "volume": volume })
}

/// Lifecycle hooks dispatched off `consume_states` onto one serialized worker
/// so keyring/network awaits never stall engine state forwarding.
enum LifecycleHook {
    SessionChanged {
        disconnect_router: bool,
        username: String,
    },
    PauseLocalWhileRemote,
    AudioOutputSwitched {
        outgoing: Option<String>,
        incoming: Option<String>,
    },
}

/// Consumes in-process engine state events, mirrors them into `AppState`, and
/// emits `state`/`position`/`session` events to the frontend.
pub async fn consume_states(app: AppHandle, mut lines: tokio::sync::broadcast::Receiver<StateLine>) {
    let client = app.state::<Arc<EngineHost>>().inner().clone();
    let (lifecycle_tx, mut lifecycle_rx) = tokio::sync::mpsc::unbounded_channel::<LifecycleHook>();
    {
        let app = app.clone();
        let client = client.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(hook) = lifecycle_rx.recv().await {
                match hook {
                    LifecycleHook::SessionChanged {
                        disconnect_router,
                        username,
                    } => {
                        if disconnect_router {
                            app.state::<Arc<PlaybackRouter>>().disconnect(&app).await;
                        }
                        app.state::<Arc<PersonalApi>>()
                            .account_changed(&app, &username)
                            .await;
                    }
                    LifecycleHook::PauseLocalWhileRemote => {
                        if app.state::<Arc<PlaybackRouter>>().owns_playback() {
                            if let Err(error) = client.pause().await {
                                app.state::<Arc<PlaybackRouter>>().report_error(&app, &error);
                            }
                        }
                    }
                    LifecycleHook::AudioOutputSwitched { outgoing, incoming } => {
                        if !app.state::<Arc<PlaybackRouter>>().owns_playback()
                            && !presentation::active()
                        {
                            let current_vol = current_builtin_volume(
                                &app.state::<Mutex<AppState>>(),
                                &client,
                            );
                            let mut target_volume = None;
                            let changed = update_app_settings_deferred(|settings| {
                                let (changed, target) = apply_device_volume_switch(
                                    settings.remember_device_volume,
                                    &mut settings.device_volumes,
                                    outgoing.as_deref(),
                                    incoming.as_deref(),
                                    current_vol,
                                );
                                target_volume = target;
                                changed
                            });
                            if changed {
                                schedule_device_volume_flush(&app);
                            }
                            if let Some(percent) = target_volume {
                                if let Err(error) = client.set_volume(percent).await {
                                    log::warn(&format!(
                                        "could not apply remembered device volume: {error}"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    let mut previous_identity: Option<(String, String)> = None;
    let mut last_error = String::new();
    let mut restore_error: Option<(String, String)> = None;
    let mut published_queue: Option<u64> = None;
    let mut published_order: Option<u64> = None;
    let mut last_remote_generation = app.state::<Arc<PlaybackRouter>>().remote_generation();
    let mut library_refresh_during_restore = false;

    loop {
        let mut state = match lines.recv().await {
            Ok(StateLine::State(mut state)) => {
                app.state::<Mutex<AppState>>().lock().present_account(&mut state);
                state
            }
            Ok(StateLine::CacheMarksReset) => {
                reset_cache_marks(&mut app.state::<Mutex<AppState>>().lock());
                app.state::<Arc<PlaybackRouter>>().apply_cache_marks(true, &[], &[]);
                let _ = app.emit("state", json!({"cache_marks_reset": true}));
                continue;
            }
            Ok(StateLine::UncachedIds(ids)) => {
                apply_cache_marks(&mut app.state::<Mutex<AppState>>().lock(), &ids, false);
                app.state::<Arc<PlaybackRouter>>().apply_cache_marks(false, &ids, &[]);
                let _ = app.emit("state", json!({"uncached_ids": ids}));
                continue;
            }
            Ok(StateLine::CachedIds(ids)) => {
                apply_cache_marks(&mut app.state::<Mutex<AppState>>().lock(), &ids, true);
                app.state::<Arc<PlaybackRouter>>().apply_cache_marks(false, &[], &ids);
                let _ = app.emit("state", json!({"cached_ids": ids}));
                continue;
            }
            Ok(StateLine::Position(heartbeat)) => {
                if client.restore_is_pending() {
                    continue;
                }
                if !app.state::<Arc<PlaybackRouter>>().owns_playback() {
                    let managed = app.state::<Mutex<AppState>>();
                    if forward_position_heartbeat(&mut managed.lock(), heartbeat, std::time::Instant::now()) {
                        let _ = app.emit("position", heartbeat.position_ms);
                    }
                    media_keys::update_position(heartbeat.position_ms);
                } else {
                    apply_position_heartbeat(&mut app.state::<Mutex<AppState>>().lock(), heartbeat);
                }
                continue;
            }
            Ok(StateLine::Volume(volume)) => {
                if client.restore_is_pending() {
                    continue;
                }
                apply_volume_line(&mut app.state::<Mutex<AppState>>().lock(), volume);
                if !app.state::<Arc<PlaybackRouter>>().owns_playback() {
                    let _ = app.emit("state", volume_state_payload(volume));
                    if !presentation::active() {
                        let endpoint = app
                            .state::<Mutex<AppState>>()
                            .lock()
                            .active_audio_endpoint
                            .clone();
                        if endpoint.is_some()
                            && update_app_settings_deferred(|settings| {
                                record_device_volume(
                                    settings.remember_device_volume,
                                    &mut settings.device_volumes,
                                    endpoint.as_deref(),
                                    volume,
                                )
                            })
                        {
                            schedule_device_volume_flush(&app);
                        }
                    }
                }
                continue;
            }
            Ok(StateLine::AudioOutputChanged(incoming)) => {
                let outgoing = std::mem::replace(
                    &mut app.state::<Mutex<AppState>>().lock().active_audio_endpoint,
                    incoming.clone(),
                );
                if outgoing != incoming
                    && !app.state::<Arc<PlaybackRouter>>().owns_playback()
                    && !presentation::active()
                {
                    let _ = lifecycle_tx.send(LifecycleHook::AudioOutputSwitched {
                        outgoing,
                        incoming,
                    });
                }
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                log::warn(&format!("engine events skipped ({skipped}); re-requesting state"));
                if let Err(error) = client.status().await {
                    log::warn(&format!("could not re-request engine state: {error}"));
                }
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        };

        app.state::<Arc<PlaybackRouter>>().apply_cache_marks(
            false,
            state.uncached_ids.as_deref().unwrap_or_default(),
            state.cached_ids.as_deref().unwrap_or_default(),
        );
        if let Some(ids) = &state.uncached_ids {
            apply_active_track_cache_marks(&mut app.state::<Mutex<AppState>>().lock(), ids, false);
            let _ = app.emit("state", json!({"uncached_ids": ids}));
        }
        if let Some(ids) = &state.cached_ids {
            apply_active_track_cache_marks(&mut app.state::<Mutex<AppState>>().lock(), ids, true);
            if client.restore_is_pending() || app.state::<Arc<PlaybackRouter>>().owns_playback() {
                let _ = app.emit("state", json!({"cached_ids": ids}));
            }
        }

        if state.auth_state == "ready" {
            client.wait_for_startup_restore().await;
            if !state.username.is_empty() {
                select_library_account(&app, &state.username).await;
            }
            if let Some(snapshot) = client.begin_startup_restore(&state) {
                let started = std::time::Instant::now();
                spawn_session_refresh(&app);
                library_refresh_during_restore = true;
                if let Err(error) = restore_playback(&client, &snapshot).await {
                    log::warn(&format!("could not restore playback: {error}"));
                    restore_error = Some((
                        state.username.clone(),
                        format!("could not restore the previous session: {error}"),
                    ));
                }
                if let Some(mut settled) = client.finish_startup_restore().await {
                    app.state::<Mutex<AppState>>().lock().present_account(&mut settled);
                    log::info(&format!(
                        "playback restore held ready state for {} ms",
                        started.elapsed().as_millis()
                    ));
                    state = settled;
                }
            }
        } else {
            if matches!(state.auth_state.as_str(), "logged_out" | "needs_login") {
                select_library_account(&app, "").await;
                app.state::<Mutex<AppState>>().lock().library_fresh = false;
            }
            if app.state::<Mutex<AppState>>().lock().playback.auth_state == "ready" {
                let managed = app.state::<Mutex<AppState>>();
                let persistence = managed.lock().playlist_persistence.clone();
                let _serialize = persistence.lock().await;
                managed.lock().fence_library_reads();
            }
            library_refresh_during_restore = false;
            restore_error = None;
        }

        let (became_ready, session_changed, auth_changed) = match &previous_identity {
            Some((auth_state, username)) => (
                state.auth_state == "ready"
                    && (auth_state.as_str() != "ready" || state.username != username.as_str()),
                state.auth_state != auth_state.as_str() || state.username != username.as_str(),
                state.auth_state != auth_state.as_str(),
            ),
            None => (state.auth_state == "ready", true, true),
        };

        if auth_changed {
            log::info(&format!("engine auth_state -> {}", state.auth_state));
        }
        if became_ready {
            log::info(&format!("engine ready; username={}", state.username));
        }
        if !state.error.is_empty() && state.error != last_error {
            last_error = state.error.clone();
            log::error(&format!("engine error: {}", state.error));
        }

        if state.auth_state == "authenticating" && state.queue.is_empty() {
            let visible = app.state::<Mutex<AppState>>().lock().library_visible();
            if visible {
                client.wait_for_startup_restore().await;
                client.apply_startup_playback_preview(&mut state);
            }
        }

        {
            let managed = app.state::<Mutex<AppState>>();
            let mut guard = managed.lock();
            guard.playback = PlaybackState { cached_ids: None, uncached_ids: None, ..state.clone() };
            guard.withheld_heartbeat_at = None;
        }
        if session_changed && (state.auth_state == "ready" || state.auth_state == "logged_out") {
            let router = app.state::<Arc<PlaybackRouter>>();
            let disconnect_router = router.snapshot().is_some_and(|remote| {
                state.auth_state == "logged_out" || remote.username != state.username
            });
            let username = if state.auth_state == "ready" {
                state.username.clone()
            } else {
                String::new()
            };
            let _ = lifecycle_tx.send(LifecycleHook::SessionChanged {
                disconnect_router,
                username,
            });
        }

        let router = app.state::<Arc<PlaybackRouter>>();
        let remote_generation = router.remote_generation();
        if remote_generation != last_remote_generation {
            last_remote_generation = remote_generation;
            published_queue = None;
            published_order = None;
        }
        if !router.owns_playback() {
            let include_queue = state.queue_revision == 0 || published_queue != Some(state.queue_revision);
            let include_order = state.order_revision == 0 || published_order != Some(state.order_revision);
            let _ = app.emit("state", PlaybackEvent::new(&state, include_queue, include_order));
            published_queue = Some(state.queue_revision);
            published_order = Some(state.order_revision);
            media_keys::update_state(&state);
        } else {
            published_queue = None;
            published_order = None;
            if router.is_soloist_backend() && !router.is_remote() {
                router.on_engine_state(&app, &state);
            }
            if state.playing {
                let _ = lifecycle_tx.send(LifecycleHook::PauseLocalWhileRemote);
            }
        }
        if session_changed {
            let _ = app.emit(
                "session",
                json!({
                    "auth_state": state.auth_state,
                    "username": state.username,
                    "error": restore_error.as_ref()
                        .filter(|(username, _)| username == &state.username)
                        .map_or(state.error.as_str(), |(_, error)| error.as_str()),
                }),
            );
        }
        publish_library_account(&app).await;
        if became_ready && !std::mem::take(&mut library_refresh_during_restore) {
            spawn_session_refresh(&app);
        }

        previous_identity = Some((state.auth_state, state.username));
    }
}

/// Applies settings, then restores queue and resume intent in one engine command.
async fn restore_playback(client: &EngineHost, snapshot: &RestoreSnapshot) -> Result<(), String> {
    let t = &snapshot.transport;
    client.set_volume(t.volume).await?;
    client.set_shuffle(t.shuffle).await?;
    client.set_repeat(&t.repeat).await?;
    client.set_playback_speeds(t.track_speed, t.episode_speed).await?;
    client.restore_startup_queue(snapshot).await
}

/// Follows the engine's authenticated identity (or its absence) and remembers
/// it for the next cold start, which opens that namespace before the session
/// is up. Once another account is known to be signed in, the previous one's
/// disk data is never exposed again.
async fn select_library_account(app: &AppHandle, account: &str) {
    let managed = app.state::<Mutex<AppState>>();
    if managed.lock().me_id == account { return; }
    let persistence = managed.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let data_dir = {
        let guard = managed.lock();
        if guard.me_id == account { return; }
        guard.data_dir.clone()
    };
    let account_owned = account.to_owned();
    let load_dir = data_dir.clone();
    let loaded = if !account_owned.is_empty() && !presentation::active() {
        let load_account = account_owned.clone();
        tokio::task::spawn_blocking(move || load_account_library_from_disk(&load_dir, &load_account))
            .await
            .ok()
    } else {
        None
    };
    {
        let mut guard = managed.lock();
        guard.install_library_account(&account_owned, loaded);
    }
    match tokio::task::spawn_blocking(move || remember_last_account(&data_dir, &account_owned)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => log::warn(&format!("could not remember the signed-in account: {error}")),
        Err(error) => log::warn(&format!("could not remember the signed-in account: {error}")),
    }
}

/// A session came up: refresh the library, and walk Liked Songs for likes
/// made elsewhere unless that walk ran within the last few minutes.
fn spawn_session_refresh(app: &AppHandle) {
    let wanted = app.state::<Mutex<AppState>>().lock().request_liked_walk(std::time::Instant::now());
    if !wanted {
        log::info("liked songs were walked moments ago; this session reuses that walk");
    }
    spawn_refresh_library(app.clone());
}

/// Freshens the snapshot's playhead and says whether the window should hear
/// the heartbeat: not while the native window is minimized. A withheld one is
/// stamped with its arrival, which is what restoring projects it from.
fn forward_position_heartbeat(snapshot: &mut AppState, heartbeat: PositionHeartbeat, now: std::time::Instant) -> bool {
    apply_position_heartbeat(snapshot, heartbeat);
    if snapshot.window_minimized {
        snapshot.withheld_heartbeat_at = Some(now);
        return false;
    }
    true
}

/// Records the native minimized state. A window coming back after heartbeats
/// were withheld from it is owed one playhead: the newest withheld heartbeat,
/// projected to `now` the way the window projects between heartbeats. `None`
/// when nothing was withheld — the window's own projection then runs from an
/// exact anchor, a full state or a heartbeat it did hear.
fn record_window_minimized(snapshot: &mut AppState, minimized: bool, now: std::time::Instant) -> Option<u32> {
    snapshot.window_minimized = minimized;
    if minimized { return None; }
    let at = snapshot.withheld_heartbeat_at.take()?;
    Some(projected_playhead(&snapshot.playback, at, now))
}

/// Where a playhead sampled at `at` stands at `now`: it runs at the audible
/// speed while playing and holds still while paused or buffering, clamped to
/// the duration — the window's own projection (`positionMs`), on the shell's
/// clock.
fn projected_playhead(playback: &PlaybackState, at: std::time::Instant, now: std::time::Instant) -> u32 {
    if !playback.playing || playback.buffering { return playback.position_ms; }
    let speed = playback.audible_playback_speed;
    let speed = if speed.is_finite() && speed > 0.0 { f64::from(speed) } else { 1.0 };
    let elapsed_ms = now.saturating_duration_since(at).as_secs_f64() * 1000.0 * speed;
    let projected = (f64::from(playback.position_ms) + elapsed_ms).round().min(f64::from(u32::MAX)) as u32;
    if playback.duration_ms > 0 { projected.min(playback.duration_ms) } else { projected }
}

/// Called from the native window-state watcher (and visibility updates on
/// non-Windows). A restored window whose heartbeats were withheld hears the
/// shell's projection of the newest one, as the scalar `position` a heartbeat
/// would have been: no engine round trip and no queue.
pub(crate) fn window_minimized_changed(app: &AppHandle, minimized: bool) {
    let Some(state) = app.try_state::<Mutex<AppState>>() else { return };
    let Some(position_ms) = record_window_minimized(&mut state.lock(), minimized, std::time::Instant::now())
    else { return };
    // A remote device or Soloist owns the window's playhead; the engine's is not news.
    if app.try_state::<Arc<PlaybackRouter>>().is_some_and(|router| router.owns_playback()) { return; }
    let _ = app.emit("position", position_ms);
}

#[derive(Clone, serde::Serialize)]
struct LibraryPayload {
    playlists: Vec<Playlist>,
    playlist_tree: Vec<LibraryNodeDetail>,
}

/// Restore may fetch the library before its first ready state is publishable.
/// Deliver that account's latest cache only after the UI has seen its identity.
async fn publish_library_account(app: &AppHandle) {
    let managed = app.state::<Mutex<AppState>>();
    if managed.lock().library_identity_published { return; }
    let persistence = managed.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (fresh, payload) = {
        let mut guard = managed.lock();
        if guard.library_identity_published { return; }
        guard.library_identity_published = true;
        (
            guard.library_fresh,
            LibraryPayload {
                playlists: guard.playlists.clone(),
                playlist_tree: guard.playlist_tree.clone(),
            },
        )
    };
    let event = if fresh { "library" } else { "library_cached" };
    let _ = app.emit(event, payload);
    let _ = app.emit("memberships_changed", json!({"saved_tracks": true}));
}

fn spawn_refresh_library(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let client = app.state::<Arc<EngineHost>>();
        let state = app.state::<Mutex<AppState>>();
        {
            let mut guard = state.lock();
            if guard.library_fetching {
                guard.library_refresh_queued = true;
                return;
            }
            guard.library_fetching = true;
        }
        loop {
            if let Err(error) = refresh_library(&state, &client, &app).await {
                log::error(&format!("library refresh failed: {error}"));
            }
            let mut guard = state.lock();
            if !std::mem::take(&mut guard.library_refresh_queued) {
                guard.library_fetching = false;
                return;
            }
        }
    });
}

async fn refresh_library(
    state: &Mutex<AppState>,
    client: &Arc<EngineHost>,
    app: &AppHandle,
) -> Result<(), String> {
    let result = fetch_library(state, client).await?;
    if !result.applied { return Ok(()); }
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    if !library_generation_is_current(&state.lock(), result.generation) { return Ok(()); }
    if state.lock().library_identity_published {
        let _ = app.emit("library", LibraryPayload {
            playlists: result.playlists,
            playlist_tree: result.playlist_tree,
        });
    }
    spawn_membership_reconcile(app.clone());
    Ok(())
}

const MEMBERSHIP_RECONCILE_GAP: Duration = Duration::from_millis(300);

fn spawn_membership_reconcile(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let client = app.state::<Arc<EngineHost>>();
        let state = app.state::<Mutex<AppState>>();
        {
            let mut guard = state.lock();
            if guard.membership_fetching {
                guard.membership_refresh_queued = true;
                return;
            }
            guard.membership_fetching = true;
        }
        loop {
            reconcile_memberships(&app, &state, &client).await;
            let mut guard = state.lock();
            if !std::mem::take(&mut guard.membership_refresh_queued) {
                guard.membership_fetching = false;
                return;
            }
        }
    });
}

fn membership_refresh_work(qualifying: Vec<(String, String)>, memberships: &[MembershipEntry]) -> Vec<String> {
    let mut revisions = HashMap::with_capacity(memberships.len());
    for entry in memberships {
        revisions.entry(entry.id.as_str()).or_insert(entry.revision.as_str());
    }
    qualifying.into_iter().filter(|(id, revision)| {
        revision.is_empty() || revisions.get(id.as_str()).copied() != Some(revision.as_str())
    }).map(|(id, _)| id).collect()
}

async fn reconcile_memberships(app: &AppHandle, state: &Mutex<AppState>, client: &EngineHost) {
    wait_account_disk_load(state).await;
    let (mut playlists, mut liked) = (false, false);
    refresh_memberships(state, client, &mut playlists, &mut liked).await;
    if !playlists && !liked {
        return;
    }
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, entries) = {
        let guard = state.lock();
        (guard.library_dir(), guard.memberships.clone())
    };
    let _ = tokio::task::spawn_blocking(move || save_membership(&dir, &entries)).await;
    let _ = app.emit("memberships_changed", json!({"saved_tracks": liked}));
}

async fn refresh_memberships(state: &Mutex<AppState>, client: &EngineHost, playlists: &mut bool, liked: &mut bool) {
    let persistence = state.lock().playlist_persistence.clone();
    let (work, generation) = {
        let _serialize = persistence.lock().await;
        let mut guard = state.lock();
        let qualifying: Vec<(String, String)> = guard
            .playlists
            .iter()
            .filter(|playlist| playlist_qualifies(playlist, &guard.me_id))
            .map(|playlist| (playlist.id.clone(), playlist.snapshot_id.clone()))
            .collect();
        let qualifying_ids: HashSet<&str> = qualifying.iter().map(|(id, _)| id.as_str()).collect();
        let before = guard.memberships.len();
        guard.memberships.retain(|entry| {
            entry.id == LIKED_MEMBERSHIP_ID || qualifying_ids.contains(entry.id.as_str())
        });
        *playlists = before != guard.memberships.len();
        let work = membership_refresh_work(qualifying, &guard.memberships);
        (work, guard.library_generation)
    };

    for id in &work {
        let playlist_generation = {
            let guard = state.lock();
            if !library_generation_is_current(&guard, generation) { return; }
            if guard.playlists.iter().find(|playlist| playlist.id == *id).is_some_and(|playlist| {
                !playlist.snapshot_id.is_empty() && guard.memberships.iter().any(|entry| {
                    entry.id == *id && entry.revision == playlist.snapshot_id
                })
            }) {
                continue;
            }
            guard.playlist_generation(id)
        };
        let result = match client.session().await {
            Ok(session) => browse::playlist_membership_browse(&session, id).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(membership) => {
                let mut guard = state.lock();
                if !library_generation_is_current(&guard, generation)
                    || !guard.playlist_read_is_current(id, playlist_generation)
                {
                    guard.membership_refresh_queued = true;
                    return;
                }
                *playlists |= upsert_membership(
                    &mut guard.memberships,
                    MembershipEntry {
                        id: membership.id,
                        revision: membership.revision,
                        uris: Arc::new(membership.uris.into_iter().collect()),
                    },
                );
            }
            Err(error) => log::warn(&format!("membership reconcile of playlist {id} failed: {error}")),
        }
        if !library_generation_is_current(&state.lock(), generation) {
            return;
        }
        tokio::time::sleep(MEMBERSHIP_RECONCILE_GAP).await;
    }

    let liked_generation = {
        let guard = state.lock();
        if !library_generation_is_current(&guard, generation) || !guard.liked_walk_wanted {
            return;
        }
        guard.liked_generation
    };
    match browse_all_liked_uris(client).await {
        Ok(uris) => {
            let mut guard = state.lock();
            if !library_generation_is_current(&guard, generation) {
                return;
            }
            *liked = guard
                .commit_liked_read(liked_generation, uris, std::time::Instant::now())
                .unwrap_or(false);
        }
        Err(error) => log::warn(&format!("membership reconcile of liked songs failed: {error}")),
    }
}

async fn browse_all_liked_uris(client: &EngineHost) -> Result<HashSet<String>, String> {
    let session = client.session().await?;
    let mut all = HashSet::new();
    let mut cursor = None;
    loop {
        let page = browse::liked_song_uris_browse(&session, cursor.as_deref()).await?;
        all.extend(page.uris.into_iter().filter(|uri| uri.starts_with("spotify:track:")));
        match page.next_cursor.filter(|next| !next.is_empty()) {
            Some(next) => cursor = Some(next),
            None => return Ok(all),
        }
    }
}

fn spawn_refresh_playlist(app: AppHandle, id: String, cause: RefreshCause) {
    let owner = {
        let state = app.state::<Mutex<AppState>>();
        let Some(owner) = state.lock().start_playlist_refresh(&id, cause) else { return; };
        owner
    };
    tauri::async_runtime::spawn(async move {
        let client = app.state::<Arc<EngineHost>>();
        let state = app.state::<Mutex<AppState>>();
        loop {
            let Some((result, again)) = playlist_refresh_pass(
                &state,
                &id,
                owner,
                fetch_playlist(&app, &state, &client, &id, Some(owner.library_generation), true),
            )
            .await
            else {
                return;
            };

            match result {
                Ok(PlaylistFetched::Changed(mut result)) if result.applied => {
                    let persistence = state.lock().playlist_persistence.clone();
                    let _serialize = persistence.lock().await;
                    let current = {
                        let guard = state.lock();
                        library_generation_is_current(&guard, result.generation)
                            && guard.playlist_read_is_current(&id, result.playlist_generation)
                    };
                    if !again && current {
                        client.reconcile_cached_rows(&mut result.detail.tracks, result.cache_generation);
                        let _ = app.emit("playlist", PlaylistPage { detail: result.detail, membership_fresh: true });
                    }
                }
                Ok(PlaylistFetched::Unchanged(Some(held))) => {
                    let persistence = state.lock().playlist_persistence.clone();
                    let _serialize = persistence.lock().await;
                    let current = {
                        let guard = state.lock();
                        library_generation_is_current(&guard, held.generation)
                            && guard.playlist_read_is_current(&id, held.playlist_generation)
                    };
                    if !again && current {
                        if let Some(detail) = held.detail {
                            let _ = app.emit("playlist", PlaylistPage { detail, membership_fresh: true });
                        } else {
                            let _ = app.emit("playlist_membership_verified", json!({
                                "id": id, "snapshot_id": held.revision,
                            }));
                        }
                    }
                }
                result => {
                    if let Err(error) = result {
                        log::error(&format!("background refresh of playlist {id} failed: {error}"));
                    }
                    if !again {
                        let _ = app.emit("playlist_membership_unavailable", json!({ "id": id }));
                    }
                }
            }

            if !again {
                return;
            }
        }
    });
}

async fn playlist_refresh_pass<T>(
    state: &Mutex<AppState>,
    id: &str,
    owner: PlaylistRefreshOwner,
    fetch: impl Future<Output = Result<T, String>>,
) -> Option<(Result<T, String>, bool)> {
    let result = fetch.await;
    let again = state.lock().finish_playlist_refresh(id, owner)?;
    Some((result, again))
}

fn remove_tree_playlist(tree: &mut Vec<LibraryNodeDetail>, id: &str) {
    tree.retain_mut(|node| match node {
        LibraryNodeDetail::Folder { children, .. } => { remove_tree_playlist(children, id); true }
        LibraryNodeDetail::Playlist { id: playlist } => playlist != id,
    });
}

struct LibraryFetchResult {
    playlists: Vec<Playlist>,
    playlist_tree: Vec<LibraryNodeDetail>,
    generation: u64,
    applied: bool,
}

struct PlaylistFetchResult {
    detail: PlaylistDetail,
    generation: u64,
    playlist_generation: u64,
    cache_generation: u64,
    applied: bool,
}

/// One engine read of a playlist.
enum PlaylistFetched {
    /// The playlist as the engine resolved it, rows and all.
    Changed(PlaylistFetchResult),
    /// The held rows still stand. Their marks were published as they were
    /// adopted; the detail is here only when something shown beside the rows
    /// moved, and the refresh owner decides whether the window hears it.
    Unchanged(Option<HeldPlaylistDetail>),
}

struct HeldPlaylistDetail {
    detail: Option<PlaylistDetail>,
    revision: String,
    generation: u64,
    playlist_generation: u64,
}

/// What an unchanged read changed in the held entry.
#[derive(Debug, PartialEq)]
struct HeldPlaylistUpdate {
    /// Rows now marked that were not: the window's marks-only update.
    marked: Vec<String>,
    /// The exclusions moved: the entry is due on disk and the window owes a
    /// full detail.
    exclusions_changed: bool,
}

/// Applies positive cache marks and exclusion/completeness updates to a held entry.
fn reconcile_held_entry(
    entry: &mut PlaylistTracksEntry,
    cached_ids: &[String],
    excluded_track_ids: Vec<String>,
    rows_complete: bool,
) -> (HeldPlaylistUpdate, bool) {
    let cached: HashSet<&str> = cached_ids.iter().map(String::as_str).collect();
    let mut marked: Vec<String> = entry
        .tracks
        .iter()
        .filter(|track| !track.cached && cached.contains(track.id.as_str()))
        .map(|track| track.id.clone())
        .collect();
    marked.sort_unstable();
    marked.dedup();
    let exclusions_changed = entry.excluded_track_ids != excluded_track_ids;
    let detail_changed = exclusions_changed || entry.rows_complete != rows_complete;
    entry.excluded_track_ids = excluded_track_ids;
    entry.rows_complete = rows_complete;
    (HeldPlaylistUpdate { marked, exclusions_changed }, detail_changed)
}

/// Lands an unchanged read on the entry its key vouches for: the held one, or
/// `loaded` from disk. Returns that entry again only when more than its cache
/// marks changed.
#[allow(clippy::too_many_arguments)]
fn adopt_held_playlist(
    state: &mut AppState,
    id: &str,
    generation: u64,
    playlist_generation: u64,
    tracks_key: &str,
    cached_ids: &[String],
    excluded_track_ids: Vec<String>,
    rows_complete: bool,
    loaded: Option<PlaylistTracksEntry>,
) -> Option<(HeldPlaylistUpdate, String, Option<PlaylistTracksEntry>)> {
    if !library_generation_is_current(state, generation)
        || !state.playlist_read_is_current(id, playlist_generation)
    {
        return None;
    }
    let (update, revision, changed) = if let Some(mut entry) = loaded {
        let (update, changed) = reconcile_held_entry(&mut entry, cached_ids, excluded_track_ids, rows_complete);
        (update, entry.revision.clone(), changed.then_some(entry))
    } else {
        let entry = state
            .active_tracks
            .as_mut()
            .filter(|entry| entry.id == id && entry.tracks_key.as_deref() == Some(tracks_key))?;
        let (update, changed) = reconcile_held_entry(entry, cached_ids, excluded_track_ids, rows_complete);
        (update, entry.revision.clone(), changed.then(|| entry.clone()))
    };
    apply_cache_marks(state, &update.marked, true);
    if changed.is_some() {
        if let Some(index_entry) = state.tracks_index.iter_mut().find(|item| item.id == id) {
            index_entry.rows_complete = rows_complete;
        }
    }
    Some((update, revision, changed))
}

fn library_generation_is_current(state: &AppState, generation: u64) -> bool {
    state.library_generation == generation
}

async fn fetch_library(
    state: &Mutex<AppState>,
    client: &Arc<EngineHost>,
) -> Result<LibraryFetchResult, String> {
    let mut generation = state.lock().library_generation;
    let (mut playlists, mut playlist_tree) = match presentation::get() {
        Some(presentation) => {
            let account = state.lock().me_id.clone();
            let playlists = presentation.library(client, &account).await?;
            let tree = playlists
                .iter()
                .map(|row| LibraryNodeDetail::Playlist { id: row.id.clone() })
                .collect();
            (playlists, tree)
        }
        None => {
            let session = client.session().await?;
            let mut playlists = Vec::new();
            let tree = LibraryNodeDetail::split(
                browse::playlist_tree_browse(&session, LIBRARY_PAGE_SIZE).await?,
                &mut playlists,
            );
            (playlists, tree)
        }
    };
    let fetched_at = now_secs();
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, cache) = {
        let mut guard = state.lock();
        if !library_generation_is_current(&guard, generation) {
            return Ok(LibraryFetchResult {
                playlists,
                playlist_tree,
                generation,
                applied: false,
            });
        }
        carry_local_fields(&guard.playlists, &mut playlists);
        LibraryNodeDetail::carry_folder_activity(&guard.playlist_tree, &mut playlist_tree);
        order_by_last_activity(&mut playlists);
        let fresh_ids: HashSet<_> = playlists.iter().map(|playlist| playlist.id.as_str()).collect();
        if guard.playlists.iter().any(|old| !fresh_ids.contains(old.id.as_str())) {
            guard.library_generation = guard.library_generation.wrapping_add(1);
            generation = guard.library_generation;
        }
        let changed = guard.playlists != playlists || guard.playlist_tree != playlist_tree;
        guard.playlist_tree = playlist_tree.clone();
        guard.playlists = playlists.clone();
        guard.playlists_fetched_at = Some(fetched_at);
        guard.library_fresh = true;
        (guard.library_dir(), changed.then(|| library_list_cache(&guard)))
    };
    if let Some(cache) = cache {
        let _ = tokio::task::spawn_blocking(move || save_playlist_list(&dir, &cache)).await;
    }
    Ok(LibraryFetchResult {
        playlists,
        playlist_tree,
        generation,
        applied: true,
    })
}


struct AdoptedPlaylistDetail {
    tracks_write: Option<(PlaylistTracksEntry, Vec<PlaylistTracksIndexEntry>, Vec<String>)>,
    library_changed: bool,
    membership_changed: bool,
}

fn adopt_playlist_detail(
    state: &mut AppState,
    id: &str,
    generation: u64,
    playlist_generation: u64,
    detail: &PlaylistDetail,
    tracks_key: Option<String>,
    fetched_at: i64,
) -> Option<AdoptedPlaylistDetail> {
    if !library_generation_is_current(state, generation)
        || !state.playlist_read_is_current(id, playlist_generation)
    {
        return None;
    }
    let entry = PlaylistTracksEntry {
        id: detail.playlist.id.clone(),
        fetched_at: Some(fetched_at),
        revision: detail.playlist.snapshot_id.clone(),
        tracks: Arc::clone(&detail.tracks),
        rows_complete: detail.rows_complete,
        excluded_track_ids: detail.excluded_track_ids.clone(),
        tracks_key,
    };
    let unchanged_in_ram = state
        .active_tracks
        .as_ref()
        .is_some_and(|existing| existing.content_eq(&entry))
        && state
            .tracks_index
            .iter()
            .any(|existing| existing.id == entry.id);
    let evicted = upsert_tracks_index(&mut state.tracks_index, entry.index_entry());
    state.active_tracks = Some(entry.clone());
    let tracks_write = (!unchanged_in_ram || !evicted.is_empty())
        .then(|| (entry, state.tracks_index.clone(), evicted));
    let library_changed = is_followed_playlist(&state.playlists, id)
        && upsert_playlist(&mut state.playlists, detail.playlist.clone());
    let membership_changed = playlist_qualifies(&detail.playlist, &state.me_id)
        && upsert_membership(
            &mut state.memberships,
            MembershipEntry {
                id: detail.playlist.id.clone(),
                revision: detail.playlist.snapshot_id.clone(),
                uris: Arc::new(detail.tracks.iter().map(|track| track.uri.clone()).collect()),
            },
        );
    Some(AdoptedPlaylistDetail {
        tracks_write,
        library_changed,
        membership_changed,
    })
}

async fn fetch_playlist(
    app: &AppHandle,
    state: &Mutex<AppState>,
    client: &EngineHost,
    id: &str,
    refresh_generation: Option<u64>,
    held: bool,
) -> Result<PlaylistFetched, String> {
    wait_account_disk_load(state).await;
    let (generation, playlist_generation, held_key) = {
        let guard = state.lock();
        let held_key = if held && is_followed_playlist(&guard.playlists, id) {
            guard
                .active_tracks
                .as_ref()
                .filter(|entry| entry.id == id)
                .and_then(|entry| entry.tracks_key.clone())
                .or_else(|| {
                    guard
                        .tracks_index
                        .iter()
                        .find(|entry| entry.id == id)
                        .and_then(|entry| entry.tracks_key.clone())
                })
        } else {
            None
        };
        (refresh_generation.unwrap_or(guard.library_generation), guard.playlist_generation(id), held_key)
    };
    let cache_generation = client.cache_generation();
    let (session, excluded) = client.session_and_exclusions(id).await?;
    let mut detail = match browse::playlist_browse(&session, id, held_key.as_deref()).await? {
        PlaylistRead::Changed(mut detail) => {
            detail.excluded_track_ids = excluded;
            detail
        }
        PlaylistRead::Unchanged(mut read) => {
            let Some(held_key) = held_key else {
                return Err("the engine vouched for rows that were never offered".to_owned());
            };
            read.excluded_track_ids = excluded;
            return Ok(PlaylistFetched::Unchanged(
                adopt_unchanged_playlist(
                    app, state, client, id, generation, playlist_generation, cache_generation, &held_key, read,
                )
                .await,
            ));
        }
    };
    let tracks_key = detail.tracks_key.clone();
    if let Some(presentation) = presentation::get() {
        presentation.mask_owner(&mut detail.playlist, &state.lock().me_id);
    }
    let fetched_at = now_secs();
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, list_cache, tracks_write, membership) = {
        let mut guard = state.lock();
        client.reconcile_cached_rows(&mut detail.tracks, cache_generation);
        let Some(adopted) =
            adopt_playlist_detail(&mut guard, id, generation, playlist_generation, &detail, tracks_key, fetched_at)
        else {
            return Ok(PlaylistFetched::Changed(PlaylistFetchResult {
                detail,
                generation,
                playlist_generation,
                cache_generation,
                applied: false,
            }));
        };
        let membership = adopted.membership_changed.then(|| guard.memberships.clone());
        (
            guard.library_dir(),
            adopted.library_changed.then(|| library_list_cache(&guard)),
            adopted.tracks_write,
            membership,
        )
    };
    let emit_membership = membership.is_some();
    if tracks_write.is_some() || list_cache.is_some() || membership.is_some() {
        let _ = tokio::task::spawn_blocking(move || {
            if let Some((entry, index, evicted)) = tracks_write {
                save_playlist_tracks_entry(&dir, &entry, &index, &evicted);
            }
            if let Some(list_cache) = list_cache {
                save_playlist_list(&dir, &list_cache);
            }
            if let Some(entries) = membership {
                save_membership(&dir, &entries);
            }
        })
        .await;
    }
    if emit_membership {
        let _ = app.emit("memberships_changed", json!({"saved_tracks": false}));
    }
    let _ = app.emit("playlist_summary", &detail.playlist);
    Ok(PlaylistFetched::Changed(PlaylistFetchResult {
        detail,
        generation,
        playlist_generation,
        cache_generation,
        applied: true,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn adopt_unchanged_playlist(
    app: &AppHandle,
    state: &Mutex<AppState>,
    client: &EngineHost,
    id: &str,
    generation: u64,
    playlist_generation: u64,
    cache_generation: u64,
    tracks_key: &str,
    read: PlaylistUnchanged,
) -> Option<HeldPlaylistDetail> {
    let mut cached_ids = read.cached_ids;
    client.reconcile_cached_ids(&mut cached_ids, cache_generation);
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;

    let disk_load = {
        let guard = state.lock();
        let active_matches = guard
            .active_tracks
            .as_ref()
            .is_some_and(|entry| entry.id == id && entry.tracks_key.as_deref() == Some(tracks_key));
        if active_matches {
            None
        } else if guard
            .tracks_index
            .iter()
            .any(|entry| entry.id == id && entry.tracks_key.as_deref() == Some(tracks_key))
        {
            Some(guard.library_dir())
        } else {
            return None;
        }
    };
    let loaded_from_disk = if let Some(dir) = disk_load {
        let load_id = id.to_owned();
        let mut entry = tokio::task::spawn_blocking(move || load_playlist_tracks_entry(&dir, &load_id))
            .await
            .ok()
            .flatten()?;
        if entry.tracks_key.as_deref() != Some(tracks_key) {
            return None;
        }
        client.reconcile_cached_rows(&mut entry.tracks, cache_generation);
        Some(entry)
    } else {
        None
    };

    let (update, dir, tracks_write, detail, revision) = {
        let mut guard = state.lock();
        let (update, revision, entry_clone) = adopt_held_playlist(
            &mut guard, id, generation, playlist_generation, tracks_key,
            &cached_ids, read.excluded_track_ids, read.rows_complete, loaded_from_disk,
        )?;
        let tracks_write = entry_clone.as_ref().map(|entry| (entry.clone(), guard.tracks_index.clone()));
        let detail = entry_clone.map(|entry| playlist_detail_from_cache(&guard, entry));
        (update, guard.library_dir(), tracks_write, detail, revision)
    };
    if let Some((entry, index)) = tracks_write {
        let _ = tokio::task::spawn_blocking(move || {
            save_playlist_tracks_entry(&dir, &entry, &index, &[]);
        })
        .await;
    }
    if !update.marked.is_empty() {
        app.state::<Arc<PlaybackRouter>>().apply_cache_marks(false, &[], &update.marked);
        let _ = app.emit("state", json!({"cached_ids": update.marked}));
    }
    Some(HeldPlaylistDetail { detail, revision, generation, playlist_generation })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PlaybackState;

    #[test]
    fn podcast_search_and_play_use_source_positions_not_window_offsets() {
        let mut rows: Vec<_> = (0..150).map(|i| EpisodeDetail {
            track: Track { id: i.to_string(), unavailable: i == 31, ..Default::default() },
            ..Default::default()
        }).collect();
        rows[5].track.name = "CAFÉ".into();
        rows[103].description = "A late café conversation".into();
        let show = OpenShow {
            id: "test".into(), generation: 1, episode_ids: vec![],
            rows: tokio::sync::OnceCell::new_with(Some(rows)), search: Default::default(),
        };
        assert_eq!(show.matching("café").unwrap(), [5, 103]);
        let PlaybackAction::Queue(tracks, index, context, false, false) = show.queue(vec![103, 5], 1).unwrap()
            else { panic!("a click must start the supplied queue") };
        assert_eq!(tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["103", "5"]);
        assert_eq!((index, context.as_str()), (1, "show:test"));
        assert!(show.queue(vec![103, 31], 1).is_err());
        assert!(show.queue(vec![5], 1).is_err());
        assert!(show.queue(vec![150], 0).is_err());
    }

    struct CacheFixture {
        root: std::path::PathBuf,
        state: Mutex<AppState>,
    }

    impl CacheFixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!("renderer-cache-ownership-{}-{}",
                std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            std::fs::create_dir_all(root.join("audio")).unwrap();
            std::fs::create_dir_all(root.join("covers")).unwrap();
            std::fs::write(root.join("audio/song"), [1; 17]).unwrap();
            std::fs::write(root.join("covers/cover"), [2; 31]).unwrap();
            Self { state: Mutex::new(AppState::new(root.clone())), root }
        }

        fn stats(&self) -> CacheStats {
            CacheStats {
                audio: crate::app::directory_usage(&self.root.join("audio")),
                covers: crate::app::directory_usage(&self.root.join("covers")),
            }
        }
    }

    impl Drop for CacheFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    async fn assert_pending<T>(mut future: std::pin::Pin<&mut impl Future<Output = T>>) {
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending(), "operation must await its owner");
            std::task::Poll::Ready(())
        }).await;
    }

    #[tokio::test]
    async fn cache_clear_serializes_readers_and_memoizes_current_disk_usage() {
        for kind in ["audio", "covers"] {
            let fixture = CacheFixture::new();
            let stale = fixture.stats();
            let root = fixture.root.join(kind);
            let current = clear_and_measure_caches(
                &fixture.state,
                async move {
                    tokio::task::spawn_blocking(move || clear_cache_directory(&root, &[]))
                        .await
                        .unwrap()
                },
                || async { Ok(fixture.stats()) },
            )
            .await
            .unwrap();
            assert_ne!(current, stale);
            let memo = measure_caches(&fixture.state, || {
                std::future::ready(Err("a current clear measurement must be reused".to_owned()))
            })
            .await
            .unwrap();
            assert_eq!(memo, current);
            assert_eq!(current, fixture.stats());
        }
    }

    #[tokio::test]
    async fn failed_clear_releases_readers_and_remeasures_partially_deleted_content() {
        let fixture = CacheFixture::new();
        let before = measure_caches(&fixture.state, || async { Ok(fixture.stats()) }).await.unwrap();
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let clear = clear_and_measure_caches(
            &fixture.state,
            async {
                gate.await.unwrap();
                std::fs::remove_file(fixture.root.join("audio/song")).unwrap();
                Err("a later deletion failed".to_owned())
            },
            || async { panic!("a failed clear cannot claim success") },
        );
        tokio::pin!(clear);
        assert_pending(clear.as_mut()).await;
        let reader = measure_caches(&fixture.state, || async { Ok(fixture.stats()) });
        tokio::pin!(reader);
        assert_pending(reader.as_mut()).await;
        release.send(()).unwrap();
        assert!(clear.await.is_err());
        let after = reader.await.unwrap();
        assert_ne!(after, before);
        assert_eq!(after.audio.files, 0);
        assert_eq!(after.covers, before.covers);
    }

    #[tokio::test]
    async fn cancelling_the_clear_waiter_does_not_release_the_detached_clear_owner() {
        let fixture = Arc::new(CacheFixture::new());
        let (entered, started) = tokio::sync::oneshot::channel::<()>();
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let (completed, done) = tokio::sync::oneshot::channel();
        let worker_fixture = fixture.clone();
        let worker = tokio::spawn(async move {
            let result = clear_and_measure_caches(
                &worker_fixture.state,
                async {
                    entered.send(()).unwrap();
                    gate.await.unwrap();
                    clear_cache_directory(&worker_fixture.root.join("audio"), &[])
                },
                || async { Ok(worker_fixture.stats()) },
            )
            .await;
            completed.send(result).unwrap();
        });
        let waiter = tokio::spawn(async move { worker.await.unwrap() });
        started.await.unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        let reader = measure_caches(&fixture.state, || async { Ok(fixture.stats()) });
        tokio::pin!(reader);
        assert_pending(reader.as_mut()).await;
        release.send(()).unwrap();
        let current = done.await.unwrap().unwrap();
        assert_eq!(reader.await.unwrap(), current);
        assert_eq!(current.audio.files, 0);
        assert_eq!(current.covers.files, 1);
    }

    #[tokio::test]
    async fn failed_playlist_request_releases_only_its_owner_and_preserves_queued_edits() {
        let state = Mutex::new(AppState::new(std::path::PathBuf::new()));
        let owner = state.lock().start_playlist_refresh("p", RefreshCause::Reopen).unwrap();
        assert!(state.lock().start_playlist_refresh("p", RefreshCause::Edit).is_none());
        let (result, again) = playlist_refresh_pass::<()>(&state, "p", owner,
            async { Err("request failed".to_owned()) }).await.unwrap();
        assert!(result.is_err());
        assert!(again);
        assert!(state.lock().start_playlist_refresh("p", RefreshCause::Reopen).is_none());
        let (_, again) = playlist_refresh_pass::<()>(&state, "p", owner,
            async { Err("retry failed".to_owned()) }).await.unwrap();
        assert!(!again);
        let current = state.lock().start_playlist_refresh("p", RefreshCause::Reopen).unwrap();
        assert!(playlist_refresh_pass::<()>(&state, "p", owner,
            async { Err("obsolete failure".to_owned()) }).await.is_none());
        assert!(state.lock().start_playlist_refresh("p", RefreshCause::Reopen).is_none());
        assert!(!playlist_refresh_pass(&state, "p", current, async { Ok(()) }).await.unwrap().1);
    }

    fn playlist_payload(name: &str, revision: &str, ids: &[&str]) -> PlaylistDetail {
        PlaylistDetail {
            playlist: Playlist { id: "p".into(), name: name.into(), owner_id: "owner".into(),
                snapshot_id: revision.into(), ..Default::default() },
            tracks: ids.iter().map(|id| Track { id: (*id).into(), uri: format!("spotify:track:{id}"), ..Default::default() }).collect(),
            ..Default::default()
        }
    }

    /// An unchanged read moves only what can move under rows that stand: new
    /// download marks (positive only) and the exclusions. It lands only on the
    /// entry whose key it vouched for, and only while its read is current.
    #[test]
    fn an_unchanged_read_marks_and_excludes_only_the_entry_it_vouched_for() {
        let mut state = AppState::new(std::path::PathBuf::new());
        state.me_id = "owner".into();
        state.playlists.push(playlist_payload("Playlist", "r", &[]).playlist);
        let generation = state.library_generation;
        let mut detail = playlist_payload("Playlist", "r", &["a", "b", "a", "c"]);
        Arc::make_mut(&mut detail.tracks)[1].cached = true;
        assert!(adopt_playlist_detail(&mut state, "p", generation, 0, &detail, None, 1).is_some());
        assert!(
            adopt_playlist_detail(&mut state, "p", generation, 0, &detail, Some("key".into()), 2)
                .unwrap()
                .tracks_write
                .is_some(),
            "a key arriving for the same rows is due on disk, or the next launch cannot send it"
        );
        assert!(
            adopt_playlist_detail(&mut state, "p", generation, 0, &detail, Some("key".into()), 3)
                .unwrap()
                .tracks_write
                .is_none()
        );
        assert_eq!(state.active_tracks.as_ref().unwrap().tracks_key.as_deref(), Some("key"));

        // Marks only: "a" is new (both of its rows), "b" was already marked,
        // and "c", which the engine did not name, is left as it was.
        let complete = state.active_tracks.as_ref().unwrap().rows_complete;
        let adopt = |state: &mut AppState, key: &str, cached: &[String], excluded: Vec<String>| {
            adopt_held_playlist(state, "p", generation, 0, key, cached, excluded, complete, None)
        };
        let (update, _, changed) = adopt(&mut state, "key", &["a".into(), "b".into()], Vec::new()).unwrap();
        assert!(changed.is_none(), "marks alone are not written to disk");
        assert_eq!(update, HeldPlaylistUpdate { marked: vec!["a".into()], exclusions_changed: false });
        let marks: Vec<bool> = state.active_tracks.as_ref().unwrap().tracks.iter().map(|track| track.cached).collect();
        assert_eq!(marks, [true, true, true, false]);
        assert_eq!(adopt(&mut state, "key", &["a".into()], Vec::new()).unwrap().0,
            HeldPlaylistUpdate { marked: Vec::new(), exclusions_changed: false }, "nothing moved: nothing to send");

        // Exclusions are local, so no revision covers them.
        let (update, _, changed) = adopt(&mut state, "key", &[], vec!["c".into()]).unwrap();
        assert!(update.exclusions_changed && changed.is_some());
        assert_eq!(state.active_tracks.as_ref().unwrap().excluded_track_ids, ["c"]);

        // An entry read back from disk is reconciled in place of the held one,
        // and the index follows its completeness.
        let held = state.active_tracks.take().unwrap();
        let (update, _, changed) = adopt_held_playlist(&mut state, "p", generation, 0, "key",
            &["c".into()], vec!["c".into()], !complete, Some(held.clone())).unwrap();
        assert_eq!(update, HeldPlaylistUpdate { marked: vec!["c".into()], exclusions_changed: false });
        assert_eq!(changed.unwrap().rows_complete, !complete);
        assert_eq!(state.tracks_index.iter().find(|entry| entry.id == "p").unwrap().rows_complete, !complete);
        assert!(state.active_tracks.is_none());
        state.active_tracks = Some(held);

        // Another key's rows, or a read a newer one superseded, are not its to touch.
        assert!(adopt(&mut state, "other", &["c".into()], Vec::new()).is_none());
        state.record_playlist_edit("p");
        assert!(adopt(&mut state, "key", &["c".into()], Vec::new()).is_none());
        assert!(state.active_tracks.is_none());
    }

    #[test]
    fn landed_track_edit_refuses_cached_old_queue_until_new_detail_arrives() {
        let mut state = AppState::new(std::path::PathBuf::new());
        state.me_id = "owner".into();
        state.playlists.push(playlist_payload("Playlist", "before", &[]).playlist);
        let generation = state.library_generation;
        assert!(adopt_playlist_detail(&mut state, "p", generation, 0,
            &playlist_payload("Playlist", "before", &["a", "b"]), None, 1).is_some());
        assert_eq!(cached_playlist_detail(&state, "p").unwrap().1.tracks.len(), 2);
        state.record_playlist_edit("p");
        assert!(cached_playlist_detail(&state, "p").is_none(), "card play must not queue removed rows");
        assert!(adopt_playlist_detail(&mut state, "p", generation, 0,
            &playlist_payload("Playlist", "before", &["a", "b"]), None, 2).is_none());
        let edited = state.playlist_generation("p");
        assert!(adopt_playlist_detail(&mut state, "p", generation, edited,
            &playlist_payload("Playlist", "after", &["a"]), None, 3).is_some());
        let cached = cached_playlist_detail(&state, "p").unwrap().1;
        assert_eq!(cached.playlist.snapshot_id, "after");
        assert_eq!(cached.tracks.iter().map(|track| track.id.as_str()).collect::<Vec<_>>(), ["a"]);
    }

    #[test]
    fn rename_is_visible_immediately_and_older_detail_cannot_undo_it() {
        let mut state = AppState::new(std::path::PathBuf::new());
        state.me_id = "owner".into();
        state.playlists.push(playlist_payload("Old name", "r", &[]).playlist);
        let generation = state.library_generation;
        adopt_playlist_detail(&mut state, "p", generation, 0,
            &playlist_payload("Old name", "r", &["a"]), None, 1).unwrap();
        state.record_playlist_rename("p", " New name ");
        let cached = cached_playlist_detail(&state, "p").unwrap().1;
        assert_eq!(cached.playlist.name, "New name");
        assert_eq!(cached.tracks[0].id, "a", "rename does not invalidate unchanged tracks");
        assert!(adopt_playlist_detail(&mut state, "p", generation, 0,
            &playlist_payload("Old name", "r", &["a"]), None, 2).is_none());
        assert_eq!(state.playlists[0].name, "New name");
    }

    #[test]
    fn auth_departure_rejects_old_payload_but_keeps_same_account_offline_detail() {
        let mut state = AppState::new(std::path::PathBuf::new());
        state.me_id = "owner".into();
        state.playlists.push(playlist_payload("Offline", "r", &[]).playlist);
        let generation = state.library_generation;
        adopt_playlist_detail(&mut state, "p", generation, 0,
            &playlist_payload("Offline", "r", &["a"]), None, 1).unwrap();
        state.fence_library_reads();
        assert_eq!(cached_playlist_detail(&state, "p").unwrap().1.tracks[0].id, "a");
        assert!(adopt_playlist_detail(&mut state, "p", generation, 0,
            &playlist_payload("Stale", "old", &["b"]), None, 2).is_none());
        state.select_library_account("");
        assert!(cached_playlist_detail(&state, "p").is_none());
    }

    #[test]
    fn identical_playlist_detail_does_not_request_any_cache_rewrite() {
        let mut state = AppState::new(std::path::PathBuf::new());
        state.me_id = "owner".into();
        state.playlists.push(playlist_payload("Playlist", "r", &[]).playlist);
        let generation = state.library_generation;
        let detail = playlist_payload("Playlist", "r", &["a"]);
        adopt_playlist_detail(&mut state, "p", generation, 0, &detail, None, 1).unwrap();
        let second = adopt_playlist_detail(&mut state, "p", generation, 0, &detail, None, 2).unwrap();
        assert!(second.tracks_write.is_none() && !second.library_changed && !second.membership_changed);
        assert_eq!(cached_playlist_detail(&state, "p").unwrap().1.tracks[0].id, "a");
    }

    #[test]
    fn direct_pre_edit_read_cannot_replace_landed_tracks_summary_or_membership() {
        let mut state = AppState::new(std::path::PathBuf::new());
        state.me_id = "owner".into();
        state.playlists.push(crate::types::Playlist { id: "p".into(), owner_id: "owner".into(), ..Default::default() });
        let generation = state.library_generation;
        let old_generation = state.playlist_generation("p");
        let detail = |revision: &str, ids: &[&str]| PlaylistDetail {
            playlist: crate::types::Playlist { id: "p".into(), name: revision.into(), owner_id: "owner".into(),
                snapshot_id: revision.into(), ..Default::default() },
            tracks: ids.iter().map(|id| Track { id: (*id).into(), uri: format!("spotify:track:{id}"), ..Default::default() }).collect(),
            ..Default::default()
        };
        state.record_playlist_edit("p");
        let current = state.playlist_generation("p");
        assert!(adopt_playlist_detail(&mut state, "p", generation, current, &detail("new", &["a", "b"]), None, 2).is_some());
        assert!(adopt_playlist_detail(&mut state, "p", generation, old_generation, &detail("old", &["a"]), None, 1).is_none());
        assert_eq!(state.active_tracks.as_ref().unwrap().revision, "new");
        assert_eq!(state.playlists[0].name, "new");
        assert!(state.memberships[0].uris.contains("spotify:track:b"));
    }

    #[test]
    fn negative_cache_marks_and_session_reset_reach_off_queue_tracks() {
        let mut state = AppState::new(std::path::PathBuf::new());
        state.playback.queue = vec![Track { id: "a".into(), cached: true, ..Default::default() }].into();
        state.active_tracks = Some(PlaylistTracksEntry { id: "p".into(), fetched_at: None, revision: String::new(),
            tracks: vec![Track { id: "b".into(), cached: true, ..Default::default() }].into(), rows_complete: false, excluded_track_ids: Vec::new(), tracks_key: None });
        apply_cache_marks(&mut state, &["b".into()], false);
        assert!(!state.active_tracks.as_ref().unwrap().tracks[0].cached);
        assert!(state.playback.queue[0].cached);
        apply_cache_marks(&mut state, &["b".into()], true);
        assert!(state.active_tracks.as_ref().unwrap().tracks[0].cached);
        reset_cache_marks(&mut state);
        assert!(!state.playback.queue[0].cached);
        assert!(!state.active_tracks.as_ref().unwrap().tracks[0].cached);
    }

    #[test]
    fn membership_refresh_revalidates_unknown_versions_and_skips_only_proven_unchanged_rows() {
        let memberships = vec![
            MembershipEntry { id: "unchanged".into(), revision: "r1".into(), uris: Arc::new(HashSet::new()) },
            MembershipEntry { id: "unknown".into(), revision: "r2".into(), uris: Arc::new(HashSet::new()) },
            MembershipEntry { id: "changed".into(), revision: "r3".into(), uris: Arc::new(HashSet::new()) },
            MembershipEntry { id: "empty".into(), revision: String::new(), uris: Arc::new(HashSet::new()) },
        ];
        let rows = [("unchanged", "r1"), ("unknown", ""), ("changed", "r4"), ("empty", ""), ("new", "")]
            .into_iter().map(|(id, revision)| (id.into(), revision.into())).collect();
        assert_eq!(membership_refresh_work(rows, &memberships), ["unknown", "changed", "empty", "new"]);
    }

    #[test]
    fn a_deleted_playlist_leaves_every_folder_of_the_tree() {
        let node = |id: &str| LibraryNodeDetail::Playlist { id: id.into() };
        let folder = |id: &str, children| LibraryNodeDetail::Folder { id: id.into(), name: id.into(), children, last_activity: None };
        let mut tree = vec![folder("f", vec![node("a"), folder("nested", vec![node("b"), node("a")])]), node("a")];
        remove_tree_playlist(&mut tree, "a");
        assert_eq!(tree, [folder("f", vec![folder("nested", vec![node("b")])])]);
    }


    fn playing_state(position_ms: u32) -> PlaybackState {
        PlaybackState {
            auth_state: "ready".to_owned(),
            playing: true,
            position_ms,
            duration_ms: 200_000,
            current_index: Some(0),
            current_uri: "spotify:track:a".to_owned(),
            queue: vec![Track::default()].into(),
            ..PlaybackState::default()
        }
    }

    #[test]
    fn position_heartbeats_update_only_the_playhead_scalars_in_place() {
        let mut snapshot = AppState::new(std::path::PathBuf::new());
        snapshot.playback = playing_state(1_000);
        let queue_ptr = snapshot.playback.queue.as_ptr();

        apply_position_heartbeat(
            &mut snapshot,
            PositionHeartbeat {
                position_ms: 3_000,
                duration_ms: 250_000,
            },
        );

        assert_eq!(snapshot.playback.position_ms, 3_000);
        assert_eq!(snapshot.playback.duration_ms, 250_000);
        // The queue is never cloned, compared, or rebuilt: the scalars are
        // written in place over the existing snapshot.
        assert_eq!(
            snapshot.playback.queue.as_ptr(),
            queue_ptr,
            "heartbeat must not touch the queue"
        );
        assert_eq!(snapshot.playback.playing, true);
        assert_eq!(snapshot.playback.current_uri, "spotify:track:a");
        assert_eq!(snapshot.playback.queue, vec![Track::default()].into());
    }

    #[test]
    fn a_minimized_window_hears_no_heartbeats_and_one_projected_playhead_on_restore() {
        let mut snapshot = AppState::new(std::path::PathBuf::new());
        snapshot.playback = playing_state(1_000);
        snapshot.playback.audible_playback_speed = 1.5;
        let start = std::time::Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let beat = |position_ms| PositionHeartbeat { position_ms, duration_ms: 200_000 };
        assert!(forward_position_heartbeat(&mut snapshot, beat(3_000), at(0)));
        assert_eq!(record_window_minimized(&mut snapshot, true, at(100)), None, "minimizing owes nothing");
        assert!(!forward_position_heartbeat(&mut snapshot, beat(5_000), at(2_000)));
        assert!(!forward_position_heartbeat(&mut snapshot, beat(7_000), at(4_000)));
        assert_eq!(snapshot.playback.position_ms, 7_000, "the shell's own snapshot stays current");
        // Restored 1.2 s after the newest withheld beat, at 1.5x.
        assert_eq!(record_window_minimized(&mut snapshot, false, at(5_200)), Some(8_800),
            "the newest withheld beat, projected to now at the audible speed");
        assert_eq!(record_window_minimized(&mut snapshot, false, at(5_300)), None, "once");
        assert!(forward_position_heartbeat(&mut snapshot, beat(9_000), at(6_000)));

        // Paused while minimized: nothing was withheld, so nothing is owed.
        record_window_minimized(&mut snapshot, true, at(7_000));
        assert_eq!(record_window_minimized(&mut snapshot, false, at(60_000)), None);

        // A full state reached the window while it was down: its anchor is
        // exact, and a beat withheld before it is no longer news.
        record_window_minimized(&mut snapshot, true, at(61_000));
        assert!(!forward_position_heartbeat(&mut snapshot, beat(11_000), at(62_000)));
        snapshot.withheld_heartbeat_at = None; // what installing a full state does
        assert_eq!(record_window_minimized(&mut snapshot, false, at(63_000)), None);

        // A held playhead does not run, and none runs past the end.
        record_window_minimized(&mut snapshot, true, at(64_000));
        snapshot.playback.buffering = true;
        assert!(!forward_position_heartbeat(&mut snapshot, beat(12_000), at(65_000)));
        assert_eq!(record_window_minimized(&mut snapshot, false, at(90_000)), Some(12_000));
        record_window_minimized(&mut snapshot, true, at(91_000));
        snapshot.playback.buffering = false;
        assert!(!forward_position_heartbeat(&mut snapshot, beat(199_000), at(92_000)));
        assert_eq!(record_window_minimized(&mut snapshot, false, at(120_000)), Some(200_000));
    }

    /// A volume step reaches the window as a partial `state`: the one key that
    /// changed. That is the shape `applyPlayback` already applies — it copies
    /// whichever keys are present — so the slider's confirmed value updates
    /// without a queue payload, without touching the playing authority and
    /// without re-anchoring the playhead, all of which a full state would do
    /// twenty times a second during a drag.
    #[test]
    fn volume_lines_are_partial_states_and_update_only_the_snapshot_volume() {
        let mut snapshot = AppState::new(std::path::PathBuf::new());
        snapshot.playback = playing_state(1_000);
        let queue_ptr = snapshot.playback.queue.as_ptr();

        apply_volume_line(&mut snapshot, 37);

        assert_eq!(snapshot.playback.volume, 37);
        assert_eq!(
            snapshot.playback.queue.as_ptr(),
            queue_ptr,
            "a volume step must not touch the queue"
        );
        assert_eq!(
            snapshot.playback.position_ms, 1_000,
            "nor the playhead: a volume step carries no position"
        );
        assert_eq!(snapshot.playback.playing, true, "nor the transport intent");
        assert_eq!(
            volume_state_payload(37),
            serde_json::json!({ "volume": 37 }),
            "the event carries one key and nothing else"
        );
    }
}
