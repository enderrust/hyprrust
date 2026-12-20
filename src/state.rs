//! Shared runtime state and signal shutdown flag.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};

use wayland_client::protocol::{
    wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region, wl_seat, wl_shm, wl_surface,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::{
    config::Config,
    dbus::DbusMonitor,
    hypr::WorkspaceMonitor,
    metrics::{MetricPaths, SystemMetrics},
    shm::ShmBuffer,
    text::TextRenderer,
};

/// User data marking a layer surface: which kind it is, plus the
/// stable output id for the per-output kinds (bar, wallpaper). All
/// layer surfaces share one creation helper, one configure dispatch,
/// and one buffer-release dispatch in `wayland.rs`; the per-kind
/// state structs keep only their domain fields.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SurfaceRole {
    Bar(u32),
    Wallpaper(u32),
    Panel,
    Transient,
}

/// One output's wallpaper background surface and its single frame.
pub(crate) struct WallpaperSurface {
    pub(crate) id: u32,
    pub(crate) path: PathBuf,
    pub(crate) surface: Option<wl_surface::WlSurface>,
    pub(crate) layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    pub(crate) buffer: Option<ShmBuffer>,
    pub(crate) released: bool,
    pub(crate) dirty: bool,
    pub(crate) logical_w: u32,
    pub(crate) logical_h: u32,
    pub(crate) frame: Option<crate::wallpaper::Frame>,
}

/// One bound `wl_output` and what it has told us so far.
pub(crate) struct OutputInfo {
    pub(crate) id: u32,
    pub(crate) obj: wl_output::WlOutput,
    pub(crate) name: String,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) x: i32,
    pub(crate) scale: i32,
    pub(crate) done: bool,
}

/// Fractional scale objects for one bar (None when the compositor does
/// not advertise the protocols; integer `wl_output.scale` is used then).
pub(crate) struct BarSurface {
    pub(crate) id: u32,
    pub(crate) surface: Option<wl_surface::WlSurface>,
    pub(crate) layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    pub(crate) buffer: Option<ShmBuffer>,
    pub(crate) released: bool,
    pub(crate) dirty: bool,
    pub(crate) layout: crate::draw::BarLayout,
    pub(crate) hover_module: Option<usize>,
    pub(crate) printed: bool,
    /// Last logical size from layer configure, for fractional reallocs.
    pub(crate) logical_w: u32,
    pub(crate) logical_h: u32,
    /// Preferred fractional scale in 1/120 units (120 = 1.0).
    pub(crate) frac120: u32,
    pub(crate) fractional: Option<wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1>,
    pub(crate) viewport: Option<wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport>,
    /// Merged per-output config when a `[[output]]` override matches.
    pub(crate) config_override: Option<std::rc::Rc<crate::config::Config>>,
    /// True while fullscreen auto-hide has blanked this bar.
    pub(crate) hidden_applied: bool,
    /// Empty input region applied while hidden (created at bar creation).
    pub(crate) empty_region: Option<wl_region::WlRegion>,
}
/// Transient surface for notification toasts and volume/brightness OSDs.
///
/// Deliberately independent of the popup panel: a toast or OSD never
/// hijacks, closes, or is blocked by an open popup. One slot only —
/// the newest transient replaces the showing one and resets its
/// deadline; the surface is destroyed outright on expiry, so an idle
/// desktop pays nothing for the feature.
#[derive(Default)]
pub(crate) struct TransientState {
    pub(crate) surface: Option<wl_surface::WlSurface>,
    pub(crate) layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    pub(crate) buffer: Option<ShmBuffer>,
    pub(crate) released: bool,
    pub(crate) configured: bool,
    pub(crate) output: Option<u32>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) title: String,
    pub(crate) rows: Vec<String>,
    /// Panel styling snapshot taken at show time.
    pub(crate) panel: Option<crate::config::PanelConfig>,
    pub(crate) deadline: Option<Instant>,
    /// When the current transient was shown (slide/fade-in progress).
    pub(crate) shown_at: Option<Instant>,
    pub(crate) dirty: bool,
}

