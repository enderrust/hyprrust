//! Shared runtime state and signal shutdown flag.

use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime},
};

use wayland_client::protocol::{wl_compositor, wl_shm, wl_surface};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::{
    config::Config,
    metrics::{MetricPaths, SystemMetrics, WorkspaceMonitor},
    shm::ShmBuffer,
    text::TextRenderer,
};

/// User data marking the bar's layer surface and buffers.
pub(crate) struct BarRole;

/// All runtime state owned by the single-threaded event loop.
pub(crate) struct State {
    /// False when the compositor closes the surface or setup fails.
    pub(crate) running: bool,
    /// Last good configuration and where it came from.
    pub(crate) config: Config,
    pub(crate) config_path: PathBuf,
    pub(crate) config_mtime: Option<SystemTime>,
    /// Short message shown in the bar after a rejected config reload.
    pub(crate) config_error: Option<String>,
    // Wayland globals discovered from the registry.
    pub(crate) compositor: Option<wl_compositor::WlCompositor>,
    pub(crate) shm: Option<wl_shm::WlShm>,
    pub(crate) layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    // Surface roles created during startup.
    pub(crate) surface: Option<wl_surface::WlSurface>,
    pub(crate) layer_surface: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    // One retained frame and its reuse gate.
    pub(crate) buffer: Option<ShmBuffer>,
    pub(crate) buffer_released: bool,
    // True when visible text changed and a redraw is pending.
    pub(crate) dirty: bool,
    pub(crate) argb8888_supported: bool,
    // Text sampled on the periodic tick.
    pub(crate) workspace_name: String,
    pub(crate) window_title: String,
    pub(crate) window_class: String,
    pub(crate) workspace_monitor: WorkspaceMonitor,
    /// Signature of all configured clock formats, used to detect changes.
    pub(crate) clock: String,
    pub(crate) metrics: SystemMetrics,
    /// Tick counter that paces slow metric reads.
    pub(crate) metrics_tick: u64,
    /// Event-loop period derived from the configured modules.
    pub(crate) tick_interval: Duration,
    /// Resolved sysfs paths, so idle ticks do not rescan directories.
    pub(crate) metric_paths: MetricPaths,
    /// Previous `/proc/stat` CPU sample, used to compute a delta percentage.
    pub(crate) cpu_prev: Option<(u64, u64)>,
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
