//! Event-loop state and the Bluetooth panel geometry/animation helpers.

use std::{
    io::{self, Read},
    time::Instant,
};

use wayland_client::protocol::{wl_compositor, wl_pointer, wl_seat, wl_shm, wl_surface};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::config::{
    BAR_HEIGHT, BT_HIT_LEFT, BT_HIT_RIGHT, PANEL_CHAR_WIDTH, PANEL_LIST_Y, PANEL_MAX_CHARS,
    PANEL_MAX_DEVICES, PANEL_PAD_X, PANEL_PAD_Y, PANEL_ROW_HEIGHT,
};
use crate::dbus::DbusMonitor;
use crate::shm::ShmBuffer;

/// User data marking the bar's layer surface and buffers.
pub(crate) struct BarRole;
/// User data marking the panel's layer surface and buffers.
pub(crate) struct PanelRole;

/// All runtime state owned by the single-threaded event loop.
pub(crate) struct State {
    /// False when the compositor closes the surface or setup fails.
    pub(crate) running: bool,
    // Wayland globals discovered from the registry.
    pub(crate) compositor: Option<wl_compositor::WlCompositor>,
    pub(crate) shm: Option<wl_shm::WlShm>,
    pub(crate) layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pub(crate) seat: Option<wl_seat::WlSeat>,
    // Surface roles created during startup.
    pub(crate) surface: Option<wl_surface::WlSurface>,
    pub(crate) layer_surface: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    pub(crate) pointer: Option<wl_pointer::WlPointer>,
    // One retained frame and its reuse gate.
    pub(crate) buffer: Option<ShmBuffer>,
    pub(crate) buffer_released: bool,
    // Separate overlay surface for the expandable Bluetooth panel.
    pub(crate) panel_surface: Option<wl_surface::WlSurface>,
    pub(crate) panel_layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    pub(crate) panel_buffer: Option<ShmBuffer>,
    pub(crate) panel_released: bool,
    pub(crate) panel_configured: bool,
    pub(crate) panel_detached: bool,
    /// Current panel surface size, driven by its text content.
    pub(crate) panel_width: u32,
    pub(crate) panel_height: u32,
    // True when visible text changed and a redraw is pending.
    pub(crate) dirty: bool,
    pub(crate) argb8888_supported: bool,
    // Text sampled on the one-second tick.
    pub(crate) workspace: String,
    pub(crate) clock: String,
    pub(crate) metrics: String,
    /// Previous `/proc/stat` CPU sample, used to compute a delta percentage.
    pub(crate) cpu_prev: Option<(u64, u64)>,
    /// Seconds since startup, used to refresh Bluetooth state periodically.
    pub(crate) ticks: u32,
    // Bluetooth indicator and expandable device panel.
    pub(crate) bluetooth_on: Option<bool>,
    pub(crate) bluetooth_devices: Vec<String>,
    pub(crate) panel_open: bool,
    pub(crate) panel_progress: f32,
    pub(crate) animation_deadline: Option<Instant>,
    pub(crate) panel_close_deadline: Option<Instant>,
    pub(crate) input_dirty: bool,
    pub(crate) pointer_x: f64,
    pub(crate) pointer_y: f64,
    pub(crate) pointer_on_bar: bool,
    // Notification and Bluetooth state from D-Bus.
    pub(crate) notifications: u32,
    pub(crate) dbus_monitor: Option<DbusMonitor>,
}

/// Drains notification events from the D-Bus worker and counts them.
pub(crate) fn drain_notifications(state: &mut State) {
    let Some(monitor) = state.dbus_monitor.as_ref() else {
        return;
    };

    let mut chunk = [0u8; 64];
    let mut count = 0u32;

    loop {
        match (&monitor.reader).read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                count += chunk[..read].iter().filter(|byte| **byte == b'N').count() as u32;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }

    if count > 0 {
        state.notifications = state.notifications.saturating_add(count);
        state.dirty = true;
    }
}

