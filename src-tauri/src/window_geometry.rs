//! Reopens the main window where it was left. Geometry is read once movement
//! has settled, never per event: Windows reports a maximize's new position
//! before its state, and macOS animates zooming through ordinary sizes. Saving
//! then too means no exit path (tray, updater, logoff) has to remember to.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{LogicalPosition, LogicalSize, PhysicalPosition, WebviewWindow, WindowEvent};

use crate::{app, log};

const SETTLE: Duration = Duration::from_millis(500);
/// Windows extends a frameless window's position past its visible edge by an
/// invisible resize border, which may hang off the screen (logical pixels).
const BORDER: f64 = 12.0;

/// The window's last normal (not maximized) place. The position is in physical
/// pixels, which identify a monitor; the size is logical, so that it looks the
/// same on a monitor with another scale.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct WindowGeometry {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    maximized: bool,
}

/// A monitor's area without the taskbar or menu bar, in physical pixels.
#[derive(Clone, Copy)]
struct Screen {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
}

impl Screen {
    fn new(monitor: &tauri::Monitor) -> Self {
        let area = monitor.work_area();
        Self {
            x: area.position.x.into(),
            y: area.position.y.into(),
            width: area.size.width.into(),
            height: area.size.height.into(),
            scale: monitor.scale_factor(),
        }
    }

    fn overlap(&self, x: f64, y: f64, width: f64, height: f64) -> f64 {
        let across = (x + width).min(self.x + self.width) - x.max(self.x);
        let down = (y + height).min(self.y + self.height) - y.max(self.y);
        across.max(0.0) * down.max(0.0)
    }
}

/// Leaves a window that is fully on screen alone, even across two monitors.
/// Any other is moved, and shrunk if it must be, onto the monitor showing most
/// of it, or centered on the first one. Returns that monitor's scale with it.
fn fit(saved: WindowGeometry, screens: &[Screen]) -> Option<(WindowGeometry, f64)> {
    let shown = |screen: &Screen| {
        screen.overlap(saved.x, saved.y, saved.width * screen.scale, saved.height * screen.scale)
    };
    let mut screen = screens.first()?;
    for other in &screens[1..] {
        if shown(other) > shown(screen) {
            screen = other;
        }
    }
    let border = BORDER * screen.scale;
    let (width, height) = (saved.width * screen.scale, saved.height * screen.scale);
    let (inner_width, inner_height) = (width - 2.0 * border, height - 2.0 * border);
    let covered: f64 = screens
        .iter()
        .map(|screen| screen.overlap(saved.x + border, saved.y + border, inner_width, inner_height))
        .sum();
    if covered >= inner_width * inner_height - 1.0 {
        return Some((saved, screen.scale));
    }
    let offscreen = shown(screen) == 0.0;
    let place = |at: f64, length: f64, start: f64, available: f64| {
        let length = length.min(available - 2.0 * border);
        let room = available - 2.0 * border - length;
        let at = if offscreen { start + room / 2.0 } else { at.clamp(start, start + room) };
        (at.round(), length / screen.scale)
    };
    let (x, width) = place(saved.x, width, screen.x, screen.width);
    let (y, height) = place(saved.y, height, screen.y, screen.height);
    Some((WindowGeometry { x, y, width, height, ..saved }, screen.scale))
}

fn path() -> std::path::PathBuf {
    app::data_dir().join("window.json")
}

fn load() -> Option<WindowGeometry> {
    let bytes = std::fs::read(path()).ok()?;
    let saved: WindowGeometry = serde_json::from_slice(&bytes).ok()?;
    (saved.width > 0.0 && saved.height > 0.0).then_some(saved)
}

/// Puts the still hidden window where it was left. Maximizing it only takes
/// effect once it is shown, or opened after a minimized start.
pub fn restore(window: &WebviewWindow) -> Option<WindowGeometry> {
    if crate::presentation::active() {
        return None;
    }
    let saved = load()?;
    place(window, saved).unwrap_or_else(|error| {
        log::warn(&format!("could not restore the window's place: {error}"));
        None
    })
}

fn place(window: &WebviewWindow, saved: WindowGeometry) -> tauri::Result<Option<WindowGeometry>> {
    let primary = window.primary_monitor()?.map(|monitor| *monitor.position());
    let mut monitors = window.available_monitors()?;
    monitors.sort_by_key(|monitor| Some(*monitor.position()) != primary);
    let screens: Vec<Screen> = monitors.iter().map(Screen::new).collect();
    let Some((geometry, scale)) = fit(saved, &screens) else { return Ok(None) };
    let size = LogicalSize::new(geometry.width, geometry.height);
    if cfg!(target_os = "macos") {
        // Its windows are placed in logical coordinates across all monitors.
        window.set_size(size)?;
        window.set_position(LogicalPosition::new(geometry.x / scale, geometry.y / scale))?;
    } else {
        // Moving first settles the scale that the size is converted with.
        window.set_position(PhysicalPosition::new(geometry.x, geometry.y))?;
        window.set_size(size)?;
    }
    if geometry.maximized {
        window.maximize()?;
    }
    Ok(Some(geometry))
}