/// Linux input event code for the left mouse button.
pub(crate) const BTN_LEFT: u32 = 0x110;
/// Linux input event code for the right mouse button.
pub(crate) const BTN_RIGHT: u32 = 0x111;
/// Linux input event code for the middle mouse button.
pub(crate) const BTN_MIDDLE: u32 = 0x112;
/// Layer-shell namespace. Compositors use this to identify the surface.
pub(crate) const APP_ID: &str = "hyprrust";
/// Hyprland workspace/window label state, fed by `hypr::WorkspaceMonitor`.
pub(crate) struct WorkspaceState {
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) class: String,
    pub(crate) active_address: Option<String>,
    pub(crate) occupied: Vec<String>,
    pub(crate) urgent: Vec<String>,
    pub(crate) submap: Option<String>,
    pub(crate) layout: String,
    pub(crate) active_by_monitor: std::collections::HashMap<String, String>,
    pub(crate) occupied_by_monitor: std::collections::HashMap<String, Vec<String>>,
    pub(crate) fullscreen_by_monitor:
        std::collections::HashMap<String, std::collections::HashSet<String>>,
    pub(crate) maximized_by_monitor:
        std::collections::HashMap<String, std::collections::HashSet<String>>,
    pub(crate) covering_by_monitor:
        std::collections::HashMap<String, std::collections::HashSet<String>>,
    pub(crate) monitor: WorkspaceMonitor,
}

/// External `custom`/`exec:` command execution: cached output, due times,
/// and worker results awaiting application on the event-loop thread.
pub(crate) struct CommandState {
    /// Cached output of every `custom`/`exec:` module, indexed by module.
    pub(crate) outputs: Vec<String>,
    pub(crate) next: Vec<Instant>,
    /// Completed command output awaiting application on the event-loop thread.
    pub(crate) results: std::sync::mpsc::Receiver<(usize, u64, String)>,
    pub(crate) sender: std::sync::mpsc::Sender<(usize, u64, String)>,
    pub(crate) running: HashMap<usize, u64>,
    pub(crate) generation: u64,
}

/// Popup panel surface, content, and interaction state.
pub(crate) struct PanelState {
    pub(crate) panel_surface: Option<wl_surface::WlSurface>,
    pub(crate) panel_layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    pub(crate) panel_buffer: Option<ShmBuffer>,
    pub(crate) panel_released: bool,
    pub(crate) panel_configured: bool,
    /// Current panel surface size, driven by its text content.
    pub(crate) panel_width: u32,
    pub(crate) panel_height: u32,
    /// x of the module that anchors the open popup.
    pub(crate) panel_trigger_x: Option<u32>,
    /// Output the panel surface is bound to, if created.
    pub(crate) panel_output: Option<u32>,
    /// A change could not be drawn because the panel buffer was still busy.
    pub(crate) panel_dirty: bool,
    /// First drawn row (wheel scrolling for lists longer than
    /// `max_rows`); the selection is kept inside the drawn window.
    pub(crate) scroll_offset: usize,
    /// Fractional wheel accumulator (Wayland axis units; ~15 = one line).
    pub(crate) scroll_accum: f64,
    /// Name and module index of the popup currently shown by the panel.
    pub(crate) popup_name: String,
    pub(crate) popup_module: Option<usize>,
    /// Rows and next refresh deadline for `exec:` popups.
    pub(crate) popup_lines: Vec<String>,
    pub(crate) popup_next: Instant,
    /// Completed `exec:` popup output awaiting application.
    pub(crate) popup_results: std::sync::mpsc::Receiver<Vec<String>>,
    pub(crate) popup_sender: std::sync::mpsc::Sender<Vec<String>>,
    /// True while a popup command is running on its worker thread.
    pub(crate) popup_running: bool,
    pub(crate) panel_open: bool,
    pub(crate) selected_row: usize,
    pub(crate) panel_progress: f32,
    pub(crate) animation_deadline: Option<Instant>,
    pub(crate) panel_close_deadline: Option<Instant>,
    /// True when opened from the keyboard/IPC (no trigger module at
    /// open time): pointer motion must not auto-close it.
    pub(crate) popup_keyboard: bool,
    /// True after a click closes the panel; hover cannot reopen until leave.
    pub(crate) hover_suppressed: bool,
    /// Set by hover-open call sites so `open_popup` can keep focus
    /// on demand instead of seizing the keyboard.
    pub(crate) opened_by_hover: bool,
    /// Pending hover-open popup (name, module, deadline) awaiting its delay.
    pub(crate) hover_pending: Option<(String, usize, Instant)>,
    /// Empty region applied to the panel while it is closed, so it takes no input.
    pub(crate) panel_input_region: Option<wl_region::WlRegion>,
}

