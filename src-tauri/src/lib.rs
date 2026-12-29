mod app;
mod autostart;
mod commands;
mod covers;
mod engine_host;
mod log;
mod media_keys;
mod personal_api;
mod playback_router;
mod presentation;
mod soloist;
mod soloist_quality;
#[cfg(windows)]
mod tray;
mod types;
mod window_geometry;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tauri::Manager;

use app::{
    data_dir, load_app_settings, update_app_settings, AppState,
};
use engine_host::EngineHost;

fn restore_main_window(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        log::warn("could not find the main window to restore");
        return;
    };
    if let Err(error) = window.unminimize() {
        log::warn(&format!("could not restore the main window: {error}"));
    }
    if let Err(error) = window.show() {
        log::warn(&format!("could not show the main window: {error}"));
    }
    if let Err(error) = window.set_focus() {
        log::warn(&format!("could not focus the main window: {error}"));
    }
}

/// Treats the OS registration as authoritative without mutating it. In
/// particular, disabling this app in Windows Startup Apps must not be undone
/// by the next launch. Only `set_launch_at_login` changes the registration.
fn reconcile_autostart_preference(app: &tauri::AppHandle) {
    let actual = match autostart::is_enabled(app) {
        Ok(actual) => actual,
        Err(error) => {
            log::warn(&format!(
                "could not read launch-at-login registration at startup: {error}"
            ));
            return;
        }
    };
    if load_app_settings().launch_at_login == actual {
        return;
    }
    if let Err(error) = update_app_settings(|settings| settings.launch_at_login = actual) {
        log::warn(&format!(
            "could not persist launch-at-login registration state: {error}"
        ));
    }
}

/// Native window state also gates background work: WebView2 can keep its
/// document visible and focused after the HWND has been minimized, and macOS
/// needs miniaturize/hide tracking to stop emitting 2s position heartbeats.
fn report_window_state(window: tauri::WebviewWindow) {
    use std::cell::Cell;

    #[cfg(windows)]
    {
        use tauri::Emitter;

        #[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
        struct WindowState {
            maximized: bool,
            minimized: bool,
        }

        // The shell's own background work follows the same state: a window that
        // starts minimized must not wait for its first resize to be known as one.
        if let Ok(minimized) = window.is_minimized() {
            commands::window_minimized_changed(window.app_handle(), minimized);
        }
        let last = Cell::new(None);
        let handle = window.clone();
        window.on_window_event(move |event| {
            if !matches!(event, tauri::WindowEvent::Resized(_)) {
                return;
            }
            let Ok(maximized) = handle.is_maximized() else {
                return;
            };
            let Ok(minimized) = handle.is_minimized() else {
                return;
            };
            let state = WindowState { maximized, minimized };
            let previous: Option<WindowState> = last.replace(Some(state));
            if previous != Some(state) {
                let _ = handle.emit("window-state", state);
            }
            if previous.map(|previous| previous.minimized) != Some(minimized) {
                commands::window_minimized_changed(handle.app_handle(), minimized);
                if minimized {
                    tray::minimized(handle.app_handle());
                }
            }
        });
    }

    #[cfg(not(windows))]
    {
        let initial = window.is_minimized().unwrap_or(false)
            || !window.is_visible().unwrap_or(true);
        commands::window_minimized_changed(window.app_handle(), initial);
        let last = Cell::new(Some(initial));
        let handle = window.clone();
        window.on_window_event(move |event| {
            if !matches!(
                event,
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Focused(_)
            ) {
                return;
            }
            let minimized = handle.is_minimized().unwrap_or(false)
                || !handle.is_visible().unwrap_or(true);
            if last.replace(Some(minimized)) != Some(minimized) {
                commands::window_minimized_changed(handle.app_handle(), minimized);
            }
        });
    }
}

fn release_runtime_worker<T>(wait: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    if Handle::try_current().is_ok_and(|handle| handle.runtime_flavor() == RuntimeFlavor::MultiThread) {
        tokio::task::block_in_place(wait)
    } else {
        wait()
    }
}