/// What the window shows now, or `None` while it says nothing about where it
/// belongs: minimized (Windows parks it at -32000), hidden or full screen.
fn current(window: &WebviewWindow, last: Option<WindowGeometry>) -> tauri::Result<Option<WindowGeometry>> {
    if window.is_minimized()? || !window.is_visible()? || window.is_fullscreen()? {
        return Ok(None);
    }
    if window.is_maximized()? {
        return Ok(last.map(|last| WindowGeometry { maximized: true, ..last }));
    }
    let position = window.outer_position()?;
    #[cfg(not(target_os = "macos"))]
    let size = window.inner_size()?;
    // The title bar is drawn over the content, and `set_size` excludes it.
    #[cfg(target_os = "macos")]
    let size = {
        let mut size = window.outer_size()?;
        size.height = size.height.saturating_sub((window.inner_position()?.y - position.y).max(0) as u32);
        size
    };
    let size = size.to_logical::<f64>(window.scale_factor()?);
    Ok(Some(WindowGeometry {
        x: position.x.into(), y: position.y.into(), width: size.width, height: size.height, maximized: false,
    }))
}

/// Saves the window's geometry from here on, starting from what was restored.
pub fn remember(window: WebviewWindow, restored: Option<WindowGeometry>) {
    if crate::presentation::active() {
        return;
    }
    let last = Arc::new(Mutex::new(restored));
    let save = {
        let window = window.clone();
        move || {
            // Asks the UI thread, so nothing may be locked meanwhile.
            let before = *last.lock().unwrap();
            let Ok(Some(now)) = current(&window, before) else { return };
            if before != Some(now) {
                *last.lock().unwrap() = Some(now);
                app::write_json_cache(path(), &now);
            }
        }
    };
    let changed = Arc::new(tokio::sync::Notify::new());
    // Where a first launch opened counts even if it is never moved.
    changed.notify_one();
    let notify = changed.clone();
    let save_now = save.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Moved(_) | WindowEvent::Resized(_) => notify.notify_one(),
        WindowEvent::CloseRequested { .. } => save_now(),
        _ => {}
    });
    tauri::async_runtime::spawn(async move {
        loop {
            changed.notified().await;
            while tokio::time::timeout(SETTLE, changed.notified()).await.is_ok() {}
            save();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY: Screen = Screen { x: 0.0, y: 0.0, width: 1920.0, height: 1040.0, scale: 1.0 };
    const RIGHT: Screen = Screen { x: 1920.0, y: 0.0, width: 1920.0, height: 1040.0, scale: 1.0 };
    const LEFT_4K: Screen = Screen { x: -3840.0, y: 0.0, width: 3840.0, height: 2100.0, scale: 2.0 };

    fn at(x: f64, y: f64, width: f64, height: f64) -> WindowGeometry {
        WindowGeometry { x, y, width, height, maximized: false }
    }

    fn fitted(saved: WindowGeometry, screens: &[Screen]) -> WindowGeometry {
        fit(saved, screens).unwrap().0
    }

    #[test]
    fn a_window_on_screen_reopens_exactly_where_it_was() {
        for (saved, screens) in [
            (at(300.0, 200.0, 1200.0, 800.0), &[PRIMARY][..]),
            // Snapped left: the invisible border hangs off the edge.
            (at(-8.0, 0.0, 960.0, 1032.0), &[PRIMARY]),
            (at(2200.0, 100.0, 1200.0, 800.0), &[PRIMARY, RIGHT]),
            (at(1500.0, 100.0, 1200.0, 800.0), &[PRIMARY, RIGHT]),
            // 1200 logical pixels are 2400 physical ones over there.
            (at(-3000.0, 100.0, 1200.0, 800.0), &[PRIMARY, LEFT_4K]),
        ] {
            assert_eq!(fitted(saved, screens), saved);
        }
        assert_eq!(fit(at(-3000.0, 100.0, 1200.0, 800.0), &[PRIMARY, LEFT_4K]).unwrap().1, 2.0);
    }

    #[test]
    fn a_window_whose_monitor_is_gone_is_centered_on_the_primary_one() {
        assert_eq!(fitted(at(2200.0, 100.0, 1200.0, 800.0), &[PRIMARY]), at(348.0, 108.0, 1200.0, 800.0));
        assert_eq!(fitted(at(-3000.0, 100.0, 1200.0, 800.0), &[PRIMARY]), at(348.0, 108.0, 1200.0, 800.0));
        let maximized = WindowGeometry { maximized: true, ..at(2200.0, 100.0, 1200.0, 800.0) };
        assert!(fitted(maximized, &[PRIMARY]).maximized, "it still opens maximized");
        assert!(fit(maximized, &[]).is_none());
    }

    #[test]
    fn a_window_partly_off_screen_moves_only_as_far_as_it_must() {
        assert_eq!(fitted(at(1000.0, 100.0, 1200.0, 800.0), &[PRIMARY]), at(696.0, 100.0, 1200.0, 800.0));
        assert_eq!(fitted(at(300.0, -400.0, 1200.0, 800.0), &[PRIMARY]), at(300.0, 0.0, 1200.0, 800.0));
        // Most of it shows on the right monitor, which became shorter.
        let short = Screen { height: 900.0, ..RIGHT };
        assert_eq!(fitted(at(2000.0, 200.0, 1200.0, 800.0), &[PRIMARY, short]), at(2000.0, 76.0, 1200.0, 800.0));
    }

    #[test]
    fn a_window_larger_than_its_monitor_shrinks_to_it() {
        assert_eq!(fitted(at(100.0, 100.0, 3000.0, 2000.0), &[PRIMARY]), at(0.0, 0.0, 1896.0, 1016.0));
        // The monitor kept its pixels but now shows everything at twice the size.
        let scaled = Screen { scale: 2.0, ..PRIMARY };
        assert_eq!(fitted(at(100.0, 100.0, 1200.0, 800.0), &[scaled]), at(0.0, 0.0, 936.0, 496.0));
    }
}
