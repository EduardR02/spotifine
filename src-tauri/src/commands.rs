//! Tauri command layer: frontend-facing commands plus the background tasks
//! that keep `AppState`, the disk caches, and the frontend events in sync.

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::app::{
    carry_local_fields, clear_cache_directory, compute_cache_stats, data_dir,
    insert_created_playlist, is_followed_playlist, load_account_library_from_disk,
    load_app_settings, load_playlist_tracks_entry, now_secs, order_by_last_activity,
    playlist_detail_from_cache, playlist_qualifies, remove_from_tracks_index, remove_membership,
    remove_playlist_tracks_files, remember_last_account, save_membership, save_playlist_list,
    save_playlist_list_fast, save_playlist_tracks_entry,
    touch_playlist_activity as stamp_playlist_activity, touch_playlist_played, update_app_settings,
    update_app_settings_async, upsert_membership, upsert_playlist, upsert_tracks_index,
    AppSettings, AppState, CacheStatsRead, MembershipEntry, PlaylistListCache,
    PlaylistRefreshOwner, PlaylistTracksEntry, PlaylistTracksIndexEntry, RefreshCause,
    LIBRARY_PAGE_SIZE, LIKED_MEMBERSHIP_ID,
};
use crate::engine_client::{unmark_cached_rows, EngineClient, PositionHeartbeat, RestoreSnapshot, StateLine};
use crate::log;
use crate::media_keys;
use crate::personal_api::{
    Authorization as PersonalAuthorization, PersonalApi,
    Status as PersonalStatus,
};
use crate::playback_router::{Action as PlaybackAction, DeviceDiscovery, PlaybackRouter};
use crate::presentation;
use crate::types::{
    AlbumDetail, AppState as AppStateSnapshot, Artist, ArtistCataloguePageDetail, ArtistDetail, CacheStats, EpisodeDetail, HistoryPageDetail, LibraryNodeDetail, LikedSongsDetail, PlaybackEvent, PlaybackState, Playlist, PlaylistDetail, PlaylistRecommendationsDetail, ProfileDetail, RadioDetail, SearchResult, Show, ShowDetail, SongwriterPlaylist, Track, TrackCreditsDetail, TrackPlaylistRef, TrackWaveform
};
use parking_lot::Mutex;
use spotifine_common::protocol::{LibraryItem, PlaylistRead};
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager, State};