/// Cached key text: outer `None` = no keymap; inner = (lowercase, raw).
pub(crate) type KeyChars = Option<(Option<char>, Option<char>)>;

/// Compositor key-repeat settings (from `wl_keyboard.repeat_info`)
/// and the key currently held down, if it repeats.
#[derive(Default)]
pub(crate) struct KeyRepeat {
    /// Repeats per second; 0 disables repeating.
    pub(crate) rate: i32,
    pub(crate) delay_ms: i32,
    /// Raw evdev code of the held key (key-up clears by this identity).
    pub(crate) key: Option<u32>,
    /// Canonical key the action dispatcher understands.
    pub(crate) action: u32,
    /// Cached (lowercase, raw) text of the held key, so repeating does
    /// not re-run the xkb state machine.
    pub(crate) chars: KeyChars,
    pub(crate) deadline: Option<Instant>,
}

impl KeyRepeat {
    /// Starts repeating `key` after the configured delay.
    pub(crate) fn arm(&mut self, key: u32, action: u32, chars: KeyChars, now: Instant) {
        if self.rate <= 0 {
            return;
        }
        self.key = Some(key);
        self.action = action;
        self.chars = chars;
        self.deadline = Some(now + Duration::from_millis(self.delay_ms.max(0) as u64));
    }

    /// Stops repeating if `key` is the held one (key-up).
    pub(crate) fn release(&mut self, key: u32) {
        if self.key == Some(key) {
            self.clear();
        }
    }

    /// Returns the held key once its deadline passed and schedules the
    /// next repeat from `now`.
    pub(crate) fn due(&mut self, now: Instant) -> Option<(u32, KeyChars)> {
        if now < self.deadline? {
            return None;
        }
        let action = self.action;
        let chars = self.chars;
        self.deadline = Some(now + Duration::from_micros(1_000_000 / self.rate.max(1) as u64));
        Some((action, chars))
    }

    pub(crate) fn clear(&mut self) {
        self.key = None;
        self.action = 0;
        self.chars = None;
        self.deadline = None;
    }
}

