//! Shared runtime state and signal shutdown flag.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use wayland_client::protocol::{
    wl_compositor, wl_output, wl_pointer, wl_region, wl_seat, wl_shm, wl_surface,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::{dbus::DbusMonitor, metrics::WorkspaceMonitor, shm::ShmBuffer, text::TextRenderer};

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
    /// First output, used to position the panel under the Bluetooth label.
    pub(crate) output: Option<wl_output::WlOutput>,
    pub(crate) output_width: i32,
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
    /// Current panel surface size, driven by its text content.
    pub(crate) panel_width: u32,
    pub(crate) panel_height: u32,
    // True when visible text changed and a redraw is pending.
    pub(crate) dirty: bool,
    pub(crate) argb8888_supported: bool,
    // Text sampled on the one-second tick.
    pub(crate) workspace: String,
    pub(crate) workspace_monitor: WorkspaceMonitor,
    pub(crate) clock: String,
    pub(crate) metrics: String,
    /// Previous `/proc/stat` CPU sample, used to compute a delta percentage.
    pub(crate) cpu_prev: Option<(u64, u64)>,
    // Bluetooth indicator and expandable device panel.
    pub(crate) bluetooth_on: Option<bool>,
    pub(crate) bluetooth_devices: Vec<String>,
    pub(crate) panel_open: bool,
    pub(crate) panel_progress: f32,
    pub(crate) animation_deadline: Option<Instant>,
    pub(crate) panel_close_deadline: Option<Instant>,
    /// True after a click closes the panel; hover cannot reopen until leave.
    pub(crate) hover_suppressed: bool,
    pub(crate) pointer_x: f64,
    pub(crate) pointer_y: f64,
    pub(crate) pointer_on_bar: bool,
    pub(crate) pointer_on_panel: bool,
    // Notification and Bluetooth state from D-Bus.
    pub(crate) notifications: u32,
    /// False once the notification pipe reaches EOF; stops polling it.
    pub(crate) notifications_open: bool,
    pub(crate) dbus_monitor: Option<DbusMonitor>,
    /// Empty region applied to the panel while it is closed, so it takes no input.
    pub(crate) panel_input_region: Option<wl_region::WlRegion>,
    // Shaping, measurement, and raster cache for all text.
    pub(crate) text: TextRenderer,
}

/// Set by the SIGTERM/SIGINT handler so the main loop can tear down cleanly.
pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn request_shutdown(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

/// Turns SIGTERM and SIGINT into a normal loop exit instead of an abrupt kill.
pub fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            request_shutdown as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            request_shutdown as *const () as libc::sighandler_t,
        );
    }
}

/// Returns true after a shutdown signal was delivered.
pub fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::Relaxed)
}