/// Copies the latest BlueZ snapshot into the bar state.
///
/// Cheap: reads a shared mutex value, no D-Bus call and no subprocess.
pub(crate) fn sync_bluetooth(state: &mut State) {
    let Some(snapshot) = state
        .dbus_monitor
        .as_ref()
        .map(DbusMonitor::bluetooth_snapshot)
    else {
        return;
    };

    if snapshot.powered == state.bluetooth_on && snapshot.devices == state.bluetooth_devices {
        return;
    }

    let devices_changed = snapshot.devices != state.bluetooth_devices;
    state.bluetooth_on = snapshot.powered;
    state.bluetooth_devices = snapshot.devices;
    state.dirty = true;

    if devices_changed && state.panel_open {
        resize_panel(state);
    }
}

/// Returns the panel size needed for the current title and device list.
///
/// Width follows the longest visible line; height follows the number of rows.
pub(crate) fn panel_size(devices: &[String]) -> (u32, u32) {
    let mut max_chars = "BLUETOOTH DEVICES".len() as u32;
    let mut rows = 0;

    if devices.is_empty() {
        max_chars = max_chars.max("NO DEVICES".len() as u32);
    } else {
        for device in devices.iter().take(PANEL_MAX_DEVICES) {
            max_chars = max_chars.max(device.chars().take(PANEL_MAX_CHARS).count() as u32);
            rows += 1;
        }
    }

    let width = max_chars * PANEL_CHAR_WIDTH + PANEL_PAD_X;
    let height = if rows == 0 {
        PANEL_LIST_Y + 14 + PANEL_PAD_Y
    } else {
        PANEL_LIST_Y + (rows as u32 - 1) * PANEL_ROW_HEIGHT + 14 + PANEL_PAD_Y
    };

    (width, height)
}

/// Applies a new panel surface size when the text content no longer fits.
pub(crate) fn resize_panel(state: &mut State) {
    let (width, height) = panel_size(&state.bluetooth_devices);
    if width == state.panel_width && height == state.panel_height {
        return;
    }

    state.panel_width = width;
    state.panel_height = height;

    if let Some(layer_surface) = state.panel_layer.as_ref() {
        layer_surface.set_size(width, height);
    }

    // Commit with no new buffer so the compositor applies the size and sends
    // a `Configure`; the buffer is reallocated in that handler.
    if let Some(surface) = state.panel_surface.as_ref() {
        surface.commit();
    }
}

/// Opens or closes the panel and starts the reveal animation.
pub(crate) fn set_panel_open(state: &mut State, open: bool) {
    if state.panel_open == open {
        return;
    }

    state.panel_open = open;
    state.animation_deadline = Some(Instant::now());
    state.panel_close_deadline = None;
    state.panel_detached = false;
    state.panel_released = true;
    state.dirty = true;

    if open {
        sync_bluetooth(state);
        resize_panel(state);
    }
}

/// Returns true when bar-local `(x, y)` is inside the Bluetooth hit area.
pub(crate) fn over_bluetooth(x: f64, y: f64) -> bool {
    y < BAR_HEIGHT as f64 && x >= BT_HIT_LEFT as f64 && x <= BT_HIT_RIGHT as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_hover_hit_test_checks_bounds() {
        assert!(over_bluetooth(BT_HIT_LEFT as f64, 10.0));
        assert!(over_bluetooth(BT_HIT_RIGHT as f64, 10.0));
        assert!(!over_bluetooth(BT_HIT_LEFT as f64 - 1.0, 10.0));
        assert!(!over_bluetooth(BT_HIT_RIGHT as f64 + 1.0, 10.0));
        assert!(!over_bluetooth(600.0, BAR_HEIGHT as f64));
    }

    #[test]
    fn panel_size_follows_content() {
        assert_eq!(panel_size(&[]), (228, 54));
        assert_eq!(panel_size(&["X".to_string()]), (228, 54));

        let devices: Vec<String> = (0..5).map(|_| "A".repeat(30)).collect();
        assert_eq!(panel_size(&devices), (360, 114));
    }
}
