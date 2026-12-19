// Remembers the window's size and position between sessions
//
// Saving only on exit is not enough: Cmd+Q on macOS ends the process without returning
// from the event loop. Instead we look at the window twice a second and save once it has
// stopped moving.
//
// Units: sizes are logical, so a window looks equally big on any display. Positions are
// logical on macOS and physical elsewhere, because that is how each system lays out
// its monitors next to each other.

use crate::app_state::AppState;
use crate::core::settings::{WindowGeometry, WindowPosition};
use crate::MainWindow;
use log::{info, warn};
use slint::winit_030::{winit, WinitWindowAccessor};
use slint::{CloseRequestResponse, ComponentHandle, LogicalPosition, LogicalSize};
use slint::{PhysicalPosition, Timer, TimerMode};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

const CHECK_INTERVAL: Duration = Duration::from_millis(500);
const MIN_SIZE: f32 = 300.0; // Same as min-width and min-height in main.slint
const TITLE_BAR_HEIGHT: i32 = 30;
const MIN_VISIBLE_WIDTH: i32 = 80;

/// A monitor's area, in the same units as WindowPosition
#[derive(Debug, Clone, Copy)]
struct MonitorArea {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl MonitorArea {
    /// Whether enough of a window's title bar is on this monitor to grab it with the mouse
    fn shows_title_bar(&self, position: WindowPosition, window_width: i32) -> bool {
        let left = position.x.max(self.x);
        let right = (position.x.saturating_add(window_width)).min(self.x + self.width);
        let top = position.y.max(self.y);
        let bottom = (position.y.saturating_add(TITLE_BAR_HEIGHT)).min(self.y + self.height);
        right.saturating_sub(left) >= MIN_VISIBLE_WIDTH
            && bottom.saturating_sub(top) >= TITLE_BAR_HEIGHT / 2
    }