/// Pointer position and hover flags for the bar/panel surfaces.
pub(crate) struct InputState {
    pub(crate) keyboard: Option<wl_keyboard::WlKeyboard>,
    /// Layout-correct key text from the compositor keymap, when live.
    pub(crate) xkb: Option<crate::xkb::Xkb>,
    pub(crate) pointer_x: f64,
    pub(crate) pointer_y: f64,
    pub(crate) pointer_on_bar: bool,
    pub(crate) pointer_on_panel: bool,
    pub(crate) pointer_on_transient: bool,
    pub(crate) repeat: KeyRepeat,
    /// IME text-input object (text-input-v3), bound with the seat.
    pub(crate) text_input:
        Option<wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::ZwpTextInputV3>,
    /// True while the text input is enabled for a focused text field.
    pub(crate) text_input_enabled: bool,
    /// Active IME composition text (empty when not composing).
    pub(crate) preedit: String,
}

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
    /// True while the animated wallpaper engine is SIGSTOP-paused
    /// because every output is covered by a fullscreen/maximized
    /// window (see `wallpaper::outputs_covered`).
    pub(crate) engine_paused: bool,
    // Wayland globals discovered from the registry.
    pub(crate) compositor: Option<wl_compositor::WlCompositor>,
    pub(crate) fractional_manager: Option<wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    pub(crate) viewporter: Option<wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter>,
    pub(crate) shm: Option<wl_shm::WlShm>,
    pub(crate) layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pub(crate) text_input_manager: Option<
        wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    >,
    pub(crate) seat: Option<wl_seat::WlSeat>,
    /// All bound outputs, in registry order.
    pub(crate) outputs: Vec<OutputInfo>,
    pub(crate) bars: Vec<BarSurface>,
    /// One wallpaper surface per output with a configured image.
    pub(crate) wallpapers: Vec<WallpaperSurface>,
    pub(crate) next_output_id: u32,
    /// Registry global name -> output id, for removal handling.
    pub(crate) global_outputs: HashMap<u32, u32>,
    pub(crate) pointer: Option<wl_pointer::WlPointer>,
    /// Bar surface the pointer is currently on, if any.
    pub(crate) pointer_bar: Option<u32>,
    pub(crate) panel: PanelState,
    /// Notification toasts / volume-brightness OSDs (own surface).
    pub(crate) transient: TransientState,
    pub(crate) input: InputState,
    // True when visible text changed and a redraw is pending.
    pub(crate) dirty: bool,
    pub(crate) argb8888_supported: bool,
    // Text sampled on the periodic tick, grouped by source subsystem.
    pub(crate) workspace: WorkspaceState,
    /// `custom`/`exec:` module command execution state.
    pub(crate) commands: CommandState,
    /// Metric histories only for enabled graph sources; each holds at most 60 samples.
    pub(crate) histories: Vec<std::collections::VecDeque<u8>>,
    /// Signature of all configured clock formats, used to detect changes.
    pub(crate) clock: String,
    /// Formatted clock strings by format pattern, refreshed on the tick so
    /// redraws between ticks do not re-run strftime.
    pub(crate) clock_cache: std::collections::HashMap<String, String>,
    pub(crate) metrics: SystemMetrics,
    /// Tick counter that paces slow metric reads.
    pub(crate) metrics_tick: u64,
    /// Event-loop period derived from the configured modules.
    pub(crate) tick_interval: Duration,
    /// Resolved sysfs paths, so idle ticks do not rescan directories.
    pub(crate) metric_paths: MetricPaths,
    /// Previous `/proc/stat` CPU sample, used to compute a delta percentage.
    pub(crate) cpu_prev: Option<(u64, u64)>,
    // Bluetooth indicator and expandable device panel.
    pub(crate) bluetooth_on: Option<bool>,
    pub(crate) bluetooth_devices: Vec<String>,
    // Mirrored D-Bus snapshots (synced in wayland pump helpers).
    pub(crate) network: crate::metrics::NetworkInfo,
    pub(crate) media: crate::metrics::MediaInfo,
    pub(crate) tray_icons: Vec<crate::metrics::TrayIcon>,
    pub(crate) notif_latest: String,
    pub(crate) notif_rows: Vec<String>,
    /// Previous pump's notification details, to spot genuinely new
    /// arrivals (count grew) for toasts.
    pub(crate) notif_details_prev: Vec<(String, String, String)>,
    /// Fullscreen dashboard rows and where its control section starts.
    pub(crate) dashboard_rows: Vec<String>,
    pub(crate) dashboard_control_start: usize,
    pub(crate) volume_rows: Vec<String>,
    pub(crate) brightness_rows: Vec<String>,
    pub(crate) calendar_rows: Vec<String>,
    pub(crate) control_rows: Vec<String>,
    /// Application launcher catalogue, query, and filtered rows.
    pub(crate) launcher: crate::launcher::LauncherState,
    /// Clipboard history entries and labels (populated on popup open).
    pub(crate) clipboard: crate::clipboard::ClipboardState,
    /// Network popup rows (header + access points) and password entry.
    pub(crate) network_rows: Vec<String>,
    /// Access-point paths aligned with `network_rows[1..]`.
    pub(crate) network_aps: Vec<crate::system::NetworkAp>,
    /// Pending Wi-Fi password entry for the Network popup, if any.
    pub(crate) network_password: Option<crate::panel::NetworkPassword>,
    /// Wallpaper chooser state (scan, rows, thumbnails).
    pub(crate) wallpaper_menu: crate::wallpaper::WallpaperMenuState,
    /// Last volume/mute and brightness shown on an OSD (None = never).
    pub(crate) osd_volume: Option<(u32, bool)>,
    pub(crate) osd_brightness: Option<u32>,
    pub(crate) media_rows: Vec<String>,
    pub(crate) tray_menu_rows: Vec<String>,
    /// Audio snapshot shared with the PulseAudio worker thread.
    pub(crate) audio: std::sync::Arc<std::sync::Mutex<crate::metrics::AudioInfo>>,
    pub(crate) audio_sender: Option<std::sync::mpsc::Sender<crate::audio::AudioCmd>>,
    pub(crate) idle_manager: Option<wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1>,
    pub(crate) idle_inhibitor: Option<wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1>,
    // Notification and Bluetooth state from D-Bus.
    pub(crate) notifications: u32,
    pub(crate) dbus_monitor: Option<DbusMonitor>,
    // Shaping, measurement, and raster cache for all text.
    pub(crate) text: TextRenderer,
}