fn wait_for_exit_checkpoint(
    checkpoint: impl Future<Output = Result<(), String>> + Send + 'static,
) -> Result<(), String> {
    let (done, result) = std::sync::mpsc::channel();
    // The Windows updater invokes its exit callback on a Tokio worker.
    // Schedule the checkpoint without entering that runtime recursively.
    let task = tauri::async_runtime::spawn(async move {
        let _ = done.send(checkpoint.await);
    });
    match release_runtime_worker(|| result.recv_timeout(Duration::from_millis(300))) {
        Ok(result) => result,
        Err(error) => {
            task.abort();
            Err(error.to_string())
        }
    }
}

fn checkpoint_soloist_cursor(app: &tauri::AppHandle) {
    let Some(router) = app.try_state::<Arc<playback_router::PlaybackRouter>>() else { return; };
    if !router.is_soloist_backend() {
        return;
    }
    let router = Arc::clone(router.inner());
    let app = app.clone();
    if let Err(error) = wait_for_exit_checkpoint(async move {
        router.checkpoint_soloist_cursor(&app).await
    }) {
        log::warn(&format!("could not checkpoint the Spotify Soloist cursor: {error}"));
    }
}

pub(crate) fn shutdown_for_exit(app: &tauri::AppHandle) {
    checkpoint_soloist_cursor(app);
    if let Some(soloist) = app.try_state::<Arc<soloist::SoloistManager>>() {
        soloist.shutdown_sync();
    }
    if let Some(host) = app.try_state::<Arc<EngineHost>>() {
        host.shutdown_engine();
    }
    if let Err(error) = app::flush_app_settings() {
        log::warn(&format!("could not flush settings before exit: {error}"));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    log::init(app::logs_dir());
    // Before anything reads the account's state: a presentation run must
    // never start as an ordinary one because its file was unusable.
    match presentation::from_environment() {
        Ok(Some(presentation)) => {
            log::info(&format!("presentation mode: {} library items", presentation.library.len()));
            presentation::install(Some(presentation));
        }
        Ok(None) => {}
        Err(error) => {
            log::error(&format!("presentation mode could not start: {error}"));
            eprintln!("Spotifine: presentation mode could not start: {error}");
            std::process::exit(2);
        }
    }
    let mut context = tauri::tauri_build_context!();
    if presentation::active() {
        // A private webview: search memory, pins and every other stored
        // preference start empty, and nothing the window stores outlives it.
        for window in &mut context.config_mut().app.windows {
            window.incognito = true;
        }
    }
    let commands: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
        commands::check_for_update,
        commands::relaunch_app,
        commands::play,
        commands::set_window_visible,
        commands::pause,
        commands::next,
        commands::previous,
        commands::seek,
        commands::set_volume,
        commands::set_shuffle,
        commands::set_repeat,
        commands::set_playback_speed,
        commands::play_queue,
        commands::play_playlist_row,
        commands::playlist_queue_status,
        commands::resume_playlist_queue,
        commands::play_only_track,
        commands::preview_track_edit,
        commands::restore_preview,
        commands::play_queue_index,
        commands::add_queue,
        commands::add_queue_batch,
        commands::play_next,
        commands::play_next_batch,
        commands::remove_queue,
        commands::remove_queue_batch,
        commands::move_queue,
        commands::move_upcoming,
        commands::clear_upcoming,
        commands::get_history,
        commands::clear_history,
        commands::get_track_waveform,
        commands::cancel_track_waveform,
        commands::get_track_edit,
        commands::save_track_edit,
        commands::delete_track_edit,
        commands::set_playlist_track_edit_enabled,
        commands::set_playlist_track_excluded,
        commands::search,
        commands::browse_playlist,
        commands::hydrate_library_covers,
        commands::browse_radio,
        commands::browse_playlist_recommendations,
        commands::browse_track,
        commands::browse_album,
        commands::browse_artist,
        commands::browse_artist_songwriter,
        commands::browse_artist_catalogue,
        commands::browse_liked_songs,
        commands::browse_show,
        commands::show_episode_index,
        commands::show_episode_rows,
        commands::search_show_episodes,
        commands::play_show_episodes,
        commands::close_show,
        commands::browse_episode,
        commands::browse_profile,
        commands::browse_track_credits,
        commands::browse_track_lyrics,
        commands::browse_canvas,
        commands::browse_followed_artists,
        commands::browse_saved_shows,
        commands::create_playlist,
        commands::rename_playlist,
        commands::delete_playlist,
        commands::follow_playlist,
        commands::create_folder,
        commands::rename_folder,
        commands::delete_folder,
        commands::move_library_item,
        commands::add_playlist_tracks,
        commands::remove_playlist_tracks,
        commands::reorder_playlist_tracks,
        commands::login,
        commands::logout,
        commands::set_normalisation,
        commands::set_soloist_quality,
        commands::set_freshness_shuffle,
        commands::list_audio_output_devices,
        commands::set_audio_output_device,
        commands::set_remember_device_volume,
        commands::set_spotify_listening_enabled,
        commands::personal_api_status,
        commands::personal_api_configure,
        commands::personal_api_authorize,
        commands::personal_api_disconnect,
        commands::personal_api_contains,
        commands::personal_api_set_saved,
        commands::personal_api_devices,
        commands::select_output,
        commands::get_state,
        commands::get_cache_stats,
        commands::clear_cache,
        commands::set_audio_cache_limit,
        commands::set_launch_at_login,
        commands::set_start_minimized,
        commands::set_minimize_to_tray,
        commands::set_animated_canvas,
        commands::set_devices_enabled,
        commands::soloist_status,
        commands::set_playback_backend,
        commands::soloist_set_api_key,
        commands::soloist_clear_api_key,
        commands::soloist_install_or_update,
        commands::soloist_reset_session,
        commands::enable_account_canvas,
        commands::touch_playlist,
        commands::touch_playlist_activity,
        commands::get_track_playlists,
        commands::get_presentation,
    ];
    tauri::Builder::default()
        // This MUST be the first plugin: its second-process callback runs
        // before setup, so no duplicate state or playback engine is created.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            #[cfg(windows)]
            tray::open(app);
            #[cfg(not(windows))]
            restore_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(autostart::init())
        // A presentation run refuses its writes here, before any command runs.
        .invoke_handler(move |invoke| {
            if presentation::refuses(invoke.message.command()) {
                invoke.resolver.reject(presentation::REFUSAL);
                return true;
            }
            commands(invoke)
        })
        .setup(|app| {
            let startup_settings = load_app_settings();

            let runtime = tauri::async_runtime::handle();
            let (host, lines) = EngineHost::start(runtime.inner())
                .map_err(std::io::Error::other)?;
            app.manage(host.clone());

            // Check OS launch-at-login registration off the UI thread.
            let autostart_app = app.handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                reconcile_autostart_preference(&autostart_app);
            });

            #[cfg(windows)]
            let tray_ready = tray::setup(app.handle(), startup_settings.minimize_to_tray);
            if let Some(window) = app.get_webview_window("main") {
                let restored = window_geometry::restore(&window);
                #[cfg(windows)]
                {
                    if startup_settings.start_minimized {
                        if let Err(error) = window.minimize() {
                            log::warn(&format!(
                                "could not minimize the main window at startup: {error}"
                            ));
                        }
                    }
                    // Keep the configured hidden window iconic for tray startup.
                    // A missing icon or failed minimize must leave it reachable.
                    let start_in_tray = tray_ready && startup_settings.start_minimized
                        && window.is_minimized().unwrap_or(false);
                    if !start_in_tray {
                        if let Err(error) = window.show() {
                            log::warn(&format!("could not show the main window at startup: {error}"));
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    // macOS requires ordering/showing the window before calling
                    // `minimize()`, and never calling `show()` afterward.
                    if let Err(error) = window.show() {
                        log::warn(&format!("could not show the main window at startup: {error}"));
                    }
                    if startup_settings.start_minimized {
                        if let Err(error) = window.minimize() {
                            log::warn(&format!(
                                "could not minimize the main window at startup: {error}"
                            ));
                        }
                    }
                }
                window_geometry::remember(window, restored);
            } else {
                log::warn("could not find the main window at startup");
            }

            // Keep ONLY `playlist_list.json` synchronous for first paint;
            // `playlist_membership.json` and `tracks/index.json` load
            // asynchronously via `spawn_blocking` in parallel with engine boot.
            let mut state = AppState::new(data_dir());
            let startup_account = state.select_last_account_list_only();
            app.manage(Mutex::new(state));

            // Resolve the initial local OS audio output endpoint off the UI thread
            // only when per-device volume memory is opted in (zero audio probe otherwise).
            if startup_settings.remember_device_volume && !presentation::active() {
                let initial_output_app = app.handle().clone();
                let initial_selected_output = startup_settings.audio_output_device.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let endpoint = renderer_engine::resolve_active_output_key(
                        initial_selected_output.as_deref(),
                    );
                    if let Some(endpoint) = endpoint {
                        let managed = initial_output_app.state::<Mutex<AppState>>();
                        let mut guard = managed.lock();
                        if guard.active_audio_endpoint.is_none() {
                            guard.active_audio_endpoint = Some(endpoint);
                        }
                    }
                });
            }
            if let Some((account, expected_generation, dir, gate)) = startup_account {
                let load_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    struct GateGuard(Arc<tokio::sync::watch::Sender<bool>>);
                    impl Drop for GateGuard {
                        fn drop(&mut self) {
                            self.0.send_replace(true);
                        }
                    }
                    let _guard = GateGuard(gate);
                    let loaded = tokio::task::spawn_blocking(move || {
                        (app::load_membership(&dir), app::load_tracks_index(&dir))
                    })
                    .await;
                    if let Ok((memberships, tracks_index)) = loaded {
                        let managed = load_app.state::<Mutex<AppState>>();
                        let mut guard = managed.lock();
                        guard.finish_last_account(&account, expected_generation, memberships, tracks_index);
                    }
                });
            }

            if let Some(window) = app.get_webview_window("main") {
                report_window_state(window);
            }
            let personal = personal_api::PersonalApi::new().map_err(std::io::Error::other)?;
            app.manage(personal.clone());

            let soloist = soloist::SoloistManager::new(
                app::soloist_dir(),
                startup_settings.audio_cache_limit_mb,
            );
            app.manage(soloist.clone());
            let mut soloist_status_rx = soloist.subscribe_status();
            let soloist_status_app = app.handle().clone();
            let soloist_status_mgr = soloist.clone();
            tauri::async_runtime::spawn(async move {
                use tauri::Emitter;
                loop {
                    match soloist_status_rx.recv().await {
                        Ok(status) => {
                            let _ = soloist_status_app.emit("soloist-status", status);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let _ = soloist_status_app.emit("soloist-status", soloist_status_mgr.status());
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            tauri::async_runtime::spawn(soloist_quality::watch(host.clone(), soloist.clone()));

            let soloist_backend = startup_settings.playback_backend == "soloist";

            let router = playback_router::PlaybackRouter::new(
                host.clone(),
                personal,
                soloist,
                startup_settings.devices_enabled,
                soloist_backend,
            );
            app.manage(router.clone());
            let output_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                router.initialize_soloist_backend().await;
                router.watch(output_app).await;
            });

            // Souvlaki needs the native window handle on Windows. On macOS it
            // attaches to the app's event loop without one.
            if let Some(window) = app.get_webview_window("main") {
                #[cfg(windows)]
                match window.hwnd() {
                    Ok(hwnd) => media_keys::init(app.handle().clone(), host.clone(), Some(hwnd.0 as usize)),
                    Err(error) => log::warn(&format!(
                        "could not get the main window handle for media keys: {error}"
                    )),
                }
                #[cfg(target_os = "macos")]
                {
                    let _ = window;
                    media_keys::init(app.handle().clone(), host.clone(), None);
                }
            } else {
                log::warn("could not find the main window for media keys");
            }

            // Mirror engine state into AppState and the frontend.
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(commands::consume_states(app_handle, lines));
            Ok(())
        })
        .register_asynchronous_uri_scheme_protocol("cover", |_context, request, responder| {
            tauri::async_runtime::spawn(async move {
                responder.respond(covers::serve_cover(request).await);
            });
        })
        .build(context)
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                shutdown_for_exit(app_handle);
            }
        });
}

#[cfg(test)]
#[tokio::test]
async fn updater_exit_checkpoint_works_from_a_runtime_worker() {
    let result = tauri::async_runtime::spawn(async {
        wait_for_exit_checkpoint(async { Err("could not save cursor".into()) })
    }).await.unwrap();
    assert_eq!(result.unwrap_err(), "could not save cursor");
}