    fn center(&self, width: i32, height: i32) -> WindowPosition {
        WindowPosition {
            x: self.x + (self.width - width).max(0) / 2,
            y: self.y + (self.height - height).max(0) / 2,
        }
    }
}

/// Position units per logical pixel
fn position_scale(scale_factor: f64) -> f64 {
    if cfg!(target_os = "macos") {
        1.0
    } else {
        scale_factor
    }
}

fn monitor_area(monitor: &winit::monitor::MonitorHandle) -> MonitorArea {
    // winit reports physical pixels, scaled by the monitor's own factor on macOS
    let divisor = monitor.scale_factor() / position_scale(monitor.scale_factor());
    let convert = |value: f64| (value / divisor).round() as i32;
    MonitorArea {
        x: convert(monitor.position().x.into()),
        y: convert(monitor.position().y.into()),
        width: convert(monitor.size().width.into()),
        height: convert(monitor.size().height.into()),
    }
}

fn set_size(window: &slint::Window, width: f32, height: f32) {
    window.set_size(LogicalSize::new(width.max(MIN_SIZE), height.max(MIN_SIZE)));
}

fn set_position(window: &slint::Window, position: WindowPosition) {
    if cfg!(target_os = "macos") {
        window.set_position(LogicalPosition::new(position.x as f32, position.y as f32));
    } else {
        window.set_position(PhysicalPosition::new(position.x, position.y));
    }
}

/// Read the current geometry, or None while minimized or fullscreen.
/// A maximized window keeps the size and position it had before, so it can be restored.
fn read_geometry(window: &slint::Window, before: Option<WindowGeometry>) -> Option<WindowGeometry> {
    let (position, maximized) = window.with_winit_window(|winit_window| {
        if winit_window.is_minimized() == Some(true) || winit_window.fullscreen().is_some() {
            return None;
        }
        // Wayland does not tell applications where their windows are
        let position = winit_window.outer_position().ok().map(|position| {
            let scale_factor = winit_window.scale_factor();
            let divisor = scale_factor / position_scale(scale_factor);
            WindowPosition {
                x: (f64::from(position.x) / divisor).round() as i32,
                y: (f64::from(position.y) / divisor).round() as i32,
            }
        });
        Some((position, winit_window.is_maximized()))
    })??;

    if let (true, Some(before)) = (maximized, before) {
        return Some(WindowGeometry {
            maximized,
            ..before
        });
    }
    let size = window.size().to_logical(window.scale_factor());
    Some(WindowGeometry {
        width: size.width.round(),
        height: size.height.round(),
        position,
        maximized,
    })
}

/// Finish restoring once the window exists and the monitors are known
fn finish_restore(window: &slint::Window, saved: WindowGeometry) {
    let Some((monitors, primary, scale_factor)) = window.with_winit_window(|winit_window| {
        let monitors: Vec<MonitorArea> = winit_window
            .available_monitors()
            .map(|monitor| monitor_area(&monitor))
            .collect();
        let primary = winit_window.primary_monitor().map(|m| monitor_area(&m));
        (monitors, primary, winit_window.scale_factor())
    }) else {
        return;
    };

    // Apply the geometry again: macOS places the content rather than the frame when creating
    // a window, and the menu bar takes its height from the content on Windows. Without this
    // the window would move or shrink a little every time the app starts.
    let scale = position_scale(scale_factor) as f32;
    let width = (saved.width * scale) as i32;
    match (saved.position, primary.or(monitors.first().copied())) {
        (Some(position), _) if monitors.iter().any(|m| m.shows_title_bar(position, width)) => {
            set_size(window, saved.width, saved.height);
            set_position(window, position);
        }
        (Some(position), Some(monitor)) => {
            warn!("Saved window position {position:?} is off screen, centering instead");
            let width = saved.width.min(monitor.width as f32 / scale);
            let height = saved.height.min(monitor.height as f32 / scale);
            set_size(window, width, height);
            set_position(
                window,
                monitor.center((width * scale) as i32, (height * scale) as i32),
            );
        }
        _ => set_size(window, saved.width, saved.height),
    }
    if saved.maximized {
        window.set_maximized(true);
    }
}

#[derive(Default)]
struct Tracker {
    restored: bool,
    /// Geometry on disk, or where the window ended up at startup. Comparing with the latter
    /// means we only save what the user changed, and a window that was centered because its
    /// monitor is unplugged goes back once the monitor returns.
    known: Option<WindowGeometry>,
    last_seen: Option<WindowGeometry>,
}

impl Tracker {
    /// Returns the geometry to save, if it changed and has settled
    fn update(&mut self, current: WindowGeometry, closing: bool) -> Option<WindowGeometry> {
        if !self.restored {
            return None;
        }
        let settled = closing || self.last_seen == Some(current);
        self.last_seen = Some(current);
        if !settled {
            return None;
        }
        let changed = self.known.is_some_and(|known| known != current);
        self.known = Some(current);
        changed.then_some(current)
    }
}

fn check(window: &slint::Window, tracker: &RefCell<Tracker>, app_state: &AppState, closing: bool) {
    let mut tracker = tracker.borrow_mut();
    let before = tracker.known.or_else(|| app_state.get_window_geometry());
    if let Some(current) = read_geometry(window, before) {
        if let Some(geometry) = tracker.update(current, closing) {
            info!("Window changed to {geometry:?}");
            app_state.set_window_geometry(geometry);
        }
    }
}

/// Restore the saved geometry and keep it up to date. Call before showing the window,
/// and keep the returned timer for as long as the window is open.
pub fn restore_and_track(ui: &MainWindow, app_state: &AppState) -> Timer {
    let saved = app_state.get_window_geometry();
    let tracker = Rc::new(RefCell::new(Tracker::default()));

    if let Some(saved) = saved {
        set_size(ui.window(), saved.width, saved.height);
        if let Some(position) = saved.position {
            set_position(ui.window(), position);
        }
    }

    let ui_weak = ui.as_weak();
    let tracker_for_restore = tracker.clone();
    let restore = slint::spawn_local(async move {
        let Some(ui) = ui_weak.upgrade() else { return };
        if let Err(e) = ui.window().winit_window().await {
            warn!("Window size and position will not be remembered: {e}");
            return;
        }
        if let Some(saved) = saved {
            finish_restore(ui.window(), saved);
        }
        tracker_for_restore.borrow_mut().restored = true;
    });
    if let Err(e) = restore {
        warn!("Could not restore the window: {e}");
    }

    let ui_weak = ui.as_weak();
    let tracker_for_close = tracker.clone();
    let state_for_close = app_state.clone();
    ui.window().on_close_requested(move || {
        if let Some(ui) = ui_weak.upgrade() {
            check(ui.window(), &tracker_for_close, &state_for_close, true);
        }
        CloseRequestResponse::HideWindow
    });

    let timer = Timer::default();
    let ui_weak = ui.as_weak();
    let app_state = app_state.clone();
    timer.start(TimerMode::Repeated, CHECK_INTERVAL, move || {
        if let Some(ui) = ui_weak.upgrade() {
            check(ui.window(), &tracker, &app_state, false);
        }
    });
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPTOP: MonitorArea = MonitorArea {
        x: 0,
        y: 0,
        width: 1512,
        height: 982,
    };

    fn at(x: i32, y: i32) -> WindowPosition {
        WindowPosition { x, y }
    }

    fn geometry(x: i32) -> WindowGeometry {
        WindowGeometry {
            width: 360.0,
            height: 600.0,
            position: Some(at(x, 100)),
            maximized: false,
        }
    }

    #[test]
    fn title_bar_must_be_reachable() {
        assert!(LAPTOP.shows_title_bar(at(100, 100), 360));
        assert!(LAPTOP.shows_title_bar(at(-200, 100), 360)); // Partly outside
        assert!(!LAPTOP.shows_title_bar(at(-350, 100), 360));
        assert!(!LAPTOP.shows_title_bar(at(1600, 100), 360)); // Unplugged monitor to the right
        assert!(!LAPTOP.shows_title_bar(at(100, -600), 360)); // Only the lower part visible
        assert!(!LAPTOP.shows_title_bar(at(100, 980), 360));
        assert!(!LAPTOP.shows_title_bar(at(i32::MAX, i32::MIN), 360));
    }

    #[test]
    fn centers_on_monitor() {
        assert_eq!(LAPTOP.center(512, 582), at(500, 200));
        assert_eq!(LAPTOP.center(3000, 2000), at(0, 0));
    }

    #[test]
    fn saves_only_settled_changes() {
        let mut tracker = Tracker::default();
        assert_eq!(tracker.update(geometry(1), false), None); // Not restored yet
        tracker.restored = true;
        assert_eq!(tracker.update(geometry(1), false), None);
        assert_eq!(tracker.update(geometry(1), false), None); // Startup position
        assert_eq!(tracker.update(geometry(2), false), None); // Still moving
        assert_eq!(tracker.update(geometry(3), false), None);
        assert_eq!(tracker.update(geometry(3), false), Some(geometry(3)));
        assert_eq!(tracker.update(geometry(3), false), None); // Already saved
        assert_eq!(tracker.update(geometry(4), true), Some(geometry(4))); // Closing
    }
}