impl State {
    pub(crate) fn bar_index(&self, id: u32) -> Option<usize> {
        self.bars.iter().position(|b| b.id == id)
    }

    pub(crate) fn output_width(&self) -> i32 {
        self.outputs.first().map(|o| o.width).unwrap_or(0)
    }

    pub(crate) fn output_height(&self) -> i32 {
        self.outputs.first().map(|o| o.height).unwrap_or(0)
    }

    pub(crate) fn output_name(&self, id: u32) -> &str {
        self.outputs
            .iter()
            .find(|o| o.id == id)
            .map(|o| o.name.as_str())
            .unwrap_or("")
    }

    /// Bar index the pointer is currently over, if any.
    pub(crate) fn pointer_bar_idx(&self) -> Option<usize> {
        self.pointer_bar.and_then(|id| self.bar_index(id))
    }

    /// Module hit-test against the pointer's bar layout.
    pub(crate) fn pointer_module_at(&self, x: f64, y: f64) -> Option<usize> {
        let idx = self.pointer_bar_idx()?;
        self.bars[idx].layout.module_at(x, y)
    }

    /// Tray item under `(module, x, y)` on the pointer's bar, if any.
    /// Boxes store the along-bar span (x horizontal, y vertical).
    pub(crate) fn pointer_tray_hit(&self, module: usize, x: f64, y: f64) -> Option<usize> {
        let idx = self.pointer_bar_idx()?;
        let coord = if self.bar_vertical(self.bars[idx].id) {
            y
        } else {
            x
        };
        self.bars[idx]
            .layout
            .tray_boxes
            .iter()
            .find(|(m, lo, hi, _)| *m == module && coord >= *lo as f64 && coord <= *hi as f64)
            .map(|(_, _, _, item)| *item)
    }

    /// Scale of the output the (single) panel surface lives on: the first bar's.
    /// Effective scale for one bar: fractional protocol when present,
    /// else the integer `wl_output.scale`.
    /// True when this bar renders vertically (position left/right).
    pub(crate) fn bar_vertical(&self, output_id: u32) -> bool {
        let pos = self
            .bars
            .iter()
            .find(|b| b.id == output_id)
            .and_then(|b| b.config_override.as_ref())
            .map(|c| c.bar.position)
            .unwrap_or(self.config.bar.position);
        matches!(
            pos,
            crate::config::BarPosition::Left | crate::config::BarPosition::Right
        )
    }

    pub(crate) fn bar_scale(&self, output_id: u32) -> f32 {
        if let Some(bar) = self.bars.iter().find(|b| b.id == output_id)
            && bar.fractional.is_some()
            && bar.frac120 > 0
        {
            return bar.frac120 as f32 / 120.0;
        }
        self.output_scale(output_id).max(1) as f32
    }