/// The Windows updater exits the process directly after starting the installer.
/// Its hook also runs on launch failure, so only checkpoint there; don't shut
/// down the engine or destroy the windows and updater resource.
#[tauri::command]
pub async fn check_for_update(webview: tauri::Webview) -> Result<Option<Value>, String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = webview.updater_builder();
    #[cfg(windows)]
    let updater = {
        let app = webview.app_handle().clone();
        updater.on_before_exit(move || {
            if let Some(client) = app.try_state::<Arc<EngineClient>>() {
                client.checkpoint_for_update();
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
    selection: spotifine_common::protocol::PlaylistRows<Vec<Track>>,
    index: usize,
    context: String,
    automatic_start: Option<bool>,
) -> Result<Option<crate::playback_router::PlayedPlaylistRow>, String> {
    router
        .play_playlist_row(&app, selection, index, context, automatic_start.unwrap_or(false))
        .await
}

#[tauri::command]
pub async fn preview_track_edit(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    track: Track,
    cuts: Vec<spotifine_common::protocol::TimeRange>,
    loop_range: Option<spotifine_common::protocol::LoopRange>,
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
) -> Result<(), String> {
    router.run(&app, PlaybackAction::AddBatch(tracks, context)).await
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
pub async fn move_queue(
    app: AppHandle,
    router: State<'_, Arc<PlaybackRouter>>,
    from: usize,
    to: usize,
) -> Result<(), String> {
    router.run(&app, PlaybackAction::Move(from, to)).await
}

/// One page of the listening archive. The filter and the order are the
/// engine's to apply: it holds the archive, and the view holds a window.
#[tauri::command]
pub async fn get_history(
    client: State<'_, Arc<EngineClient>>,
    offset: Option<usize>,
    limit: Option<usize>,
    query: Option<String>,
    sort: Option<String>,
) -> Result<HistoryPageDetail, String> {
    Ok(HistoryPageDetail::from(
        client
            .get_history(
                offset.unwrap_or(0),
                limit.unwrap_or_else(spotifine_common::protocol::default_history_page_size),
                query.as_deref().unwrap_or_default(),
                sort.as_deref().unwrap_or("recent"),
            )
            .await?,
    ))
}

#[tauri::command]
pub async fn clear_history(client: State<'_, Arc<EngineClient>>) -> Result<(), String> {
    client.clear_history().await
}

const WAVEFORM_ARTIFACT_HEADER_LEN: usize = 28;
const WAVEFORM_ARTIFACT_VERSION: u16 = 2;
const WAVEFORM_MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
const WAVEFORM_IPC_MAGIC: &[u8; 4] = b"SFWF";

fn read_waveform_artifact_peaks(
    state_dir: &Path,
    file_id: &str,
    expected_duration_ms: u32,
    expected_interval_ms: u16,
    expected_bin_count: u32,
) -> Result<Vec<u8>, String> {
    if file_id.is_empty()
        || file_id.len() > 64
        || !file_id.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("waveform artifact key is invalid".to_owned());
    }
    let path = state_dir
        .join("waveforms")
        .join("v1")
        .join(format!("{file_id}.wfm"));
    let bytes = std::fs::read(&path)
        .map_err(|error| format!("could not read waveform cache artifact: {error}"))?;
    if bytes.len() < WAVEFORM_ARTIFACT_HEADER_LEN || bytes.len() > WAVEFORM_MAX_ARTIFACT_BYTES {
        return Err("waveform cache artifact has an invalid size".to_owned());
    }
    let le_u16 = |slice: &[u8]| u16::from_le_bytes([slice[0], slice[1]]);
    let le_u32 = |slice: &[u8]| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
    if &bytes[0..4] != b"WFM1"
        || le_u16(&bytes[4..6]) != WAVEFORM_ARTIFACT_VERSION
        || usize::from(le_u16(&bytes[6..8])) != WAVEFORM_ARTIFACT_HEADER_LEN
    {
        return Err("waveform cache artifact header is invalid".to_owned());
    }
    let duration_ms = le_u32(&bytes[8..12]);
    let interval_ms = le_u16(&bytes[12..14]);
    let reserved = le_u16(&bytes[14..16]);
    let stored_bins = le_u32(&bytes[16..20]);
    let payload_len = usize::try_from(le_u32(&bytes[20..24]))
        .map_err(|_| "waveform payload length overflowed".to_owned())?;
    let expected_payload_len = usize::try_from(expected_bin_count)
        .ok()
        .and_then(|bins| bins.checked_mul(4))
        .ok_or_else(|| "waveform bin count overflowed".to_owned())?;
    if duration_ms != expected_duration_ms
        || interval_ms != expected_interval_ms
        || reserved != 0
        || stored_bins != expected_bin_count
        || payload_len != expected_payload_len
        || WAVEFORM_ARTIFACT_HEADER_LEN + payload_len != bytes.len()
    {
        return Err("waveform cache artifact metadata does not match".to_owned());
    }
    Ok(bytes[WAVEFORM_ARTIFACT_HEADER_LEN..].to_vec())
}

fn encode_waveform_ipc_frame(waveform: &TrackWaveform, peaks: &[u8]) -> Result<Vec<u8>, String> {
    let expected_len = usize::try_from(waveform.bin_count)
        .ok()
        .and_then(|bins| bins.checked_mul(4))
        .ok_or_else(|| "waveform bin count overflowed".to_owned())?;
    if peaks.len() != expected_len {
        return Err("waveform peak buffer length mismatch".to_owned());
    }
    let track_id_bytes = waveform.track_id.as_bytes();
    let track_id_len = u16::try_from(track_id_bytes.len())
        .map_err(|_| "waveform track id is too long".to_owned())?;
    let header_unaligned = 16 + track_id_bytes.len();
    let peaks_offset = (header_unaligned + 3) & !3;
    let mut frame = Vec::with_capacity(peaks_offset + peaks.len());
    frame.extend_from_slice(WAVEFORM_IPC_MAGIC);
    frame.extend_from_slice(&waveform.duration_ms.to_le_bytes());
    frame.extend_from_slice(&waveform.bin_count.to_le_bytes());
    frame.extend_from_slice(&waveform.interval_ms.to_le_bytes());
    frame.extend_from_slice(&track_id_len.to_le_bytes());
    frame.extend_from_slice(track_id_bytes);
    frame.resize(peaks_offset, 0);
    frame.extend_from_slice(peaks);
    Ok(frame)
}

#[tauri::command]
pub async fn get_track_waveform(
    client: State<'_, Arc<EngineClient>>,
    track_id: String,
) -> Result<tauri::ipc::Response, String> {
    let waveform = client.get_track_waveform(&track_id).await?;
    let state_dir = client.state_dir().to_path_buf();
    let frame = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let peaks = if let Some(file_id) = waveform.file_id.as_deref() {
            read_waveform_artifact_peaks(
                &state_dir,
                file_id,
                waveform.duration_ms,
                waveform.interval_ms,
                waveform.bin_count,
            )?
        } else {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD
                .decode(&waveform.peaks_base64)
                .map_err(|error| format!("invalid waveform base64 payload: {error}"))?
        };
        encode_waveform_ipc_frame(&waveform, &peaks)
    })
    .await
    .map_err(|error| format!("waveform IPC worker failed: {error}"))??;
    Ok(tauri::ipc::Response::new(frame))
}

#[tauri::command]
pub async fn cancel_track_waveform(
    client: State<'_, Arc<EngineClient>>,
    track_id: String,
) -> Result<(), String> {
    client.cancel_track_waveform(&track_id).await
}

#[tauri::command]
pub async fn get_track_edit(
    client: State<'_, Arc<EngineClient>>,
    track_id: String,
    playlist_id: Option<String>,
) -> Result<spotifine_common::protocol::TrackEditStatus, String> {
    client
        .track_edit_status(&track_id, playlist_id.as_deref())
        .await
}

#[tauri::command]
pub async fn save_track_edit(
    client: State<'_, Arc<EngineClient>>,
    track_id: String,
    duration_ms: u32,
    cuts: Vec<spotifine_common::protocol::TimeRange>,
    loop_range: Option<spotifine_common::protocol::LoopRange>,
) -> Result<spotifine_common::protocol::TrackEditDefinition, String> {
    client
        .save_track_edit(&track_id, duration_ms, &cuts, loop_range)
        .await
}

#[tauri::command]
pub async fn delete_track_edit(
    client: State<'_, Arc<EngineClient>>,
    track_id: String,
) -> Result<(), String> {
    client.delete_track_edit(&track_id).await
}

#[tauri::command]
pub async fn set_playlist_track_edit_enabled(
    client: State<'_, Arc<EngineClient>>,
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
    client: State<'_, Arc<EngineClient>>,
    playlist_id: String,
    track_id: String,
    excluded: bool,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    client.set_playlist_track_excluded(&playlist_id, &track_id, excluded).await?;
    record_playlist_edit(&app, &playlist_id, account_generation).await?;
    spawn_refresh_playlist(app.clone(), playlist_id, RefreshCause::Edit);
    // The exclusion is saved. A Spotify device that could not take the new
    // order is the router's to report and retry; it is not a failed save.
    router.eligibility_changed(&app).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Browse commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn search(
    client: State<'_, Arc<EngineClient>>,
    query: String,
    limit: Option<usize>,
) -> Result<SearchResult, String> {
    let limit = limit.unwrap_or(10).clamp(1, 50);
    let browse = client.browse_search(&query, limit).await?;
    Ok(SearchResult::from(browse))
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

/// Opens a followed playlist from the per-playlist disk cache on demand and
/// refreshes it in the background; otherwise fetches from the engine. Public
/// playlist entries deliberately carry tracks only in the bounded cache, not
/// library metadata, so serving one as a followed-cache hit would blank its
/// name/owner/cover.
#[tauri::command]
pub async fn browse_playlist(
    app: AppHandle,
    state: State<'_, Mutex<AppState>>,
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<PlaylistDetail, String> {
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
                client.reconcile_cached_rows(Arc::make_mut(&mut entry.tracks), cache_generation);
                let mut guard = state.lock();
                if library_generation_is_current(&guard, generation)
                    && guard.playlist_read_is_current(&id, playlist_generation)
                    && is_followed_playlist(&guard.playlists, &id)
                {
                    guard.active_tracks = Some(entry.clone());
                    Some(((generation, playlist_generation), playlist_detail_from_cache(&guard, entry)))
                } else {
                    let exists = guard.playlists.iter().any(|playlist| playlist.id == id);
                    return Err(if exists {
                        "playlist detail request was superseded by a newer library generation".to_owned()
                    } else {
                        "playlist not found".to_owned()
                    });
                }
            } else {
                None
            }
        }
        CacheLookup::Miss => None,
    };
    if let Some(((generation, playlist_generation), detail)) = cached {
        let current = {
            let guard = state.lock();
            library_generation_is_current(&guard, generation)
                && guard.playlist_read_is_current(&id, playlist_generation)
        };
        if !current {
            let exists = state
                .lock()
                .playlists
                .iter()
                .any(|playlist| playlist.id == id);
            return Err(if exists {
                "playlist detail request was superseded by a newer library generation".to_owned()
            } else {
                "playlist not found".to_owned()
            });
        }
        spawn_refresh_playlist(app, id, RefreshCause::Reopen);
        return Ok(detail);
    }
    // No rows are held here, so the read is always a full one.
    let PlaylistFetched::Changed(mut result) = fetch_playlist(&app, &state, &client, &id, None, false).await? else {
        return Err("the engine vouched for rows that were never offered".to_owned());
    };
    let current = {
        let guard = state.lock();
        result.applied && library_generation_is_current(&guard, result.generation)
            && guard.playlist_read_is_current(&id, result.playlist_generation)
    };
    if current {
        client.reconcile_cached_rows(Arc::make_mut(&mut result.detail.tracks), result.cache_generation);
        Ok(result.detail)
    } else {
        let exists = state
            .lock()
            .playlists
            .iter()
            .any(|playlist| playlist.id == id);
        Err(if exists {
            "playlist detail request was superseded by a newer library generation".to_owned()
        } else {
            "playlist not found".to_owned()
        })
    }
}

#[tauri::command]
pub async fn browse_radio(
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<RadioDetail, String> {
    Ok(client.browse_radio(&id).await?.into())
}

/// Optional and strictly on-demand: this command is never called from
/// `browse_playlist`, cached, emitted, or allowed to affect playback state.
#[tauri::command]
pub async fn browse_playlist_recommendations(
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<PlaylistRecommendationsDetail, String> {
    Ok(client.browse_playlist_recommendations(&id).await?.into())
}

#[tauri::command]
pub async fn browse_track(
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<Track, String> {
    Ok(client.browse_track(&id).await?.into())
}

#[tauri::command]
pub async fn browse_album(
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<AlbumDetail, String> {
    Ok(AlbumDetail::from(client.browse_album(&id).await?))
}

#[tauri::command]
pub async fn browse_artist(
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<ArtistDetail, String> {
    Ok(ArtistDetail::from(client.browse_artist(&id).await?))
}

#[tauri::command]
pub async fn browse_artist_songwriter(
    client: State<'_, Arc<EngineClient>>,
    id: String,
    name: String,
) -> Result<Option<SongwriterPlaylist>, String> {
    Ok(client
        .browse_artist_songwriter(&id, &name)
        .await?
        .map(SongwriterPlaylist::from))
}

#[tauri::command]
pub async fn browse_artist_catalogue(
    client: State<'_, Arc<EngineClient>>,
    id: String,
    release_types: Option<Vec<String>>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<ArtistCataloguePageDetail, String> {
    Ok(ArtistCataloguePageDetail::from(
        client
            .browse_artist_catalogue(
                &id,
                release_types.as_deref().unwrap_or_default(),
                offset.unwrap_or(0),
                limit.unwrap_or(4).clamp(1, 7),
            )
            .await?,
    ))
}

#[tauri::command]
pub async fn browse_liked_songs(
    client: State<'_, Arc<EngineClient>>,
    cursor: Option<String>,
) -> Result<LikedSongsDetail, String> {
    Ok(LikedSongsDetail::from(
        client.browse_liked_songs(cursor.as_deref()).await?,
    ))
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
pub async fn browse_show(webview: tauri::Webview, client: State<'_, Arc<EngineClient>>, id: String) -> Result<ShowDetail, String> {
    let generation = library_account_generation(webview.app_handle());
    let header = client.browse_show(&id).await?;
    webview.state::<Mutex<AppState>>().lock().check_account_generation(generation)?;
    let episode_count = header.episode_ids.len();
    let rid = webview.resources_table().add(OpenShow {
        id, generation, episode_ids: header.episode_ids, rows: Default::default(), search: Default::default(),
    });
    Ok(ShowDetail { show: header.show.into(), episode_count, rid })
}

#[tauri::command]
pub async fn show_episode_index(webview: tauri::Webview, client: State<'_, Arc<EngineClient>>, rid: u32) -> Result<tauri::ipc::Response, String> {
    let page = open_show(&webview, rid)?;
    let rows = page.rows.get_or_try_init(|| async {
        let mut rows = Vec::with_capacity(page.episode_ids.len());
        // Each command owns one network batch. Leaving the page stops the
        // walk before the next batch, rather than running through the archive.
        for ids in page.episode_ids.chunks(spotifine_common::protocol::METADATA_BATCH_SIZE) {
            open_show(&webview, rid)?;
            rows.extend(client.browse_show_episodes(&page.id, ids).await?);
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
pub async fn browse_episode(client: State<'_, Arc<EngineClient>>, id: String) -> Result<EpisodeDetail, String> {
    client.browse_episode(&id).await.map(EpisodeDetail::from)
}

#[tauri::command]
pub async fn browse_profile(
    client: State<'_, Arc<EngineClient>>,
    state: State<'_, Mutex<AppState>>,
    username: String,
) -> Result<ProfileDetail, String> {
    // The account's own profile is its name, picture and playlists.
    if presentation::active() && username == state.lock().me_id {
        return Err(presentation::REFUSAL.to_owned());
    }
    let known_playlists = ProfileDetail::library_artwork_refs(&state.lock().playlists);
    let mut profile = ProfileDetail::from(client.browse_profile(&username, &known_playlists).await?);
    profile.enrich_library_metadata(&state.lock().playlists);
    Ok(profile)
}

/// Visible rootlist rows reuse the profile header resolver. This needs only the
/// playback login, not a personal Web API grant, and never browses full tracks.
/// The covers are returned only, never emitted: the caller that asked patches
/// the rows itself.
#[tauri::command]
pub async fn hydrate_library_covers(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    state: State<'_, Mutex<AppState>>,
    ids: Vec<String>,
) -> Result<Vec<Playlist>, String> {
    if ids.len() > 32 {
        return Err("at most 32 visible playlist covers may be requested at once".to_owned());
    }
    let (generation, references) = {
        let guard = state.lock();
        let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let references: Vec<_> = guard.playlists.iter()
            .filter(|playlist| wanted.contains(playlist.id.as_str()))
            .map(Playlist::artwork_ref).collect();
        (guard.library_generation, references)
    };
    if references.is_empty() {
        return Ok(Vec::new());
    }
    let resolved = client.browse_playlist_covers(&references).await?;
    let (schedule_flush, account_generation, summaries) = {
        let mut guard = state.lock();
        if !library_generation_is_current(&guard, generation) {
            return Ok(Vec::new());
        }
        let by_id: std::collections::HashMap<_, _> = resolved.iter()
            .map(|playlist| (playlist.id.as_str(), playlist)).collect();
        let mut summaries = Vec::new();
        let mut changed = false;
        for playlist in &mut guard.playlists {
            let Some(metadata) = by_id.get(playlist.id.as_str()) else { continue };
            // A full browse or rootlist update may have supplied newer artwork
            // while this header was in flight. Hydration fills gaps only.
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
        // Coalesce rapid scroll-driven cover hydration batches into one fast
        // atomic write instead of firing an fsync per 32-playlist batch.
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

/// Songwriter/producer/performer credits for one track.
///
/// Returned only, never emitted: credits are opened for one track at a time
/// from an overflow menu, so the caller that asked is the only consumer and a
/// broadcast would just be a second copy of the payload crossing IPC.
///
/// One ~1 KB request per invocation, and nothing prefetches it — this is the
/// only endpoint here whose cost scales per track rather than per page, so it
/// must stay strictly on demand.
#[tauri::command]
pub async fn browse_track_credits(
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<TrackCreditsDetail, String> {
    Ok(TrackCreditsDetail::from(
        client.browse_track_credits(&id).await?,
    ))
}

/// Resolves one official Spotify Canvas video for the currently playing track.
/// The engine caches positive/negative answers in memory; errors stay errors so
/// a later panel open can retry without inventing a fallback URL.
#[tauri::command]
pub async fn browse_canvas(
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<Option<spotifine_common::protocol::Canvas>, String> {
    client.browse_canvas(&id).await
}

/// Turns Canvas on for the account, as the official "Videos and Canvas"
/// setting does, when the account has it off. Asked for only when the
/// listener turns Canvas on in Settings; turning it off stays local.
#[tauri::command]
pub async fn enable_account_canvas(client: State<'_, Arc<EngineClient>>) -> Result<bool, String> {
    client.enable_account_canvas().await
}

// ---------------------------------------------------------------------------
// Follow commands
// ---------------------------------------------------------------------------

/// Every artist the signed-in account follows. Read-only: this app has no way
/// to change who you follow — the engine's `follow` module records why — so
/// the rail shows the collection and the official client edits it.
///
/// Deliberately uncached. The rail asks for it the first time the library
/// switches to artists, and following is mutable from every other Spotify
/// client, so a stale list held on disk would be a worse answer than a round
/// trip nobody pays for unless they look.
#[tauri::command]
pub async fn browse_followed_artists(
    client: State<'_, Arc<EngineClient>>,
) -> Result<Vec<Artist>, String> {
    if let Some(presentation) = presentation::get() {
        return presentation.artists(&client).await;
    }
    Ok(client
        .browse_followed_artists()
        .await?
        .into_iter()
        .map(Artist::from)
        .collect())
}

/// Every podcast the account follows, newest first. Read through the engine
/// from Spotify's collection service, so it needs no developer app; like the
/// followed artists it is uncached and asked for only when the rail opens its
/// Podcasts tab.
#[tauri::command]
pub async fn browse_saved_shows(
    client: State<'_, Arc<EngineClient>>,
) -> Result<Vec<Show>, String> {
    // A presentation library holds no podcasts.
    if presentation::active() {
        return Ok(Vec::new());
    }
    Ok(client
        .browse_saved_shows()
        .await?
        .into_iter()
        .map(Show::from)
        .collect())
}

// ---------------------------------------------------------------------------
// Playlist edit commands
// ---------------------------------------------------------------------------

/// Creates a playlist and installs it at the head of the library immediately.
///
/// The engine already answers with a fully populated reference — the name is
/// the one we just posted — so nothing here waits on the rootlist to learn
/// it. Installing the row before the refresh is what keeps the caller's
/// optimistic insert and the refresh's answer in agreement: the stamp put on
/// it here survives the refetch via `carry_local_fields`, so the row does not
/// appear on top and then sink a second later when the rootlist event lands.
#[tauri::command]
pub async fn create_playlist(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    name: String,
) -> Result<Playlist, String> {
    let account_generation = library_account_generation(&app);
    let reference = client.create_playlist(&name).await?;
    let playlist = commit_library_edit(&app, account_generation, |guard| {
        insert_created_playlist(&mut guard.playlists, Playlist::from(&reference), now_secs())
    }).await?;
    spawn_refresh_library(app);
    Ok(playlist)
}

#[tauri::command]
pub async fn rename_playlist(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    id: String,
    name: String,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    client.rename_playlist(&id, &name).await?;
    commit_library_edit(&app, account_generation, |guard| {
        guard.record_playlist_rename(&id, &name);
    }).await?;
    spawn_refresh_library(app);
    Ok(())
}

/// Deletes a playlist you made, or removes someone else's from your library:
/// on the wire both are the same rootlist REM, which is all the official
/// client sends for either.
#[tauri::command]
pub async fn delete_playlist(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    client.delete_playlist(&id).await?;
    forget_library_playlists(&app, account_generation, |tree| {
        remove_tree_playlist(tree, &id);
        vec![id.clone()]
    }).await?;
    spawn_refresh_library(app);
    Ok(())
}

/// Drops playlists that just left the library from every local store in one
/// critical section, together with the tree edit that removed them (which
/// answers with their ids), and puts all of it on disk before a concurrent
/// older refresh can persist — or the removed rows reappear on the next
/// start.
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
        guard.finish_library_import()?;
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
        // The index must forget the container in the same critical section,
        // or the next lookup could still light the mark for a playlist that
        // no longer exists.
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

async fn record_playlist_edit(app: &AppHandle, id: &str, account_generation: u64) -> Result<(), String> {
    let state = app.state::<Mutex<AppState>>();
    wait_account_disk_load(&state).await;
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, remove) = {
        let mut guard = state.lock();
        guard.check_account_generation(account_generation)?;
        let changed = guard.record_playlist_edit(id);
        (guard.library_dir(), changed.then(|| (id.to_owned(), guard.tracks_index.clone())))
    };
    if let Some((removed_id, index)) = remove {
        let _ = tokio::task::spawn_blocking(move || {
            remove_playlist_tracks_files(&dir, &[removed_id], &index);
        })
        .await;
    }
    Ok(())
}

fn library_account_generation(app: &AppHandle) -> u64 {
    app.state::<Mutex<AppState>>().lock().account_generation
}

/// Writes a landed library edit into the shell's copy and to disk at once,
/// fenced like a delete: a rootlist read that was already in flight predates
/// the edit and must not install over it. The refresh that follows brings
/// the account's own answer.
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
        guard.finish_library_import()?;
        guard.library_generation = guard.library_generation.wrapping_add(1);
        let result = edit(&mut guard);
        (guard.library_dir(), library_list_cache(&guard), result)
    };
    let _ = tokio::task::spawn_blocking(move || save_playlist_list(&dir, &cache)).await;
    Ok(result)
}

/// Puts someone else's playlist back in your library, at the top, and
/// answers with the library row. The row is the one the playlist's page
/// already holds; following it is library activity, so it is stamped the way
/// a created playlist is and the next refresh keeps it first.
#[tauri::command]
pub async fn follow_playlist(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    playlist: Playlist,
) -> Result<Playlist, String> {
    let account_generation = library_account_generation(&app);
    client.follow_playlist(&playlist.id).await?;
    let row = commit_library_edit(&app, account_generation, |guard| {
        insert_created_playlist(&mut guard.playlists, playlist, now_secs())
    }).await?;
    spawn_refresh_library(app);
    Ok(row)
}

/// Creates an empty folder first in the library, or first in `parent`, and
/// answers with the folder as the tree holds it.
#[tauri::command]
pub async fn create_folder(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    name: String,
    parent: Option<String>,
) -> Result<LibraryNodeDetail, String> {
    let account_generation = library_account_generation(&app);
    let name = name.trim().to_owned();
    let id = client.create_folder(&name, parent.as_deref()).await?;
    let folder = LibraryNodeDetail::Folder {
        id,
        name,
        children: Vec::new(),
        last_activity: Some(now_secs()),
    };
    commit_library_edit(&app, account_generation, |guard| {
        LibraryNodeDetail::insert_first(&mut guard.playlist_tree, parent.as_deref(), folder.clone());
    }).await?;
    spawn_refresh_library(app);
    Ok(folder)
}

#[tauri::command]
pub async fn rename_folder(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    id: String,
    name: String,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    let name = name.trim().to_owned();
    client.rename_folder(&id, &name).await?;
    commit_library_edit(&app, account_generation, |guard| {
        if let Some(LibraryNodeDetail::Folder { name: current, .. }) =
            LibraryNodeDetail::folder_mut(&mut guard.playlist_tree, &id)
        {
            *current = name;
        }
    }).await?;
    spawn_refresh_library(app);
    Ok(())
}

/// Deletes a folder and everything in it, as the official client does: the
/// playlists inside leave the library with it.
#[tauri::command]
pub async fn delete_folder(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    id: String,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    client.delete_folder(&id).await?;
    forget_library_playlists(&app, account_generation, |tree| {
        let mut inside = Vec::new();
        if let Some(folder) = LibraryNodeDetail::take(tree, &LibraryItem::Folder { id }) {
            folder.playlist_ids(&mut inside);
        }
        inside
    }).await?;
    spawn_refresh_library(app);
    Ok(())
}

/// Moves a playlist or a folder to the top of `folder`, or out of every
/// folder when there is none.
#[tauri::command]
pub async fn move_library_item(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    item: LibraryItem,
    folder: Option<String>,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    client.move_library_item(&item, folder.as_deref()).await?;
    commit_library_edit(&app, account_generation, |guard| {
        LibraryNodeDetail::move_to(&mut guard.playlist_tree, &item, folder.as_deref());
    }).await?;
    spawn_refresh_library(app);
    Ok(())
}

#[tauri::command]
pub async fn add_playlist_tracks(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    id: String,
    uris: Vec<String>,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    client.add_playlist_tracks(&id, &uris).await?;
    record_playlist_edit(&app, &id, account_generation).await?;
    spawn_refresh_playlist(app, id, RefreshCause::Edit);
    Ok(())
}

#[tauri::command]
pub async fn remove_playlist_tracks(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    id: String,
    uris: Vec<String>,
    expected_snapshot_id: Option<String>,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    client.remove_playlist_tracks(&id, &uris, expected_snapshot_id.as_deref()).await?;
    record_playlist_edit(&app, &id, account_generation).await?;
    spawn_refresh_playlist(app, id, RefreshCause::Edit);
    Ok(())
}

#[tauri::command]
pub async fn reorder_playlist_tracks(
    app: AppHandle,
    client: State<'_, Arc<EngineClient>>,
    id: String,
    from: usize,
    to: usize,
    row_count: usize,
) -> Result<(), String> {
    let account_generation = library_account_generation(&app);
    client.reorder_playlist_tracks(&id, from, to, row_count).await?;
    record_playlist_edit(&app, &id, account_generation).await?;
    spawn_refresh_playlist(app, id, RefreshCause::Edit);
    Ok(())
}

// ---------------------------------------------------------------------------
// Session commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn login(client: State<'_, Arc<EngineClient>>) -> Result<(), String> {
    client.login().await
}

/// Persists the volume-normalisation preference and applies it to the live
/// engine. The preference is saved first: if the engine request fails (engine
/// momentarily down), the supervisor respawns it with the saved flag, so the
/// setting converges either way — but the UI still hears about the failure.
#[tauri::command]
pub async fn set_normalisation(
    client: State<'_, Arc<EngineClient>>,
    enabled: bool,
) -> Result<AppSettings, String> {
    let settings = update_app_settings_async(move |settings| settings.normalisation = enabled).await?;
    client.set_normalisation(enabled).await?;
    Ok(settings)
}

#[derive(serde::Serialize)]
pub struct ListeningPreferenceUpdate {
    settings: AppSettings,
    apply_error: Option<String>,
}

/// Saves the listening preference and applies it without rebuilding playback.
#[tauri::command]
pub async fn set_spotify_listening_enabled(
    client: State<'_, Arc<EngineClient>>,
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
    client: State<'_, Arc<EngineClient>>,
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
    client: State<'_, Arc<EngineClient>>,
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
    // A cache selected during held playback restoration must not be paired
    // with the previous account's still-published transport identity.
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

/// The name a presentation run shows for the account, or nothing in an
/// ordinary run. The window asks once, before it applies any identity.
#[tauri::command]
pub fn get_presentation() -> Option<String> {
    presentation::get().map(|presentation| presentation.name.clone())
}

/// Records that a successful playback started *from* playlist `id`.
///
/// The frontend calls this because only it knows the answer. A play command
/// carries track URIs, and the same track sits in any number of playlists, so
/// the backend cannot infer the source. `touch_playlist` updates both
/// `last_played` (Home listening history) and `last_activity` (library order).
///
/// Browsing or editing a playlist deliberately does not count as playback.
#[tauri::command]
pub async fn touch_playlist(state: State<'_, Mutex<AppState>>, id: String) -> Result<(), String> {
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, cache) = {
        let mut guard = state.lock();
        if !touch_playlist_played(&mut guard.playlists, &id, now_secs()) {
            // Playback started somewhere that is not a followed playlist (an
            // album, an artist page): no local timestamp should be invented.
            return Ok(());
        }
        (guard.library_dir(), library_list_cache(&guard))
    };
    let _ = tokio::task::spawn_blocking(move || save_playlist_list(&dir, &cache)).await;
    Ok(())
}

/// Records a successful add-to-playlist for playlist `id`.
///
/// This is intentionally separate from [`touch_playlist`]: adding a track
/// promotes sidebar/library activity but must not create a Home
/// "Recently played" item. Failed add commands never reach this command.
#[tauri::command]
pub async fn touch_playlist_activity(
    state: State<'_, Mutex<AppState>>,
    id: String,
) -> Result<(), String> {
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, cache) = {
        let mut guard = state.lock();
        if !stamp_playlist_activity(&mut guard.playlists, &id, now_secs()) {
            return Ok(());
        }
        (guard.library_dir(), library_list_cache(&guard))
    };
    let _ = tokio::task::spawn_blocking(move || save_playlist_list(&dir, &cache)).await;
    Ok(())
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
pub async fn set_audio_cache_limit(mb: u64) -> Result<AppSettings, String> {
    if !matches!(mb, 0 | 1024 | 2048 | 4096 | 8192) {
        return Err("audio cache limit must be 1, 2, 4, or 8 GiB, or unlimited".to_owned());
    }
    update_app_settings_async(move |settings| settings.audio_cache_limit_mb = mb).await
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

/// File count and total bytes of the audio cache and the cover cache.
///
/// Two guards keep a Settings visit from costing anything noticeable. The
/// walk runs on the blocking pool, so counting thousands of files never
/// occupies an async worker (and never the UI thread, which only ever awaits
/// the IPC reply); and the result is memoised for [`CACHE_STATS_TTL_SECS`],
/// so a Settings page that re-invokes on every render still walks the disk at
/// most once a minute.
#[tauri::command]
pub async fn get_cache_stats(state: State<'_, Mutex<AppState>>) -> Result<CacheStats, String> {
    measure_caches(&state, scan_caches).await
}

async fn scan_caches() -> Result<CacheStats, String> {
    tauri::async_runtime::spawn_blocking(compute_cache_stats)
        .await
        .map_err(|error| format!("could not measure the caches: {error}"))
}

/// Register before inspecting metadata so a clear completing between the
/// inspection and await cannot strand a reader. A superseded scan retries
/// against the current generation; it must not return its old payload either.
async fn measure_caches<F, Fut>(state: &Mutex<AppState>, mut scan: F) -> Result<CacheStats, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<CacheStats, String>>,
{
    let changed = state.lock().cache_stats.changed.clone();
    loop {
        let notified = changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let read = state.lock().cache_stats.read(now_secs());
        let generation = match read {
            CacheStatsRead::Fresh(stats) => return Ok(stats),
            CacheStatsRead::Scan(generation) => generation,
            CacheStatsRead::Clearing => {
                notified.await;
                continue;
            }
        };
        let stats = scan().await?;
        if let Some(stats) = state.lock().cache_stats.publish(generation, now_secs(), stats) {
            return Ok(stats);
        }
    }
}

async fn clear_and_measure_caches<F, S, Fut>(
    state: &Mutex<AppState>,
    clear: F,
    scan: S,
) -> Result<CacheStats, String>
where
    F: Future<Output = Result<(), String>>,
    S: FnMut() -> Fut,
    Fut: Future<Output = Result<CacheStats, String>>,
{
    state.lock().cache_stats.begin_clear();
    let result = clear.await;
    // Failures can leave partially deleted directories. Invalidate the old
    // memo on either outcome and only report measured, never assumed, sizes.
    state.lock().cache_stats.finish_clear();
    result?;
    measure_caches(state, scan).await
}

/// Clears one cache after an explicit Settings confirmation. Clearing audio
/// first stops playback and empties the queue so no decoder/download task can
/// keep a cache file open while Windows removes it. Credentials, volume,
/// playlist metadata, and diagnostic logs are outside both target directories.
#[tauri::command]
pub async fn clear_cache(
    app: AppHandle,
    kind: String,
    client: State<'_, Arc<EngineClient>>,
) -> Result<CacheStats, String> {
    if !matches!(kind.as_str(), "audio" | "covers") {
        return Err("cache kind must be 'audio' or 'covers'".to_owned());
    }
    let client = client.inner().clone();
    // Dropping the IPC waiter must not retire ownership while an engine ACK
    // or blocking directory removal is still outstanding. The owned task
    // survives that cancellation and completes the generation fence.
    tauri::async_runtime::spawn(async move {
        let state = app.state::<Mutex<AppState>>();
        clear_and_measure_caches(&state, async move {
            match kind.as_str() {
                "audio" => {
                    // Native retirement, producer fencing and durable deletion
                    // still complete before the engine acknowledges.
                    client.clear_audio_cache().await
                }
                _ => {
                    let root = data_dir().join("covers");
                    let result = tauri::async_runtime::spawn_blocking(move || clear_cache_directory(&root, &[]))
                        .await
                        .map_err(|error| format!("could not clear the covers cache: {error}"))?;
                    crate::covers::reset_cache_size_estimate(result.is_ok());
                    result
                }
            }
        }, scan_caches).await
    }).await.map_err(|error| format!("could not complete cache clearing: {error}"))?
}

// ---------------------------------------------------------------------------
// Background tasks
// ---------------------------------------------------------------------------

fn apply_cached_ids(snapshot: &mut AppState, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    // The rows are shared with the engine client's copies; only a mark that
    // actually changes pays for a private copy.
    let queue = &mut snapshot.playback.queue;
    if queue.iter().any(|track| !track.cached && ids.contains(track.id.as_str())) {
        for track in Arc::make_mut(queue) {
            track.cached |= ids.contains(track.id.as_str());
        }
    }
    if let Some(entry) = snapshot.active_tracks.as_mut() {
        if entry.tracks.iter().any(|track| !track.cached && ids.contains(track.id.as_str())) {
            for track in Arc::make_mut(&mut entry.tracks) {
                track.cached |= ids.contains(track.id.as_str());
            }
        }
    }
}

fn apply_uncached_ids(snapshot: &mut AppState, ids: &[String]) {
    if ids.is_empty() { return; }
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let queue = &mut snapshot.playback.queue;
    if queue.iter().any(|track| track.cached && ids.contains(track.id.as_str())) {
        for track in Arc::make_mut(queue) {
            if ids.contains(track.id.as_str()) { track.cached = false; }
        }
    }
    if let Some(entry) = snapshot.active_tracks.as_mut() {
        if entry.tracks.iter().any(|track| track.cached && ids.contains(track.id.as_str())) {
            for track in Arc::make_mut(&mut entry.tracks) {
                if ids.contains(track.id.as_str()) { track.cached = false; }
            }
        }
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

/// Applies a scalar position heartbeat to the shared snapshot: only the two
/// playhead scalars change, in place. The engine already distinguishes
/// heartbeats from real changes, so this never clones or compares the
/// queue — the cost is O(1) in queue length. Full states replace the whole
/// snapshot as before.
fn apply_position_heartbeat(snapshot: &mut AppState, heartbeat: PositionHeartbeat) {
    snapshot.playback.position_ms = heartbeat.position_ms;
    snapshot.playback.duration_ms = heartbeat.duration_ms;
}

/// Applies a scalar volume line to the shared snapshot: the one number, in
/// place, with the queue and the playhead untouched — `get_state`/`status`
/// then report the volume the engine actually has.
fn apply_volume_line(snapshot: &mut AppState, volume: u8) {
    snapshot.playback.volume = volume;
}

/// The window's event for a scalar volume line: a partial `state` carrying the
/// one key that changed.
///
/// The frontend's `applyPlayback` applies whatever keys are present, so this
/// reaches the slider's confirmed value without a queue payload, without
/// touching the playing authority and without re-anchoring the playhead —
/// which is what the full-state path there is for. A full state remains what a
/// real transport change emits.
fn volume_state_payload(volume: u8) -> Value {
    json!({ "volume": volume })
}

/// A failed restore may re-arm its plan immediately, but a ready state must
/// not start the next attempt until the returned backoff expires. The
/// consumer continues to receive scalar and lifecycle lines in the meantime.
#[derive(Default)]
struct RestoreRetry {
    deadline: Option<tokio::time::Instant>,
    generation: u64,
    username: String,
}

impl RestoreRetry {
    fn schedule(
        &mut self,
        delay: Duration,
        now: tokio::time::Instant,
        generation: u64,
        username: &str,
    ) {
        self.deadline = Some(now + delay);
        self.generation = generation;
        self.username.clear();
        self.username.push_str(username);
    }

    fn waiting(&self, now: tokio::time::Instant) -> bool {
        self.deadline.is_some_and(|deadline| now < deadline)
    }

    fn take_due(&mut self, now: tokio::time::Instant) -> Option<(u64, String)> {
        if self.waiting(now) {
            return None;
        }
        self.deadline.take()?;
        Some((self.generation, std::mem::take(&mut self.username)))
    }

    fn cancel(&mut self) {
        self.deadline = None;
        self.username.clear();
    }
}

fn request_restore_state(client: Arc<EngineClient>) {
    tauri::async_runtime::spawn(async move {
        if let Err(error) = client.status().await {
            log::warn(&format!(
                "could not re-request engine state for restore: {error}"
            ));
        }
    });
}

fn restore_frame_is_publishable(settled: &mut Option<PlaybackState>, state: &PlaybackState) -> bool {
    let Some(target) = settled.as_ref() else { return true; };
    if state.auth_state == "ready" && state != target { return false; }
    *settled = None;
    true
}

async fn run_restore_attempt(
    app: &AppHandle,
    client: &Arc<EngineClient>,
    snapshot: &RestoreSnapshot,
    generation: u64,
    username: &str,
    restore_retry: &mut RestoreRetry,
    restore_error: &mut Option<(String, String)>,
) -> Option<PlaybackState> {
    let result = async {
        restore_playback(client, snapshot).await?;
        // Replies precede their state lines. A subsequent scalar-free command
        // is the wire barrier proving every restore state has reached the reader.
        client.queue_metadata(None).await?;
        client.complete_pending_restore(generation)
            .ok_or_else(|| "the engine changed session before restoration settled".to_owned())
    }.await;
    let error = match result {
        Ok(state) => return Some(state),
        Err(error) => error,
    };
    log::warn(&format!("could not restore playback: {error}"));
    match client.retry_pending_restore_for_generation(generation) {
        Ok(Some(delay)) => {
            restore_retry.schedule(delay, tokio::time::Instant::now(), generation, username);
        }
        Ok(None) => {
            let message = format!("could not restore the previous session: {error}");
            *restore_error = Some((username.to_owned(), message.clone()));
            let _ = app.emit(
                "session",
                json!({
                    "auth_state": "ready",
                    "username": username,
                    "error": message,
                }),
            );
            // With the plan disarmed, publish the engine's actual state.
            request_restore_state(client.clone());
        }
        Err(()) => {} // An exited engine or cleared plan owns no retry or error.
    }
    None
}

/// Lifecycle hooks dispatched off `consume_states` onto one serialized worker
/// so keyring/network awaits never stall engine state forwarding or overflow
/// the broadcast channel.
enum LifecycleHook {
    SessionChanged {
        disconnect_router: bool,
        username: String,
    },
    EngineRecovered(PlaybackState),
    PauseLocalWhileRemote,
}

/// Consumes engine state lines, mirrors them into `AppState`, and emits the
/// `state`/`position`/`session` events. The scalar lanes are forwarded in the
/// shape the window already applies: a position heartbeat goes out as the
/// `position` number, and a volume step as a partial `state` carrying only the
/// volume — the playhead is projected in the frontend between heartbeats and a
/// drag is optimistic there, so neither needs the queue.
///
/// `lines` was subscribed before the engine was spawned (see
/// [`EngineClient::start`]), so the engine's own startup state is the first
/// thing it hears; nothing here asks for one.
pub async fn consume_states(app: AppHandle, mut lines: tokio::sync::broadcast::Receiver<StateLine>) {
    // Owned handle so spawned tasks do not borrow the AppHandle.
    let client = app.state::<Arc<EngineClient>>().inner().clone();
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
                    LifecycleHook::EngineRecovered(state) => {
                        app.state::<Arc<PlaybackRouter>>()
                            .engine_recovered(&app, &state)
                            .await;
                    }
                    LifecycleHook::PauseLocalWhileRemote => {
                        if app.state::<Arc<PlaybackRouter>>().is_remote() {
                            if let Err(error) = client.pause().await {
                                app.state::<Arc<PlaybackRouter>>().report_error(&app, &error);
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
    // The first authenticated line may be held while the playback queue is
    // restored. Rootlist browse is independent of those transport setters.
    let mut library_refresh_during_restore = false;
    let mut restore_retry = RestoreRetry::default();
    let mut restore_started_at = None;
    let mut settled_restore: Option<PlaybackState> = None;

    loop {
        let retry_deadline = restore_retry.deadline;
        let state = match tokio::select! {
            line = lines.recv() => line,
            _ = async {
                tokio::time::sleep_until(retry_deadline.expect("retry is scheduled")).await
            }, if retry_deadline.is_some() => {
                if let Some((generation, username)) =
                    restore_retry.take_due(tokio::time::Instant::now())
                {
                    if let Some(snapshot) = client.begin_pending_retry(generation) {
                        settled_restore = run_restore_attempt(
                            &app,
                            &client,
                            &snapshot,
                            generation,
                            &username,
                            &mut restore_retry,
                            &mut restore_error,
                        )
                        .await;
                    }
                }
                continue;
            }
        } {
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
                apply_uncached_ids(&mut app.state::<Mutex<AppState>>().lock(), &ids);
                app.state::<Arc<PlaybackRouter>>().apply_cache_marks(false, &ids, &[]);
                let _ = app.emit("state", json!({"uncached_ids": ids}));
                continue;
            }
            Ok(StateLine::CachedIds(ids)) => {
                let state = app.state::<Mutex<AppState>>();
                apply_cached_ids(&mut state.lock(), &ids);
                app.state::<Arc<PlaybackRouter>>().apply_cache_marks(false, &[], &ids);
                let _ = app.emit("state", json!({"cached_ids": ids}));
                continue;
            }
            Ok(StateLine::Position(heartbeat)) => {
                if client.restore_is_pending() || settled_restore.is_some() { continue; }
                // A heartbeat only moved the playhead: freshen the snapshot
                // scalars in place and forward the existing scalar `position`
                // event unchanged (a number, no queue payload) — unless the
                // window is minimized, which hears it once on restore.
                if !app.state::<Arc<PlaybackRouter>>().is_remote() {
                    let managed = app.state::<Mutex<AppState>>();
                    let forward = forward_position_heartbeat(&mut managed.lock(), heartbeat, std::time::Instant::now());
                    if forward {
                        let _ = app.emit("position", heartbeat.position_ms);
                    }
                    media_keys::update_position(heartbeat.position_ms);
                } else {
                    apply_position_heartbeat(&mut app.state::<Mutex<AppState>>().lock(), heartbeat);
                }
                continue;
            }
            Ok(StateLine::Volume(volume)) => {
                if client.restore_is_pending() || settled_restore.is_some() { continue; }
                // A volume step is one number: freshen the cached snapshot in
                // place — never the queue — and forward it as a partial state,
                // which `applyPlayback` applies as a volume-only update.
                let managed = app.state::<Mutex<AppState>>();
                let mut guard = managed.lock();
                apply_volume_line(&mut guard, volume);
                drop(guard);
                if !app.state::<Arc<PlaybackRouter>>().is_remote() {
                    let _ = app.emit("state", volume_state_payload(volume));
                }
                continue;
            }
            Ok(StateLine::Disconnected) => {
                settled_restore = None;
                restore_retry.cancel();
                restore_error = None;
                let disconnected = {
                    let managed = app.state::<Mutex<AppState>>();
                    let persistence = managed.lock().playlist_persistence.clone();
                    let _serialize = persistence.lock().await;
                    let mut guard = managed.lock();
                    guard.fence_library_reads();
                    guard.playback.playing = false;
                    guard.playback.auth_state = "disconnected".to_owned();
                    guard.playback.error = "playback engine disconnected".to_owned();
                    guard.playback.clone()
                };
                let router = app.state::<Arc<PlaybackRouter>>();
                if router.is_remote() {
                    router.engine_disconnected(&app, &disconnected.error);
                } else {
                    let _ = app.emit("state", PlaybackEvent::new(&disconnected, false, false));
                    media_keys::update_disconnected();
                }
                let _ = app.emit(
                    "session",
                    json!({
                        "auth_state": "disconnected",
                        "username": &disconnected.username,
                        "error": &disconnected.error,
                    }),
                );
                previous_identity =
                    Some(("disconnected".to_owned(), disconnected.username.clone()));
                last_error = disconnected.error;
                continue;
            }
            // The engine out-ran this consumer. A skipped full state re-emits
            // itself with the next real change and a skipped heartbeat is one
            // projection step, but a skipped *volume* line is that change gone:
            // the lane is change-driven, the window reads the volume from it
            // and nowhere else, and a slider drag writes twenty of them a
            // second while this loop is awaiting inside a state arm. Ask for a
            // full state instead of hoping some later line carries the number.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                settled_restore = None;
                log::warn(&format!(
                    "engine lines skipped ({skipped}); re-requesting state"
                ));
                // Lifecycle and negative lanes may have been skipped too.
                reset_cache_marks(&mut app.state::<Mutex<AppState>>().lock());
                app.state::<Arc<PlaybackRouter>>().apply_cache_marks(true, &[], &[]);
                let _ = app.emit("state", json!({"cache_marks_reset": true}));
                if let Err(error) = client.status().await {
                    log::warn(&format!("could not re-request engine state: {error}"));
                }
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        };
        app.state::<Arc<PlaybackRouter>>().apply_cache_marks(false,
            state.uncached_ids.as_deref().unwrap_or_default(),
            state.cached_ids.as_deref().unwrap_or_default());
        if let Some(ids) = &state.uncached_ids {
            apply_uncached_ids(&mut app.state::<Mutex<AppState>>().lock(), ids);
            // The one delivery of these invalidations: they reach off-queue
            // pages while transport is hidden, and the full state below leaves
            // them out. Its rows already carry the cleared marks.
            let _ = app.emit("state", json!({"uncached_ids": ids}));
        }
        if let Some(ids) = &state.cached_ids {
            let managed = app.state::<Mutex<AppState>>();
            apply_cached_ids(&mut managed.lock(), ids);
            if client.restore_is_pending() || app.state::<Arc<PlaybackRouter>>().is_remote() {
                // Suppressing a local transport frame must not suppress a
                // cache addition for a visible row outside that queue.
                let _ = app.emit("state", json!({"cached_ids": ids}));
            }
        }
        // The consumer awaited the commands while the reader kept running.
        // Publish only after reaching the exact settled frame in wire order.
        if !restore_frame_is_publishable(&mut settled_restore, &state) { continue; }

        // A fresh child reports an authenticated but empty state before its
        // queue/settings are restored. Ensure the startup `playback_state.json`
        // load has settled before evaluating `restore_pending`.
        if state.auth_state == "ready" {
            client.wait_for_startup_restore().await;
        }
        if state.auth_state == "ready" && !state.username.is_empty() {
            select_library_account(&app, &state.username).await;
        } else if matches!(state.auth_state.as_str(), "logged_out" | "needs_login") {
            select_library_account(&app, "").await;
        }
        if state.auth_state != "ready"
            && app.state::<Mutex<AppState>>().lock().playback.auth_state == "ready"
        {
            let managed = app.state::<Mutex<AppState>>();
            let persistence = managed.lock().playlist_persistence.clone();
            let _serialize = persistence.lock().await;
            managed.lock().fence_library_reads();
        }
        if state.auth_state != "ready" {
            library_refresh_during_restore = false;
            restore_started_at = None;
            restore_retry.cancel();
            restore_error = None;
            if matches!(state.auth_state.as_str(), "logged_out" | "needs_login") {
                app.state::<Mutex<AppState>>().lock().library_fresh = false;
            }
        }
        if state.auth_state == "ready" && client.restore_is_pending() {
            if !library_refresh_during_restore {
                // Playback restoration hides intermediate transport states,
                // but rootlist browse can run beside those sequential setters.
                spawn_session_refresh(&app);
                library_refresh_during_restore = true;
                restore_started_at = Some(std::time::Instant::now());
            }
        }
        if !client.restore_is_pending() {
            restore_retry.cancel();
        }
        if state.auth_state == "ready" && restore_retry.waiting(tokio::time::Instant::now()) {
            continue;
        }
        restore_retry.cancel();
        if let Some((snapshot, generation)) = client.begin_pending_restore_with_generation(&state) {
            settled_restore = run_restore_attempt(
                &app,
                &client,
                &snapshot,
                generation,
                &state.username,
                &mut restore_retry,
                &mut restore_error,
            )
            .await;
            continue;
        }
        if client.restore_is_pending() && state.auth_state == "ready" {
            continue;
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

        // Restoration is handled before identity and AppState projection
        // above, so no blank-ready state reaches either consumer. While the
        // engine is still authenticating on cold start, keep the cached
        // playback preview visible instead of blanking the bar with an empty
        // authenticating frame.
        let mut state = state;
        if state.auth_state == "authenticating" && state.queue.is_empty() {
            let visible = app.state::<Mutex<AppState>>().lock().library_visible();
            if visible {
                client.wait_for_startup_restore().await;
                client.apply_startup_playback_preview(&mut state);
            }
        }

        {
            let guard = app.state::<Mutex<AppState>>();
            let mut guard = guard.lock();
            // The mark lanes are one-shot: forwarded with this line, never
            // replayed from the snapshot by `get_state` or a later publish.
            guard.playback = PlaybackState { cached_ids: None, uncached_ids: None, ..state.clone() };
            // A full state carries the exact playhead, minimized or not.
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
        if state.auth_state == "ready" && app.state::<Arc<PlaybackRouter>>().awaits_engine_recovery() {
            let _ = lifecycle_tx.send(LifecycleHook::EngineRecovered(state.clone()));
        }

        // Full states are reserved for real changes; the scalar lanes were
        // already forwarded above as their own events.
        let router = app.state::<Arc<PlaybackRouter>>();
        let remote_generation = router.remote_generation();
        if remote_generation != last_remote_generation {
            last_remote_generation = remote_generation;
            published_queue = None;
            published_order = None;
        }
        if !router.is_remote() {
            let include_queue = state.queue_revision == 0 || published_queue != Some(state.queue_revision);
            let include_order = state.order_revision == 0 || published_order != Some(state.order_revision);
            let _ = app.emit("state", PlaybackEvent::new(&state, include_queue, include_order));
            published_queue = Some(state.queue_revision);
            published_order = Some(state.order_revision);
            media_keys::update_state(&state);
        } else {
            // While remote output owns the frontend's queue/order, clear local
            // delta tracking so remote->local handback cannot collide on
            // `order_revision` and omit `upcoming`.
            published_queue = None;
            published_order = None;
            if state.playing {
                // An engine recovery or an un-routed internal action must not
                // restore local audio underneath an external output.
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
        if became_ready {
            if let Some(started) = restore_started_at.take() {
                log::info(&format!(
                    "playback restore held ready state for {} ms",
                    started.elapsed().as_millis()
                ));
            }
            if !std::mem::take(&mut library_refresh_during_restore) {
                spawn_session_refresh(&app);
            }
        }

        previous_identity = Some((state.auth_state, state.username));
    }
}

/// Applies settings, then restores queue and crash-only resume intent in one
/// engine command. A normal startup remains paused.
async fn restore_playback(client: &EngineClient, snapshot: &RestoreSnapshot) -> Result<(), String> {
    client.set_volume(snapshot.volume).await?;
    client.set_shuffle(snapshot.shuffle).await?;
    client.set_repeat(&snapshot.repeat).await?;
    client.set_playback_speeds(snapshot.track_speed, snapshot.episode_speed).await?;
    let index = snapshot.current_index.unwrap_or(0);
    client
        .restore_queue(&snapshot.queue, index, snapshot.position_ms, "", false,
            snapshot.resume_playing && snapshot.current_index.is_some())
        .await?;
    Ok(())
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
    // A Spotify device owns the window's playhead; the engine's is not news.
    if app.try_state::<Arc<PlaybackRouter>>().is_some_and(|router| router.is_remote()) { return; }
    let _ = app.emit("position", position_ms);
}

/// Restore may fetch the library before its first ready state is publishable.
/// Deliver that account's latest cache only after the UI has seen its identity.
async fn publish_library_account(app: &AppHandle) {
    let managed = app.state::<Mutex<AppState>>();
    if managed.lock().library_identity_published { return; }
    let persistence = managed.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let payload = {
        let mut guard = managed.lock();
        if guard.library_identity_published { return; }
        guard.library_identity_published = true;
        (guard.library_fresh,
            json!({"playlists": guard.playlists, "playlist_tree": guard.playlist_tree}))
    };
    let event = if payload.0 { "library" } else { "library_cached" };
    let _ = app.emit(event, payload.1);
    let _ = app.emit("memberships_changed", json!({"saved_tracks": true}));
}

/// One coalesced background library refresh. The engine owns classified read
/// retries; the shell must not multiply them with another retry stack.
fn spawn_refresh_library(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let client = app.state::<Arc<EngineClient>>();
        let state = app.state::<Mutex<AppState>>();
        {
            let mut guard = state.lock();
            if guard.library_fetching {
                // Keep a trigger that landed during the fetch: it may describe
                // a committed edit newer than that fetch's snapshot.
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

/// Keep cached rows on a failed read; publish only a fenced, complete rootlist.
async fn refresh_library(
    state: &Mutex<AppState>,
    client: &Arc<EngineClient>,
    app: &AppHandle,
) -> Result<(), String> {
    let result = fetch_library(state, client).await?;
    if !result.applied { return Ok(()); }
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    if !library_generation_is_current(&state.lock(), result.generation) { return Ok(()); }
    if state.lock().library_identity_published {
        let _ = app.emit("library", json!({"playlists": result.playlists, "playlist_tree": result.playlist_tree}));
    }
    spawn_membership_reconcile(app.clone());
    Ok(())
}

/// Pause between sequential reconciliation fetches. The chain runs after the
/// user-facing library refresh has finished; pacing keeps it background
/// traffic even for a large owned library.
const MEMBERSHIP_RECONCILE_GAP: Duration = Duration::from_millis(300);

/// One background membership-reconciliation chain, mirroring the library
/// chain's coalescing shape: triggers arriving mid-pass re-run once instead
/// of being dropped.
fn spawn_membership_reconcile(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let client = app.state::<Arc<EngineClient>>();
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
    qualifying.into_iter().filter(|(id, revision)| {
        memberships.iter().find(|entry| &entry.id == id)
            .is_none_or(|entry| revision.is_empty() || entry.revision != *revision)
    }).map(|(id, _)| id).collect()
}

/// Brings the membership index in line with the current library: drops
/// containers that no longer qualify (deleted, unfollowed, or no longer
/// owned), refetches stale ones sequentially, and — when a session asked for
/// it — re-walks Liked Songs, which has no revision and must be re-asked to
/// see external likes and unlikes. Failures keep the previous entry rather than
/// corrupting a good index with an empty one. Whatever the pass changed is
/// saved and announced once, when it ends.
async fn reconcile_memberships(app: &AppHandle, state: &Mutex<AppState>, client: &EngineClient) {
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

/// One pass over the index, in memory: `playlists` and `liked` report what it
/// changed, also when a newer library generation cuts it short.
async fn refresh_memberships(state: &Mutex<AppState>, client: &EngineClient, playlists: &mut bool, liked: &mut bool) {
    // Snapshot the work list and its fence before any network request. The
    // persistence lock keeps this snapshot ordered with a successful delete.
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
        // Unknown is not unchanged. Revalidate source URI membership only,
        // sequentially paced below; never resolve full playlist track metadata.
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
        match client.browse_playlist_membership(id).await {
            Ok(membership) => {
                let mut guard = state.lock();
                if !library_generation_is_current(&guard, generation)
                    || !guard.playlist_read_is_current(id, playlist_generation) {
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
            Err(error) => log::warn(&format!(
                "membership reconcile of playlist {id} failed: {error}"
            )),
        }
        if !library_generation_is_current(&state.lock(), generation) {
            return;
        }
        tokio::time::sleep(MEMBERSHIP_RECONCILE_GAP).await;
    }
    // Liked Songs: one context walk, only when a session asked for it. Library
    // edits reconcile playlists but cannot change likes, and likes made here
    // are already in the index. A page failure mid-walk keeps the previously
    // indexed set — a partial liked list would silently unmark tracks that
    // are still saved — and leaves the walk wanted for the next pass.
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
        Err(error) => log::warn(&format!(
            "membership reconcile of liked songs failed: {error}"
        )),
    }
}

/// Walks every Saved Tracks page into one deduplicated URI set. Pages are
/// bare URI payloads; only a truncated context needs more than one request.
async fn browse_all_liked_uris(client: &EngineClient) -> Result<HashSet<String>, String> {
    let mut all = HashSet::new();
    let mut cursor = None;
    loop {
        let page = client.browse_liked_uris(cursor.as_deref()).await?;
        all.extend(
            page.uris
                .into_iter()
                .filter(|uri| uri.starts_with("spotify:track:")),
        );
        match page.next_cursor.filter(|next| !next.is_empty()) {
            Some(next) => cursor = Some(next),
            None => return Ok(all),
        }
    }
}

/// Refreshes one playlist in the background, repeating once when an edit
/// landed behind the fetch that just finished. `cause` describes why the
/// caller is asking; a re-open that meets a fetch already out is dropped by
/// [`AppState::start_playlist_refresh`] rather than queued, because that fetch
/// is about to emit exactly the payload a second pass would fetch.
fn spawn_refresh_playlist(app: AppHandle, id: String, cause: RefreshCause) {
    let owner = {
        let state = app.state::<Mutex<AppState>>();
        let Some(owner) = state.lock().start_playlist_refresh(&id, cause) else { return; };
        owner
    };
    tauri::async_runtime::spawn(async move {
        let client = app.state::<Arc<EngineClient>>();
        let state = app.state::<Mutex<AppState>>();
        loop {
            // The rows already held name themselves, so an unchanged playlist
            // costs its header and no rows, here or in the engine.
            let Some((result, again)) = playlist_refresh_pass(
                &state, &id, owner,
                fetch_playlist(&app, &state, &client, &id, Some(owner.library_generation), true),
            ).await else { return; };

            match result {
                /* Tell the window, do not just warm the cache.
                This refresh used to update the caches and stop there, so the
                fresh payload was only ever seen the NEXT time the playlist was
                opened. Download marks made that obvious: `cached` is stripped
                when the track cache is loaded from disk, deliberately, since
                a pruned audio cache must not leave phantom marks behind — so
                a cache-served open showed none, the refresh quietly learned
                the real ones, and they appeared on the second open. An
                unchanged read publishes those marks as it adopts them. */
                Ok(PlaylistFetched::Changed(mut result)) if result.applied => {
                    // A trigger landed while this fetch was out, so what we
                    // just read may predate the newest committed edit; the
                    // queued pass below speaks instead of this payload.
                    let persistence = state.lock().playlist_persistence.clone();
                    let _serialize = persistence.lock().await;
                    let current = {
                        let guard = state.lock();
                        library_generation_is_current(&guard, result.generation)
                            && guard.playlist_read_is_current(&id, result.playlist_generation)
                    };
                    if !again && current {
                        client.reconcile_cached_rows(Arc::make_mut(&mut result.detail.tracks), result.cache_generation);
                        let _ = app.emit("playlist", &result.detail);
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
                        let _ = app.emit("playlist", &held.detail);
                    }
                }
                Ok(_) => {}
                Err(error) => log::error(&format!(
                    "background refresh of playlist {id} failed: {error}"
                )),
            }

            // An edit committed while this fetch was out queued one more
            // pass above; running it keeps the emitted payload from standing
            // stale until the next open.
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
    detail: PlaylistDetail,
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

/// Applies an unchanged read to the entry it vouched for. `None` when that
/// read is no longer the current one — a newer library or playlist read, or
/// an entry whose rows were replaced while it was out (another key). The
/// marks are positive only, already fenced: withdrawing one is the removal
/// lanes' job, and an id the engine did not name may simply be unknown to it.
fn adopt_held_playlist(
    state: &mut AppState,
    id: &str,
    generation: u64,
    playlist_generation: u64,
    tracks_key: &str,
    cached_ids: &[String],
    excluded_track_ids: Vec<String>,
) -> Option<HeldPlaylistUpdate> {
    if !library_generation_is_current(state, generation)
        || !state.playlist_read_is_current(id, playlist_generation) { return None; }
    let entry = state.active_tracks.as_mut()
        .filter(|entry| entry.id == id && entry.tracks_key.as_deref() == Some(tracks_key))?;
    let cached: HashSet<&str> = cached_ids.iter().map(String::as_str).collect();
    let mut marked: Vec<String> = entry.tracks.iter()
        .filter(|track| !track.cached && cached.contains(track.id.as_str()))
        .map(|track| track.id.clone())
        .collect();
    marked.sort_unstable();
    marked.dedup();
    let exclusions_changed = entry.excluded_track_ids != excluded_track_ids;
    entry.excluded_track_ids = excluded_track_ids;
    apply_cached_ids(state, &marked);
    Some(HeldPlaylistUpdate { marked, exclusions_changed })
}

fn library_generation_is_current(state: &AppState, generation: u64) -> bool {
    state.library_generation == generation
}

async fn fetch_library(
    state: &Mutex<AppState>,
    client: &Arc<EngineClient>,
) -> Result<LibraryFetchResult, String> {
    let mut generation = state.lock().library_generation;
    let (mut playlists, mut playlist_tree) = match presentation::get() {
        // The configured library stands where the rootlist would, flat and in
        // the file's order; the account's rootlist is never read.
        Some(presentation) => {
            let account = state.lock().me_id.clone();
            let playlists = presentation.library(client, &account).await?;
            let tree = playlists.iter().map(|row| LibraryNodeDetail::Playlist { id: row.id.clone() }).collect();
            (playlists, tree)
        }
        None => {
            let mut playlists = Vec::new();
            let tree = LibraryNodeDetail::split(client.browse_playlist_tree(LIBRARY_PAGE_SIZE).await?, &mut playlists);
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
        guard.finish_library_import()?;
        // A detail refresh may have enriched the current row while the
        // rootlist request was in flight. Carry and install in the same
        // serialized completion so sparse metadata cannot overwrite it.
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
        || !state.playlist_read_is_current(id, playlist_generation) { return None; }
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
        && upsert_membership(&mut state.memberships, MembershipEntry {
            id: detail.playlist.id.clone(),
            revision: detail.playlist.snapshot_id.clone(),
            uris: Arc::new(detail.tracks.iter().map(|track| track.uri.clone()).collect()),
        });
    Some(AdoptedPlaylistDetail {
        tracks_write,
        library_changed,
        membership_changed,
    })
}
/// Engine round-trip for one playlist; always updates the bounded per-playlist
/// tracks cache, and — for a playlist the user created — the membership index
/// the saved mark reads. Only a playlist already present in the rootlist-backed
/// library also updates and persists the library entry.
async fn fetch_playlist(
    app: &AppHandle,
    state: &Mutex<AppState>,
    client: &EngineClient,
    id: &str,
    refresh_generation: Option<u64>,
    held: bool,
) -> Result<PlaylistFetched, String> {
    wait_account_disk_load(state).await;
    let (generation, playlist_generation, held_key) = {
        let guard = state.lock();
        // Followed only: an unchanged read is answered from the cached rows
        // plus the library's metadata, which only a followed playlist has.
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
    let browse = match client.browse_playlist(id, held_key.as_deref()).await? {
        PlaylistRead::Changed(browse) => browse,
        PlaylistRead::Unchanged(read) => {
            let Some(held_key) = held_key else {
                return Err("the engine vouched for rows that were never offered".to_owned());
            };
            return Ok(PlaylistFetched::Unchanged(
                adopt_unchanged_playlist(
                    app, state, client, id, generation, playlist_generation, cache_generation, &held_key, read,
                )
                .await,
            ));
        }
    };
    let tracks_key = browse.tracks_key.clone();
    let mut detail = PlaylistDetail::from(browse);
    if let Some(presentation) = presentation::get() {
        presentation.mask_owner(&mut detail.playlist, &state.lock().me_id);
    }
    let fetched_at = now_secs();
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;
    let (dir, list_cache, tracks_write, membership) = {
        let mut guard = state.lock();
        guard.finish_library_import()?;
        client.reconcile_cached_rows(Arc::make_mut(&mut detail.tracks), cache_generation);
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
        // Serialize and write ONLY the 1 changed playlist off-lock on the
        // blocking pool while holding the async persistence mutex.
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
        // Hovering the mark must not wait for the next track change: an add
        // to the playing playlist lights it up within one event round trip.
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

/// An unchanged read, adopted under the same serialization as a full one:
/// its marks are fenced like a browse's rows, published at once on the marks
/// lane (as a `CachedIds` line would be), and the exclusions — which no
/// revision covers — are persisted when they moved. Nothing else is written
/// or emitted: the rows, the library entry and the membership all stand.
#[allow(clippy::too_many_arguments)]
async fn adopt_unchanged_playlist(
    app: &AppHandle,
    state: &Mutex<AppState>,
    client: &EngineClient,
    id: &str,
    generation: u64,
    playlist_generation: u64,
    cache_generation: u64,
    tracks_key: &str,
    read: spotifine_common::protocol::PlaylistUnchanged,
) -> Option<HeldPlaylistDetail> {
    let mut cached_ids = read.cached_ids;
    client.reconcile_cached_ids(&mut cached_ids, cache_generation);
    let persistence = state.lock().playlist_persistence.clone();
    let _serialize = persistence.lock().await;

    // If another playlist replaced `active_tracks` while this refresh was in
    // flight, load the single playlist file off-lock so exclusion/completeness
    // changes can still be reconciled cleanly.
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
        client.reconcile_cached_rows(Arc::make_mut(&mut entry.tracks), cache_generation);
        Some(entry)
    } else {
        None
    };

    let (update, dir, tracks_write, detail) = {
        let mut guard = state.lock();
        if let Err(error) = guard.finish_library_import() {
            log::warn(&format!("could not adopt the unchanged read of playlist {id}: {error}"));
            return None;
        }
        if !library_generation_is_current(&guard, generation)
            || !guard.playlist_read_is_current(id, playlist_generation)
        {
            return None;
        }
        if let Some(mut entry) = loaded_from_disk {
            // Reconcile off-active disk entry without evicting the user's
            // currently open playlist from `active_tracks`.
            let cached: HashSet<&str> = cached_ids.iter().map(String::as_str).collect();
            let mut marked: Vec<String> = entry
                .tracks
                .iter()
                .filter(|track| !track.cached && cached.contains(track.id.as_str()))
                .map(|track| track.id.clone())
                .collect();
            marked.sort_unstable();
            marked.dedup();
            let exclusions_changed = entry.excluded_track_ids != read.excluded_track_ids;
            let detail_changed = exclusions_changed || entry.rows_complete != read.rows_complete;
            entry.excluded_track_ids = read.excluded_track_ids;
            entry.rows_complete = read.rows_complete;
            apply_cached_ids(&mut guard, &marked);
            if detail_changed {
                if let Some(index_entry) = guard.tracks_index.iter_mut().find(|item| item.id == id) {
                    index_entry.rows_complete = read.rows_complete;
                }
            }
            let tracks_write = detail_changed.then(|| (entry.clone(), guard.tracks_index.clone()));
            let detail = detail_changed.then(|| playlist_detail_from_cache(&guard, entry));
            (
                HeldPlaylistUpdate { marked, exclusions_changed },
                guard.library_dir(),
                tracks_write,
                detail,
            )
        } else {
            let update = adopt_held_playlist(&mut guard, id, generation, playlist_generation,
                tracks_key, &cached_ids, read.excluded_track_ids)?;
            let entry = guard.active_tracks.as_mut()
                .filter(|entry| entry.id == id)
                .expect("the adopted entry is held");
            let detail_changed = update.exclusions_changed || entry.rows_complete != read.rows_complete;
            entry.rows_complete = read.rows_complete;
            let entry_clone = detail_changed.then(|| entry.clone());
            if detail_changed {
                if let Some(index_entry) = guard.tracks_index.iter_mut().find(|item| item.id == id) {
                    index_entry.rows_complete = read.rows_complete;
                }
            }
            let tracks_write = entry_clone.as_ref().map(|entry| (entry.clone(), guard.tracks_index.clone()));
            let detail = entry_clone.map(|entry| playlist_detail_from_cache(&guard, entry));
            (update, guard.library_dir(), tracks_write, detail)
        }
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
    detail.map(|detail| HeldPlaylistDetail { detail, generation, playlist_generation })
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
    async fn scans_finishing_after_either_clear_return_and_memoize_only_current_disk_usage() {
        for kind in ["audio", "covers"] {
            let fixture = CacheFixture::new();
            let stale = fixture.stats();
            let (release, wait) = tokio::sync::oneshot::channel::<()>();
            let mut wait = Some(wait);
            let scan = measure_caches(&fixture.state, || {
                let gate = wait.take();
                let stats = fixture.stats();
                async move {
                    if let Some(gate) = gate { gate.await.unwrap(); }
                    Ok(stats)
                }
            });
            tokio::pin!(scan);
            assert_pending(scan.as_mut()).await;
            let root = fixture.root.join(kind);
            let current = clear_and_measure_caches(&fixture.state, async move {
                tokio::task::spawn_blocking(move || clear_cache_directory(&root, &[]))
                    .await.unwrap()
            }, || async { Ok(fixture.stats()) }).await.unwrap();
            assert_ne!(current, stale);
            release.send(()).unwrap();
            assert_eq!(scan.await.unwrap(), current, "the already-captured old scan must not return");
            let memo = measure_caches(&fixture.state, || std::future::ready(
                Err("a current clear measurement must be reused".to_owned())
            )).await.unwrap();
            assert_eq!(memo, current);
            assert_eq!(current, fixture.stats());
        }
    }

    #[tokio::test]
    async fn failed_clear_releases_readers_and_remeasures_partially_deleted_content() {
        let fixture = CacheFixture::new();
        let before = measure_caches(&fixture.state, || async { Ok(fixture.stats()) }).await.unwrap();
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let clear = clear_and_measure_caches(&fixture.state, async {
            gate.await.unwrap();
            std::fs::remove_file(fixture.root.join("audio/song")).unwrap();
            Err("a later deletion failed".to_owned())
        }, || async { panic!("a failed clear cannot claim success") });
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
        assert_eq!(after.covers, before.covers, "failure must not pretend all caches are empty");
    }

    #[tokio::test]
    async fn overlapping_clears_keep_readers_fenced_until_both_operations_finish() {
        let fixture = CacheFixture::new();
        let (release_audio, audio_gate) = tokio::sync::oneshot::channel::<()>();
        let (release_covers, covers_gate) = tokio::sync::oneshot::channel::<()>();
        let audio = clear_and_measure_caches(&fixture.state, async {
            audio_gate.await.unwrap();
            clear_cache_directory(&fixture.root.join("audio"), &[])
        }, || async { Ok(fixture.stats()) });
        let covers = clear_and_measure_caches(&fixture.state, async {
            covers_gate.await.unwrap();
            clear_cache_directory(&fixture.root.join("covers"), &[])
        }, || async { Ok(fixture.stats()) });
        tokio::pin!(audio, covers);
        assert_pending(audio.as_mut()).await;
        assert_pending(covers.as_mut()).await;
        let reader = measure_caches(&fixture.state, || async { Ok(fixture.stats()) });
        tokio::pin!(reader);
        assert_pending(reader.as_mut()).await;
        release_audio.send(()).unwrap();
        assert_pending(audio.as_mut()).await;
        assert_pending(reader.as_mut()).await;
        release_covers.send(()).unwrap();
        let current = covers.await.unwrap();
        assert_eq!(reader.await.unwrap(), current);
        assert_eq!(audio.await.unwrap(), current);
        assert_eq!(current, CacheStats::default());
    }

    #[tokio::test]
    async fn cancelling_the_clear_waiter_does_not_release_the_detached_clear_owner() {
        let fixture = Arc::new(CacheFixture::new());
        let (entered, started) = tokio::sync::oneshot::channel::<()>();
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let (completed, done) = tokio::sync::oneshot::channel();
        let worker_fixture = fixture.clone();
        let worker = tokio::spawn(async move {
            let result = clear_and_measure_caches(&worker_fixture.state, async {
                entered.send(()).unwrap();
                gate.await.unwrap();
                clear_cache_directory(&worker_fixture.root.join("audio"), &[])
            }, || async { Ok(worker_fixture.stats()) }).await;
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
    async fn failed_post_clear_scan_makes_a_delayed_old_scan_rescan_current_content() {
        let fixture = CacheFixture::new();
        let before = fixture.stats();
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let mut gate = Some(gate);
        let scans = std::cell::Cell::new(0);
        let old_scan = measure_caches(&fixture.state, || {
            scans.set(scans.get() + 1);
            let gate = gate.take();
            let stats = fixture.stats();
            async move {
                if let Some(gate) = gate { gate.await.unwrap(); }
                Ok(stats)
            }
        });
        tokio::pin!(old_scan);
        assert_pending(old_scan.as_mut()).await;
        let result = clear_and_measure_caches(&fixture.state, async {
            clear_cache_directory(&fixture.root.join("covers"), &[])
        }, || async { Err("scan worker failed".to_owned()) }).await;
        assert!(result.is_err());
        release.send(()).unwrap();
        let current = old_scan.await.unwrap();
        assert_eq!(scans.get(), 2, "the old payload must be rejected even without a fresh memo");
        assert_ne!(current, before);
        assert_eq!(current.covers.files, 0);
        assert_eq!(current.audio, before.audio);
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
        let update = adopt_held_playlist(&mut state, "p", generation, 0, "key",
            &["a".into(), "b".into()], Vec::new()).unwrap();
        assert_eq!(update, HeldPlaylistUpdate { marked: vec!["a".into()], exclusions_changed: false });
        let marks: Vec<bool> = state.active_tracks.as_ref().unwrap().tracks.iter().map(|track| track.cached).collect();
        assert_eq!(marks, [true, true, true, false]);
        assert_eq!(adopt_held_playlist(&mut state, "p", generation, 0, "key", &["a".into()], Vec::new()).unwrap(),
            HeldPlaylistUpdate { marked: Vec::new(), exclusions_changed: false }, "nothing moved: nothing to send");

        // Exclusions are local, so no revision covers them.
        let update = adopt_held_playlist(&mut state, "p", generation, 0, "key", &[], vec!["c".into()]).unwrap();
        assert!(update.exclusions_changed);
        assert_eq!(state.active_tracks.as_ref().unwrap().excluded_track_ids, ["c"]);

        // Another key's rows, or a read a newer one superseded, are not its to touch.
        assert!(adopt_held_playlist(&mut state, "p", generation, 0, "other", &["c".into()], Vec::new()).is_none());
        state.record_playlist_edit("p");
        assert!(adopt_held_playlist(&mut state, "p", generation, 0, "key", &["c".into()], Vec::new()).is_none());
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
    fn restore_publication_skips_buffered_intermediates_but_accepts_settled_concurrent_pause() {
        let final_state = playing_state(0);
        let mut final_state = PlaybackState { playing: false, ..final_state };
        let mut settled = Some(final_state.clone());
        let blank = PlaybackState { auth_state: "ready".into(), ..Default::default() };
        assert!(!restore_frame_is_publishable(&mut settled, &blank));
        let old_end = playing_state(200_000);
        assert!(!restore_frame_is_publishable(&mut settled, &old_end));
        assert!(restore_frame_is_publishable(&mut settled, &final_state));
        assert!(settled.is_none());
        final_state.position_ms = 500;
        assert!(restore_frame_is_publishable(&mut settled, &final_state));
        settled = Some(final_state);
        assert!(restore_frame_is_publishable(&mut settled, &PlaybackState::default()));
        assert!(settled.is_none());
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
        apply_uncached_ids(&mut state, &["b".into()]);
        assert!(!state.active_tracks.as_ref().unwrap().tracks[0].cached);
        assert!(state.playback.queue[0].cached);
        apply_cached_ids(&mut state, &["b".into()]);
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
        ];
        let rows = [("unchanged", "r1"), ("unknown", ""), ("changed", "r4"), ("new", "")]
            .into_iter().map(|(id, revision)| (id.into(), revision.into())).collect();
        assert_eq!(membership_refresh_work(rows, &memberships), ["unknown", "changed", "new"]);
    }

    #[test]
    fn a_deleted_playlist_leaves_every_folder_of_the_tree() {
        let node = |id: &str| LibraryNodeDetail::Playlist { id: id.into() };
        let folder = |id: &str, children| LibraryNodeDetail::Folder { id: id.into(), name: id.into(), children, last_activity: None };
        let mut tree = vec![folder("f", vec![node("a"), folder("nested", vec![node("b"), node("a")])]), node("a")];
        remove_tree_playlist(&mut tree, "a");
        assert_eq!(tree, [folder("f", vec![folder("nested", vec![node("b")])])]);
    }

    #[test]
    fn failed_restore_waits_for_deadline_and_disconnect_cancels_old_retry() {
        let started = tokio::time::Instant::now();
        let mut retry = RestoreRetry::default();
        assert!(!retry.waiting(started), "initial restore has no backoff");

        retry.schedule(Duration::from_secs(5), started, 7, "listener");
        assert!(retry.waiting(started));
        assert!(retry.waiting(started + Duration::from_secs(4)));
        assert_eq!(retry.take_due(started + Duration::from_secs(4)), None);
        assert_eq!(retry.deadline, Some(started + Duration::from_secs(5)));
        assert_eq!(
            retry.take_due(started + Duration::from_secs(5)),
            Some((7, "listener".to_owned()))
        );
        assert_eq!(retry.deadline, None);

        retry.schedule(
            Duration::from_secs(10),
            started + Duration::from_secs(5),
            8,
            "new",
        );
        assert!(retry.waiting(started + Duration::from_secs(14)));
        retry.cancel(); // Disconnect or a matched/cleared plan.
        assert_eq!(retry.take_due(started + Duration::from_secs(15)), None);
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