    /// Supersample multiplier for one bar (per-output override wins),
    /// clamped to 1..=4. The bar buffer is rasterized at
    /// `bar_scale * supersample` and the viewport shrinks it back to
    /// logical size; hitboxes are normalized by the same factor.
    pub(crate) fn bar_supersample(&self, output_id: u32) -> f32 {
        let ss = self
            .bars
            .iter()
            .find(|b| b.id == output_id)
            .and_then(|b| b.config_override.as_ref())
            .map(|c| c.bar.supersample)
            .unwrap_or(self.config.bar.supersample)
            .unwrap_or(1)
            .clamp(1, 4);
        ss as f32
    }

    pub(crate) fn panel_scale(&self) -> f32 {
        match self
            .panel
            .panel_output
            .and_then(|id| self.bars.iter().find(|b| b.id == id))
            .or_else(|| self.bars.first())
        {
            Some(bar) => self.bar_scale(bar.id),
            None => self
                .outputs
                .first()
                .map(|o| o.scale.max(1) as f32)
                .unwrap_or(1.0),
        }
    }

    /// Scale of the output the transient surface lives on (first bar's).
    pub(crate) fn transient_scale(&self) -> f32 {
        match self
            .transient
            .output
            .and_then(|id| self.bars.iter().find(|b| b.id == id))
            .or_else(|| self.bars.first())
        {
            Some(bar) => self.bar_scale(bar.id),
            None => self
                .outputs
                .first()
                .map(|o| o.scale.max(1) as f32)
                .unwrap_or(1.0),
        }
    }

    pub(crate) fn output_scale(&self, id: u32) -> i32 {
        self.outputs
            .iter()
            .find(|o| o.id == id)
            .map(|o| o.scale.max(1))
            .unwrap_or(1)
    }
}

/// Set by the shutdown-signal handler so the main loop can tear down cleanly.
pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn request_shutdown(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

/// Turns SIGTERM, SIGINT, SIGQUIT and SIGHUP into a normal loop exit
/// instead of an abrupt kill (a bar has no terminal state to restore,
/// so a clean teardown is all that is needed).
pub fn install_signal_handlers() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGQUIT, libc::SIGHUP] {
        unsafe {
            libc::signal(signal, request_shutdown as *const () as libc::sighandler_t);
        }
    }
}

/// Returns true after a shutdown signal was delivered.
pub fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::Relaxed)
}

#[cfg(test)]
mod repeat_tests {
    use super::KeyRepeat;
    use std::time::{Duration, Instant};

    #[test]
    fn delay_then_rate_schedules_repeats() {
        let start = Instant::now();
        let mut repeat = KeyRepeat {
            rate: 20,
            delay_ms: 500,
            ..KeyRepeat::default()
        };
        repeat.arm(30, 30, Some((Some('a'), Some('a'))), start);
        // Nothing before the delay.
        assert_eq!(repeat.due(start + Duration::from_millis(499)), None);
        // First repeat at the delay, then every 1/rate.
        assert_eq!(
            repeat.due(start + Duration::from_millis(500)),
            Some((30, Some((Some('a'), Some('a')))))
        );
        assert_eq!(repeat.due(start + Duration::from_millis(540)), None);
        assert!(repeat.due(start + Duration::from_millis(550)).is_some());
    }

    #[test]
    fn release_and_zero_rate_stop_repeats() {
        let start = Instant::now();
        let mut repeat = KeyRepeat {
            rate: 20,
            delay_ms: 10,
            ..KeyRepeat::default()
        };
        repeat.arm(30, 30, None, start);
        repeat.release(31);
        assert!(repeat.due(start + Duration::from_secs(1)).is_some());
        repeat.release(30);
        assert_eq!(repeat.due(start + Duration::from_secs(1)), None);
        repeat.arm(30, 30, None, start);
        repeat.rate = 0;
        repeat.clear();
        repeat.arm(30, 30, None, start);
        assert_eq!(repeat.due(start + Duration::from_secs(1)), None);
    }
}
