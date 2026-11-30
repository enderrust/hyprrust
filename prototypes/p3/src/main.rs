//! Hyprrust P3: a small, top-centered Wayland status bar.
//!
//! # Architecture
//!
//! The process is a single-threaded Wayland client. `main` connects to the
//! compositor, discovers the globals it needs, creates a `wl_surface`, and
//! gives that surface a `zwlr_layer_surface_v1` role. The layer surface is
//! anchored to the top edge only, so the compositor centers the fixed-width
//! bar horizontally and the exclusive zone reserves one bar height at the top
//! of the output.
//!
//! The event loop has two jobs:
//!
//! 1. Dispatch Wayland events and handle layer-shell configure/close.
//! 2. Advance the clock, workspace/window label, and system metrics once per
//!    wall-clock second, redraw only when the content changed, and otherwise
//!    sleep in `poll` until the next event or the next tick.
//!
//! Rendering writes directly into one shared-memory buffer. `ShmBuffer` owns
//! the `wl_buffer`, its memory mapping, and the backing file. The compositor's
//! `wl_buffer.release` event gates the next frame, so the client never draws
//! into a buffer that is still in use.
//!
//! # Data sources
//!
//! - Workspace and window title: Hyprland's `.socket.sock` IPC, no subprocess.
//! - Clock: `libc::localtime_r`.
//! - CPU: `/proc/stat` busy jiffies between samples.
//! - RAM: `MemTotal - MemAvailable` from `/proc/meminfo`.
//! - Temperature: `/sys/class/thermal/thermal_zone*/temp`.
//! - Storage: `libc::statvfs("/")`.
//! - Battery: `type=Battery`, `scope=System` under `/sys/class/power_supply`.
//!
//! Every source is optional. A failed read renders `--` for that metric and
//! never stops the bar.
//!
//! There are no background threads, timer threads, timer file descriptors,
//! font or GPU libraries, and no continuous rendering. `draw_bar` fills pixels
//! directly; text uses a small 5x7 bitmap font scaled 2x.
//!
//! # Lifecycle
//!
//! - Startup: connect, bind globals, create the layer surface, commit an empty
//!   surface, and wait for the compositor's configure event.
//! - Configure: acknowledge the serial, allocate the buffer at the configured
//!   size, and mark the bar dirty.
//! - Steady state: one redraw per second at most, because the clock changes
//!   each second; Hyprland state and system metrics are sampled on the same
//!   tick.
//! - Shutdown: destroy the buffer, layer surface, surface, and layer shell,
//!   then drop the remaining globals. Early setup errors return before this
//!   teardown; process exit then releases the OS resources.

use std::{
    error::Error,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    process::{self, Child, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

/// Width of the centered bar in surface-local pixels.
///
/// Wide enough for the workspace/window label, centered clock, system metrics,
/// Bluetooth status, and notification count at the 12-pixel glyph advance.
const BAR_WIDTH: u32 = 1000;
/// Visible bar height, also used as the reserved top exclusive zone.
const BAR_HEIGHT: u32 = 32;
/// Gap between the top screen edge and the floating pill bar.
const BAR_MARGIN_TOP: u32 = 6;
/// Corner radius of the pill bar.
const BAR_RADIUS: u32 = BAR_HEIGHT / 2;
/// Expanded Bluetooth panel size within its own overlay surface.
const PANEL_WIDTH: u32 = 240;
const PANEL_HEIGHT: u32 = 76;
/// Gap between the bar bottom and the panel top.
const PANEL_GAP: u32 = 6;
/// Horizontal position of `BT ON`/`BT OFF` and its click target.
const BT_TEXT_X: u32 = 560;
const BT_HIT_LEFT: u32 = 548;
const BT_HIT_RIGHT: u32 = 640;
/// Horizontal position of the notification counter.
const NOTIFICATION_TEXT_X: u32 = 640;
/// Linux input event code for the left mouse button.
const BTN_LEFT: u32 = 0x110;
/// Layer-shell namespace. Compositors use this to identify the surface.
const APP_ID: &str = "hyprrust-p3-prototype";

/// User data marking the bar's layer surface and buffers.
struct BarRole;
/// User data marking the panel's layer surface and buffers.
struct PanelRole;

/// A shared-memory mapping owned by one `ShmBuffer`.
///
/// `Drop` unmaps the region. The mapping stays valid while the backing file
/// descriptor remains open in `ShmBuffer`.
struct Mapping {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Mapping {
    /// Maps `len` bytes of `file` read/write and shared with the compositor.
    fn new(file: &File, len: usize) -> Result<Self, Box<dyn Error>> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };

        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().into());
        }

        Ok(Self { ptr, len })
    }

    /// Mutable view of the mapped pixels.
    fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

/// RAII guard that removes the temporary shm file when it goes out of scope.
///
/// The file is unlinked as soon as the compositor has the pool descriptor.
/// The open `File` and `Mapping` keep the memory alive afterwards.
struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// One Wayland shared-memory buffer and everything that keeps it valid.
///
/// The `wl_buffer` proxy is destroyed during shutdown. The file and mapping
/// are dropped with this struct after the proxy is destroyed.
struct ShmBuffer {
    proxy: wl_buffer::WlBuffer,
    _file: File,
    mapping: Mapping,
    width: u32,
    height: u32,
}

/// A live `dbus-monitor` child watching notification method calls.
///
/// `stdout` is switched to non-blocking so the bar's `poll` loop can drain it
/// without a thread. `Drop` stops the child when the bar exits.
struct NotificationMonitor {
    child: Child,
    stdout: ChildStdout,
}

impl Drop for NotificationMonitor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// All runtime state owned by the single-threaded event loop.
struct State {
    /// False when the compositor closes the surface or setup fails.
    running: bool,
    // Wayland globals discovered from the registry.
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    seat: Option<wl_seat::WlSeat>,
    // Surface roles created during startup.
    surface: Option<wl_surface::WlSurface>,
    layer_surface: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    pointer: Option<wl_pointer::WlPointer>,
    // One retained frame and its reuse gate.
    buffer: Option<ShmBuffer>,
    buffer_released: bool,
    // Separate overlay surface for the expandable Bluetooth panel.
    panel_surface: Option<wl_surface::WlSurface>,
    panel_layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    panel_buffer: Option<ShmBuffer>,
    panel_released: bool,
    panel_configured: bool,
    panel_detached: bool,
    /// Last size the compositor configured for the panel overlay.
    panel_size: (u32, u32),
    // True when visible text changed and a redraw is pending.
    dirty: bool,
    argb8888_supported: bool,
    // Text sampled on the one-second tick.
    workspace: String,
    clock: String,
    metrics: String,
    /// Slow-changing metrics (temperature, storage, battery), sampled every
    /// fifth tick.
    slow_metrics: (Option<u32>, Option<u32>, Option<u32>),
    /// Previous `/proc/stat` CPU sample, used to compute a delta percentage.
    cpu_prev: Option<(u64, u64)>,
    /// Seconds since startup, used to refresh Bluetooth state periodically.
    ticks: u32,
    // Bluetooth indicator and expandable device panel.
    bluetooth_on: Option<bool>,
    bluetooth_devices: Vec<String>,
    panel_open: bool,
    panel_progress: f32,
    animation_deadline: Option<Instant>,
    pointer_x: f64,
    pointer_y: f64,
    // Notification count and the monitor feeding it.
    notifications: u32,
    notif_monitor: Option<NotificationMonitor>,
    notif_buffer: Vec<u8>,
    /// Hyprland event socket; when present it drives workspace updates.
    hypr_events: Option<UnixStream>,
    /// Partial `.socket2.sock` line carried across reads.
    hypr_event_buffer: Vec<u8>,
}

/// Set by SIGINT/SIGTERM so the loop can exit and run teardown.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn request_shutdown(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

/// Installs handlers that interrupt `poll` instead of terminating immediately.
fn install_shutdown_handlers() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = request_shutdown as *const () as usize;
        action.sa_flags = 0; // No SA_RESTART: `poll` must return `EINTR`.
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
    }
}

/// Connects to Wayland, creates the top-centered layer surface, and runs the
/// event loop until the compositor closes the surface or a fatal error occurs.
fn main() -> Result<(), Box<dyn Error>> {
    install_shutdown_handlers();

    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();

    let registry = conn.display().get_registry(&qh, ());

    let mut cpu_prev = cpu_sample();
    let slow_metrics = (
        temperature_celsius(),
        storage_percent().map(u32::from),
        battery_percent().map(u32::from),
    );
    let mut state = State {
        running: true,
        compositor: None,
        shm: None,
        layer_shell: None,
        seat: None,
        surface: None,
        layer_surface: None,
        pointer: None,
        buffer: None,
        buffer_released: false,
        panel_surface: None,
        panel_layer: None,
        panel_buffer: None,
        panel_released: false,
        panel_configured: false,
        panel_detached: false,
        panel_size: (PANEL_WIDTH, PANEL_HEIGHT),
        dirty: true,
        argb8888_supported: false,
        workspace: workspace_status(),
        clock: local_clock(),
        metrics: system_status(&mut cpu_prev, slow_metrics),
        slow_metrics,
        cpu_prev,
        ticks: 0,
        bluetooth_on: bluetooth_powered(),
        bluetooth_devices: bluetooth_devices(),
        panel_open: false,
        panel_progress: 0.0,
        animation_deadline: None,
        pointer_x: -1.0,
        pointer_y: -1.0,
        notifications: 0,
        notif_monitor: NotificationMonitor::start(),
        notif_buffer: Vec::new(),
        hypr_events: hypr_subscribe(),
        hypr_event_buffer: Vec::new(),
    };

    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let compositor = state
        .compositor
        .as_ref()
        .ok_or_else(|| io::Error::other("wl_compositor was not advertised"))?;

    let _shm = state
        .shm
        .as_ref()
        .ok_or_else(|| io::Error::other("wl_shm was not advertised"))?;

    let layer_shell = state
        .layer_shell
        .as_ref()
        .ok_or_else(|| io::Error::other("zwlr_layer_shell_v1 was not advertised"))?;

    if !state.argb8888_supported {
        return Err(io::Error::other("Compositor did not advertise ARGB8888 shared memory").into());
    }

    let surface = compositor.create_surface(&qh, ());
    let layer_surface = layer_shell.get_layer_surface(
        &surface,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        APP_ID.to_string(),
        &qh,
        BarRole,
    );

    // A fixed 1000x32 surface anchored only to the top edge is centered
    // horizontally by the compositor. The exclusive zone reserves one bar
    // height at the top so normal windows are not covered. The expanded
    // Bluetooth panel lives on a separate overlay surface below the bar.
    layer_surface.set_size(BAR_WIDTH, BAR_HEIGHT);
    layer_surface.set_anchor(zwlr_layer_surface_v1::Anchor::Top);
    layer_surface.set_margin(BAR_MARGIN_TOP as i32, 0, 0, 0);
    layer_surface.set_exclusive_zone((BAR_HEIGHT + BAR_MARGIN_TOP) as i32);
    layer_surface.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);

    state.surface = Some(surface);
    state.layer_surface = Some(layer_surface);

    // Overlay panel surface. Anchored top with an offset equal to the bar
    // height plus a small gap, so it floats just below the pill-shaped bar.
    let panel_surface = compositor.create_surface(&qh, ());
    let panel_layer = layer_shell.get_layer_surface(
        &panel_surface,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        format!("{APP_ID}-panel").to_string(),
        &qh,
        PanelRole,
    );
    panel_layer.set_size(PANEL_WIDTH, PANEL_HEIGHT);
    panel_layer.set_anchor(zwlr_layer_surface_v1::Anchor::Top);
    panel_layer.set_margin((BAR_HEIGHT + BAR_MARGIN_TOP + PANEL_GAP) as i32, 0, 0, 0);
    panel_layer.set_exclusive_zone(0);
    panel_layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);

    state.panel_surface = Some(panel_surface);
    state.panel_layer = Some(panel_layer);

    state.surface.as_ref().unwrap().commit();
    state.panel_surface.as_ref().unwrap().commit();

    println!("Hyprrust P3: waiting for initial layer-shell configure.");

    // Align the first tick to the next wall-clock second so the displayed
    // clock changes at second boundaries instead of drifting from startup.
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let until_next_second =
        Duration::from_secs(1) - Duration::from_nanos(since_epoch.subsec_nanos().into());
    let mut next_tick = Instant::now() + until_next_second;

    // Main loop. Dispatch already-read Wayland events, update visible text on
    // the one-second deadline, redraw if needed, then flush and poll until the
    // next event or tick. `prepare_read` ensures only one read guard exists.
    while state.running {
        if SHUTDOWN.load(Ordering::Relaxed) {
            state.running = false;
            break;
        }

        queue.dispatch_pending(&mut state)?;

        if !state.running {
            break;
        }

        let now = Instant::now();
        if now >= next_tick {
            let updated_clock = local_clock();
            if updated_clock != state.clock {
                state.clock = updated_clock;
                state.dirty = true;
            }

            state.ticks = state.ticks.saturating_add(1);

            // The Hyprland event socket drives workspace updates; query only
            // as a fallback when it could not be opened.
            if state.hypr_events.is_none() {
                let updated_workspace = workspace_status();
                if updated_workspace != state.workspace {
                    state.workspace = updated_workspace;
                    state.dirty = true;
                }
            }

            if state.ticks.is_multiple_of(5) {
                state.slow_metrics = (
                    temperature_celsius(),
                    storage_percent().map(u32::from),
                    battery_percent().map(u32::from),
                );
            }

            let updated_metrics = system_status(&mut state.cpu_prev, state.slow_metrics);
            if updated_metrics != state.metrics {
                state.metrics = updated_metrics;
                state.dirty = true;
            }

            // `bluetoothctl` spawns a process, so sample it every 5 seconds
            // instead of once per one-second tick.
            if state.ticks.is_multiple_of(5) {
                let updated_bt = bluetooth_powered();
                if updated_bt != state.bluetooth_on {
                    state.bluetooth_on = updated_bt;
                    state.dirty = true;
                }

                if state.panel_open {
                    let updated_devices = bluetooth_devices();
                    if updated_devices != state.bluetooth_devices {
                        state.bluetooth_devices = updated_devices;
                        state.dirty = true;
                    }
                }
            }

            drain_notifications(&mut state);

            while next_tick <= now {
                next_tick += Duration::from_secs(1);
            }
        }

        if let Some(deadline) = state.animation_deadline
            && now >= deadline
        {
            state.animation_deadline = None;
        }

        if state.animation_deadline.is_none()
            && state.panel_progress != if state.panel_open { 1.0 } else { 0.0 }
        {
            let target = if state.panel_open { 1.0 } else { 0.0 };
            let step = 0.08;
            state.panel_progress = if state.panel_progress < target {
                (state.panel_progress + step).min(target)
            } else {
                (state.panel_progress - step).max(target)
            };
            state.dirty = true;

            if state.panel_progress != target {
                state.animation_deadline = Some(now + Duration::from_millis(40));
            }
        }

        maybe_render(&mut state)?;

        if !state.running {
            break;
        }

        conn.flush()?;

        let Some(guard) = conn.prepare_read() else {
            continue;
        };

        let timeout = if let Some(deadline) = state.animation_deadline {
            deadline.saturating_duration_since(Instant::now())
        } else {
            next_tick.saturating_duration_since(Instant::now())
        };
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;

        let wayland_fd = conn.as_fd().as_raw_fd();
        let monitor_fd = state
            .notif_monitor
            .as_ref()
            .map(|monitor| monitor.stdout.as_raw_fd());
        let hypr_fd = state.hypr_events.as_ref().map(|stream| stream.as_raw_fd());

        let mut fds: [libc::pollfd; 3] = [
            libc::pollfd {
                fd: wayland_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            },
        ];

        let mut count = 1;
        let monitor_index = if let Some(fd) = monitor_fd {
            fds[count].fd = fd;
            fds[count].events = libc::POLLIN;
            count += 1;
            Some(count - 1)
        } else {
            None
        };
        let hypr_index = if let Some(fd) = hypr_fd {
            fds[count].fd = fd;
            fds[count].events = libc::POLLIN;
            count += 1;
            Some(count - 1)
        } else {
            None
        };

        let result = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, timeout_ms) };

        if result < 0 {
            let error = io::Error::last_os_error();
            drop(guard);

            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }

            return Err(error.into());
        }

        if result > 0 {
            if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                drop(guard);
                return Err(io::Error::other("Wayland connection closed or became invalid").into());
            }

            if fds[0].revents & libc::POLLIN != 0 {
                if let Err(error) = guard.read() {
                    // A shutdown signal may surface as an interrupted read.
                    if SHUTDOWN.load(Ordering::Relaxed) {
                        continue;
                    }
                    return Err(error.into());
                }
            } else {
                drop(guard);
            }

            if let Some(index) = monitor_index
                && fds[index].revents & libc::POLLIN != 0
            {
                let mut chunk = [0u8; 4096];
                let mut closed = false;
                if let Some(monitor) = state.notif_monitor.as_mut() {
                    loop {
                        match monitor.stdout.read(&mut chunk) {
                            Ok(0) => {
                                closed = true;
                                break;
                            }
                            Ok(n) => state.notif_buffer.extend_from_slice(&chunk[..n]),
                            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(_) => {
                                closed = true;
                                break;
                            }
                        }
                    }
                }
                // Drop a dead monitor; otherwise its fd stays ready forever.
                if closed {
                    state.notif_monitor = None;
                }
                drain_notifications(&mut state);
            }

            if let Some(index) = hypr_index
                && fds[index].revents & libc::POLLIN != 0
            {
                let mut chunk = [0u8; 4096];
                let mut closed = false;
                let mut incoming = Vec::new();
                if let Some(events) = state.hypr_events.as_mut() {
                    loop {
                        match events.read(&mut chunk) {
                            Ok(0) => {
                                closed = true;
                                break;
                            }
                            Ok(n) => incoming.extend_from_slice(&chunk[..n]),
                            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(_) => {
                                closed = true;
                                break;
                            }
                        }
                    }
                }

                let mut refresh = false;
                state.hypr_event_buffer.extend_from_slice(&incoming);
                while let Some(end) = state
                    .hypr_event_buffer
                    .iter()
                    .position(|byte| *byte == b'\n')
                {
                    let line: Vec<u8> = state.hypr_event_buffer.drain(..=end).collect();
                    refresh |= hypr_event_refreshes_label(&line);
                }
                // Do not let a malformed stream grow without a newline.
                if state.hypr_event_buffer.len() > 64 * 1024 {
                    state.hypr_event_buffer.clear();
                    refresh = true;
                }

                if closed {
                    state.hypr_events = None;
                    state.hypr_event_buffer.clear();
                }

                if refresh {
                    let updated_workspace = workspace_status();
                    if updated_workspace != state.workspace {
                        state.workspace = updated_workspace;
                        state.dirty = true;
                    }
                }
            }
        } else {
            drop(guard);
        }
    }

    // Tear down in role-safe order: the buffer first, then the layer surface,
    // then its wl_surface, then the layer-shell global.
    if let Some(buffer) = state.panel_buffer.take() {
        buffer.proxy.destroy();
    }

    if let Some(layer_surface) = state.panel_layer.take() {
        layer_surface.destroy();
    }

    if let Some(surface) = state.panel_surface.take() {
        surface.destroy();
    }

    if let Some(buffer) = state.buffer.take() {
        buffer.proxy.destroy();
    }

    if let Some(layer_surface) = state.layer_surface.take() {
        layer_surface.destroy();
    }

    if let Some(surface) = state.surface.take() {
        surface.destroy();
    }

    if let Some(layer_shell) = state.layer_shell.take() {
        layer_shell.destroy();
    }

    drop(state.shm.take());
    drop(state.compositor.take());
    drop(registry);

    println!("Hyprrust P3 exited cleanly.");
    Ok(())
}

/// Returns the current local wall-clock time as `HH:MM:SS`.
///
/// Uses libc directly to avoid a date/time crate. If `localtime_r` fails,
/// returns a fixed placeholder so the bar keeps rendering.
fn local_clock() -> String {
    unsafe {
        let mut timestamp: libc::time_t = 0;
        libc::time(&mut timestamp);

        let mut local: libc::tm = std::mem::zeroed();

        if libc::localtime_r(&timestamp, &mut local).is_null() {
            return "--:--:--".to_string();
        }

        format!(
            "{:02}:{:02}:{:02}",
            local.tm_hour, local.tm_min, local.tm_sec
        )
    }
}

/// Reads `/proc/meminfo` and returns used memory as a percentage.
///
/// Used memory is `MemTotal - MemAvailable`, matching what tools such as
/// `free` report as used memory. Any read or parse failure returns `None` so
/// the bar can show `R--` instead of terminating.
fn memory_percent_now() -> Option<u8> {
    let contents = fs::read_to_string("/proc/meminfo").ok()?;
    let (total, available) = parse_meminfo(&contents)?;
    memory_percent(total, available)
}

/// Extracts `MemTotal` and `MemAvailable` from `/proc/meminfo` text.
///
/// Both values are in the same unit (kB), so their ratio is unit-independent.
/// Returns `None` if either key is missing or has a non-numeric value.
fn parse_meminfo(contents: &str) -> Option<(u64, u64)> {
    let mut total = None;
    let mut available = None;

    for line in contents.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };

        let Some(value) = rest
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };

        match key {
            "MemTotal" => total = Some(value),
            "MemAvailable" => available = Some(value),
            _ => {}
        }
    }

    Some((total?, available?))
}

/// Computes rounded used-memory percentage, clamped to `0..=100`.
fn memory_percent(total: u64, available: u64) -> Option<u8> {
    if total == 0 {
        return None;
    }

    let used = total.saturating_sub(available);
    let percent = (used as u128 * 100 + (total as u128) / 2) / total as u128;
    Some(percent.min(100) as u8)
}

/// Returns the bar's right-hand metric group: CPU, RAM, temperature, storage,
/// and battery, for example `C12 R55 T56 S68 B--`.
///
/// CPU is a percentage derived from the change since the previous sample. The
/// first sample has no baseline, so CPU shows `--` until the second tick. Any
/// unavailable metric also shows `--` and never stops the bar.
fn system_status(
    cpu_prev: &mut Option<(u64, u64)>,
    slow: (Option<u32>, Option<u32>, Option<u32>),
) -> String {
    let current = cpu_sample();
    let cpu = match (*cpu_prev, current) {
        (Some(previous), Some(current)) => cpu_percent(previous, current).map(u32::from),
        _ => None,
    };
    *cpu_prev = current;

    format!(
        "{} {} {} {} {}",
        metric('C', cpu),
        metric('R', memory_percent_now().map(u32::from)),
        metric('T', slow.0),
        metric('S', slow.1),
        metric('B', slow.2),
    )
}

/// Starts `dbus-monitor` to watch for notification method calls.
///
/// Returns `None` if the command cannot be spawned. The monitor's stdout is
/// set to non-blocking so the bar's poll loop can drain it without blocking.
impl NotificationMonitor {
    fn start() -> Option<Self> {
        let mut child = Command::new("dbus-monitor")
            .args([
                "--session",
                "type='method_call',interface='org.freedesktop.Notifications'",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdout = child.stdout.take()?;
        let fd = stdout.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }

        Some(Self { child, stdout })
    }
}

/// Consumes complete lines from `buffer` and returns the notification count.
///
/// A partial trailing line is kept so a notification split across two reads is
/// still counted on the next drain.
fn take_notifications(buffer: &mut Vec<u8>) -> u32 {
    let Some(end) = buffer.iter().rposition(|&byte| byte == b'\n') else {
        return 0;
    };

    let count = String::from_utf8_lossy(&buffer[..=end])
        .lines()
        .filter(|line| line.contains("member=Notify"))
        .count() as u32;
    buffer.drain(..=end);
    count
}

/// Drains the notification monitor's buffer and counts new notifications.
///
/// Each `member=Notify` line in the dbus-monitor output marks one notification.
fn drain_notifications(state: &mut State) {
    let count = take_notifications(&mut state.notif_buffer);
    state.notifications = state.notifications.saturating_add(count);
    if count > 0 {
        state.dirty = true;
    }
}

/// Returns whether Bluetooth is powered on, if the adapter is present.
///
/// Uses `bluetoothctl show` and looks for `Powered: yes`. Returns `None` if
/// the command fails or no adapter is present.
fn bluetooth_powered() -> Option<bool> {
    let output = Command::new("bluetoothctl").args(["show"]).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    Some(text.contains("Powered: yes"))
}

/// Returns the names of connected Bluetooth devices.
///
/// Uses `bluetoothctl devices Connected`. Returns an empty vector on failure
/// or when no devices are connected.
fn bluetooth_devices() -> Vec<String> {
    let output = Command::new("bluetoothctl")
        .args(["devices", "Connected"])
        .output()
        .ok();

    let Some(output) = output else {
        return Vec::new();
    };

    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 && parts[0] == "Device" {
                Some(parts[2..].join(" "))
            } else {
                None
            }
        })
        .collect()
}

/// Formats one metric as a label plus value, or `--` when the value is absent.
fn metric(label: char, value: Option<u32>) -> String {
    match value {
        Some(value) => format!("{label}{value}"),
        None => format!("{label}--"),
    }
}

/// Samples total and idle CPU jiffies from the aggregate `/proc/stat` line.
///
/// Fields are `user nice system idle iowait irq softirq steal ...`. Only the
/// first eight are summed so guest time is not counted twice. Idle includes
/// `idle` and `iowait`.
fn cpu_sample() -> Option<(u64, u64)> {
    let contents = fs::read_to_string("/proc/stat").ok()?;
    let mut fields = contents.lines().next()?.split_whitespace();

    if fields.next()? != "cpu" {
        return None;
    }

    let mut total = 0u64;
    let mut idle = 0u64;

    for (index, field) in fields.take(8).enumerate() {
        let value = field.parse::<u64>().ok()?;
        total = total.saturating_add(value);

        if index == 3 || index == 4 {
            idle = idle.saturating_add(value);
        }
    }

    Some((total, idle))
}

/// Computes rounded busy CPU percentage between two `/proc/stat` samples.
fn cpu_percent(previous: (u64, u64), current: (u64, u64)) -> Option<u8> {
    let total = current.0.checked_sub(previous.0)?;
    let idle = current.1.checked_sub(previous.1)?;

    if total == 0 {
        return None;
    }

    let busy = total.saturating_sub(idle);
    let percent = (busy as u128 * 100 + total as u128 / 2) / total as u128;
    Some(percent.min(100) as u8)
}

/// Returns the hottest CPU temperature in whole degrees Celsius.
///
/// Prefers a package/CPU thermal zone (`x86_pkg_temp`, `k10temp`, or a zone
/// whose type mentions `cpu`). If none is present, uses the hottest zone so
/// the metric still works on other hardware. Missing zones return `None`.
fn temperature_celsius() -> Option<u32> {
    let entries = fs::read_dir("/sys/class/thermal").ok()?;
    let mut preferred = None;
    let mut hottest = None;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(raw) = fs::read_to_string(path.join("temp")) else {
            continue;
        };
        let Ok(millidegrees) = raw.trim().parse::<i64>() else {
            continue;
        };

        let degrees = (millidegrees / 1000).max(0) as u32;
        hottest = Some(hottest.map_or(degrees, |best: u32| best.max(degrees)));

        let kind = fs::read_to_string(path.join("type")).unwrap_or_default();
        let kind = kind.trim().to_ascii_lowercase();

        if kind == "x86_pkg_temp" || kind == "k10temp" || kind.contains("cpu") {
            preferred = Some(preferred.map_or(degrees, |best: u32| best.max(degrees)));
        }
    }

    preferred.or(hottest)
}

/// Returns rounded used space on `/` as a percentage.
///
/// Uses `statvfs` directly so no `df` process is spawned. Reserved blocks are
/// counted as used because they are unavailable to normal writes.
fn storage_percent() -> Option<u8> {
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };

    if unsafe { libc::statvfs(c"/".as_ptr(), &mut stat) } != 0 {
        return None;
    }

    let total = stat.f_blocks as u128;
    if total == 0 {
        return None;
    }

    let used = total.saturating_sub(stat.f_bfree as u128);
    let percent = (used * 100 + total / 2) / total;
    Some(percent.min(100) as u8)
}

/// Returns the system battery charge percentage, if the machine has one.
///
/// Only supplies whose `type` is `Battery` and whose `scope` is `System` are
/// accepted. This avoids reporting a wireless mouse or keyboard battery as the
/// system battery. Desktops without a battery return `None`.
fn battery_percent() -> Option<u8> {
    let entries = fs::read_dir("/sys/class/power_supply").ok()?;

    for entry in entries.flatten() {
        let path = entry.path();

        let is_battery =
            fs::read_to_string(path.join("type")).is_ok_and(|kind| kind.trim() == "Battery");
        if !is_battery {
            continue;
        }

        let is_system =
            fs::read_to_string(path.join("scope")).is_ok_and(|scope| scope.trim() == "System");
        if !is_system {
            continue;
        }

        if let Ok(capacity) = fs::read_to_string(path.join("capacity"))
            && let Ok(capacity) = capacity.trim().parse::<u8>()
        {
            return Some(capacity.min(100));
        }
    }

    None
}

/// Resolves one Hyprland IPC socket path under the current instance directory.
fn hypr_socket(name: &str) -> Option<PathBuf> {
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok()?;
    Some(
        PathBuf::from(runtime)
            .join("hypr")
            .join(signature)
            .join(name),
    )
}

/// Subscribes to Hyprland's event socket so workspace changes are push-driven.
fn hypr_subscribe() -> Option<UnixStream> {
    let stream = UnixStream::connect(hypr_socket(".socket2.sock")?).ok()?;
    stream.set_nonblocking(true).ok()?;
    Some(stream)
}

/// Whether one `.socket2.sock` line can change the workspace/window label.
///
/// shortcut: allowlist of Hyprland events that can change the label; add newer
/// events here when Hyprland starts emitting them.
fn hypr_event_refreshes_label(line: &[u8]) -> bool {
    let event = line.split(|byte| *byte == b'>').next().unwrap_or(line);
    matches!(
        event,
        b"workspace"
            | b"workspacev2"
            | b"renameworkspace"
            | b"activespecial"
            | b"activespecialv2"
            | b"focusedmon"
            | b"activewindow"
            | b"activewindowv2"
            | b"windowtitle"
            | b"windowtitlev2"
            | b"openwindow"
            | b"closewindow"
            | b"movewindow"
            | b"movewindowv2"
    )
}

/// Reads one JSON command from the Hyprland IPC socket.
///
/// Hyprland exposes `.socket.sock` at
/// `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/`. A fresh connection is
/// used per query because the socket has no response delimiter. This avoids
/// spawning `hyprctl` every second. Returns `None` outside Hyprland.
fn hypr_json(query: &str) -> Option<String> {
    let path = hypr_socket(".socket.sock")?;

    let mut stream = UnixStream::connect(path).ok()?;
    // Keep a stalled compositor from freezing the bar's event loop.
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok()?;
    stream.write_all(query.as_bytes()).ok()?;
    stream.shutdown(Shutdown::Write).ok()?;

    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

/// Extracts one string value from a Hyprland JSON response.
///
/// This is a targeted lookup, not a general JSON parser: it finds
/// `"key": "` and reads until the next unescaped quote. That is enough for
/// `name`, `title`, and `class`, and avoids a JSON dependency.
fn json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\": \"");
    let start = json.find(&needle)? + needle.len();
    let bytes = json.as_bytes();
    let mut index = start;

    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return json.get(start..index),
            _ => index += 1,
        }
    }

    None
}

/// Builds the left-hand workspace and focused-window label.
///
/// Example: `WS 3 GEOMETRY DASH`. If no window is focused, only the workspace
/// is shown. Outside Hyprland the workspace is `?`. The text is uppercased,
/// stripped to drawable characters, and limited to 23 characters so it fits
/// the left region of the fixed-width bar.
fn workspace_status() -> String {
    let workspace = hypr_json("j/activeworkspace")
        .and_then(|json| json_string(&json, "name").map(str::to_string))
        .unwrap_or_else(|| "?".to_string());

    let window = hypr_json("j/activewindow").and_then(|json| {
        let title = json_string(&json, "title").unwrap_or_default();
        let class = json_string(&json, "class").unwrap_or_default();

        if !title.is_empty() {
            Some(title.to_string())
        } else if !class.is_empty() {
            Some(class.to_string())
        } else {
            None
        }
    });

    let label = match window {
        Some(title) => format!("WS {workspace} {}", clean_label(&title, 18)),
        None => format!("WS {workspace}"),
    };

    label.chars().take(23).collect()
}

/// Uppercases text and replaces characters the bitmap font cannot draw.
///
/// The 5x7 font covers ASCII alphanumerics plus space, `.`, `-`, `_`, `:`,
/// `/`, and `+`. Other characters become spaces so words stay separated, and
/// the result is truncated to `max_chars`.
fn clean_label(text: &str, max_chars: usize) -> String {
    text.chars()
        .map(|character| {
            let character = character.to_ascii_uppercase();

            if character.is_ascii_alphanumeric() || " ._-:/+".contains(character) {
                character
            } else {
                ' '
            }
        })
        .take(max_chars)
        .collect()
}

/// Allocates one shared-memory buffer at `width` x `height`.
///
/// The flow is:
/// 1. Create and size a temporary file.
/// 2. `mmap` it read/write so the client can draw pixels.
/// 3. Give the file descriptor to `wl_shm`, create one ARGB8888 buffer, and
///    destroy the pool.
/// 4. Unlink the temporary name; the open file and mapping keep it alive.
///
/// The returned `ShmBuffer` owns the proxy, file, and mapping.
fn create_shm_buffer<D>(
    shm: &wl_shm::WlShm,
    width: u32,
    height: u32,
    qh: &QueueHandle<State>,
    user_data: D,
) -> Result<ShmBuffer, Box<dyn Error>>
where
    D: Send + Sync + 'static,
    State: Dispatch<wl_buffer::WlBuffer, D>,
{
    // Keep dimensions within the range expected by the fixed bar layout and
    // the 32-bit offset arithmetic in `fill_rect`.
    let width = width.clamp(1, 4096);
    let height = height.clamp(1, 4096);

    let stride = width
        .checked_mul(4)
        .ok_or_else(|| io::Error::other("Stride overflow"))?;

    let size = stride
        .checked_mul(height)
        .ok_or_else(|| io::Error::other("Buffer size overflow"))?;

    let size_i32 = i32::try_from(size)?;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();

    let path = std::env::temp_dir().join(format!("hyprrust-p3-{}-{nonce}.shm", process::id()));

    let temp_path = TempPath(path.clone());

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;

    file.set_len(size as u64)?;

    let mapping = Mapping::new(&file, size as usize)?;

    let pool = shm.create_pool(file.as_fd(), size_i32, qh, ());
    drop(temp_path);

    let proxy = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        wl_shm::Format::Argb8888,
        qh,
        user_data,
    );

    pool.destroy();

    Ok(ShmBuffer {
        proxy,
        _file: file,
        mapping,
        width,
        height,
    })
}

/// Draws and commits the bar and, when configured, the Bluetooth panel overlay.
///
/// This gate prevents drawing into a buffer the compositor still displays.
/// After a commit the buffer is marked busy until `wl_buffer::Release` arrives.
fn maybe_render(state: &mut State) -> Result<(), Box<dyn Error>> {
    if !state.running || !state.dirty {
        return Ok(());
    }

    let bt_label = match state.bluetooth_on {
        Some(true) => "BT ON",
        Some(false) => "BT OFF",
        None => "BT --",
    };

    let mut pending = false;

    if state.buffer_released
        && let Some(surface) = state.surface.as_ref()
        && let Some(buffer) = state.buffer.as_mut()
    {
        draw_bar(
            buffer.mapping.bytes_mut(),
            buffer.width,
            buffer.height,
            &state.workspace,
            &state.clock,
            &state.metrics,
            bt_label,
            state.notifications,
        );

        surface.attach(Some(&buffer.proxy), 0, 0);
        surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
        surface.commit();
        state.buffer_released = false;
    } else if state.buffer.is_some() {
        // Content is dirty but the compositor still owns the frame.
        pending = true;
    }

    if state.panel_configured {
        if state.panel_progress <= 0.0 {
            // Fully closed: detach the buffer once so the overlay draws nothing.
            // Detaching submits no buffer, so it does not need the release gate.
            if !state.panel_detached
                && let Some(surface) = state.panel_surface.as_ref()
            {
                surface.attach(None, 0, 0);
                surface.commit();
                state.panel_detached = true;
            }
            // Free the frame once the compositor has released it.
            if state.panel_released {
                state.panel_buffer = None;
            }
        } else if state.panel_released
            && let Some(surface) = state.panel_surface.as_ref()
            && let Some(buffer) = state.panel_buffer.as_mut()
        {
            draw_panel(
                buffer.mapping.bytes_mut(),
                buffer.width,
                buffer.height,
                state.panel_progress,
                &state.bluetooth_devices,
            );

            surface.attach(Some(&buffer.proxy), 0, 0);
            surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
            surface.commit();
            state.panel_released = false;
        } else {
            // Panel is visible but its frame is still in flight.
            pending = true;
        }
    }

    if !pending {
        state.dirty = false;
    }

    Ok(())
}

/// Paints the 1000x32 bar into an ARGB8888 pixel slice.
///
/// Layout:
/// - charcoal background across the full buffer
/// - workspace and focused-window label at the left edge (max 23 characters)
/// - clock centered horizontally
/// - CPU/RAM/temperature/storage/battery metrics right-aligned
/// - Bluetooth status and notification count at far right
/// - two thin vertical separators between the main groups
///
/// All coordinates are in surface-local pixels. The function clips through
/// `fill_rect`, so a smaller-than-expected buffer cannot panic.
fn draw_bar(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    workspace: &str,
    clock: &str,
    metrics: &str,
    bluetooth: &str,
    notifications: u32,
) {
    pixels.fill(0);
    fill_pill(pixels, width, height, BAR_RADIUS, (27, 31, 37));

    let left_x = 12;
    let clock_x = width.saturating_sub((clock.len() as u32) * 12) / 2;
    let metrics_width = (metrics.len() as u32) * 12;
    let metrics_x = width.saturating_sub(metrics_width + 12);
    let separator_x = metrics_x.saturating_sub(12);

    let text_y = height.saturating_sub(14) / 2;

    fill_rect(pixels, width, height, 300, 8, 1, 16, (65, 72, 82));
    fill_rect(pixels, width, height, separator_x, 8, 1, 16, (65, 72, 82));

    draw_text(
        pixels,
        width,
        height,
        left_x,
        text_y,
        workspace,
        (190, 198, 208),
    );
    draw_text(
        pixels,
        width,
        height,
        clock_x,
        text_y,
        clock,
        (225, 229, 235),
    );
    draw_text(
        pixels,
        width,
        height,
        metrics_x,
        text_y,
        metrics,
        (150, 160, 172),
    );
    draw_text(
        pixels,
        width,
        height,
        BT_TEXT_X,
        text_y,
        bluetooth,
        (120, 200, 140),
    );

    let notif_label = format!("N {notifications}");
    draw_text(
        pixels,
        width,
        height,
        NOTIFICATION_TEXT_X,
        text_y,
        &notif_label,
        (140, 180, 220),
    );
}

/// Paints the Bluetooth panel overlay into an ARGB8888 pixel slice.
///
/// The panel is a separate surface so the bar itself stays 32px tall. The
/// `progress` value (0.0..1.0) controls the animated reveal height.
fn draw_panel(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    progress: f32,
    bluetooth_devices: &[String],
) {
    let panel_height = (height as f32 * progress) as u32;

    fill_rect(
        pixels,
        width,
        height,
        0,
        0,
        width,
        panel_height,
        (35, 40, 48),
    );

    if progress > 0.3 {
        let title_y = 8;
        draw_text(
            pixels,
            width,
            height,
            12,
            title_y,
            "BLUETOOTH DEVICES",
            (200, 210, 220),
        );

        if !bluetooth_devices.is_empty() && progress > 0.6 {
            let list_y = title_y + 24;
            for (index, device) in bluetooth_devices.iter().take(4).enumerate() {
                let device_y = list_y + index as u32 * 20;
                if device_y + 14 > panel_height {
                    break;
                }
                let label: String = device.chars().take(28).collect();
                draw_text(pixels, width, height, 12, device_y, &label, (180, 190, 200));
            }
        } else if progress > 0.6 {
            draw_text(
                pixels,
                width,
                height,
                12,
                title_y + 24,
                "NO DEVICES",
                (140, 150, 160),
            );
        }
    }
}

/// Fills a rounded pill-shaped rectangle with an opaque RGB color.
///
/// Pixels outside the corner radius stay transparent. The buffer must be
/// cleared before calling this so the corners blend with the desktop.
fn fill_pill(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    radius: u32,
    color: (u8, u8, u8),
) {
    let (r, g, b) = color;
    let pixel = [b, g, r, 255];

    for y in 0..buffer_height {
        for x in 0..buffer_width {
            let dx = if x < radius {
                radius - x
            } else if x >= buffer_width.saturating_sub(radius) {
                x - (buffer_width - radius - 1)
            } else {
                0
            };

            let dy = if y < radius {
                radius - y
            } else if y >= buffer_height.saturating_sub(radius) {
                y - (buffer_height - radius - 1)
            } else {
                0
            };

            if dx * dx + dy * dy > radius * radius {
                continue;
            }

            let offset = ((y * buffer_width + x) * 4) as usize;
            pixels[offset..offset + 4].copy_from_slice(&pixel);
        }
    }
}

/// Fills a rectangle with an opaque RGB color.
///
/// Wayland `ARGB8888` on little-endian machines is stored as BGRA bytes, so
/// the pixel is written as `[b, g, r, 255]`. Coordinates outside the buffer are
/// clipped instead of causing an out-of-bounds write.
fn fill_rect(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    color: (u8, u8, u8),
) {
    let (r, g, b) = color;
    let pixel = [b, g, r, 255];

    let max_x = x.saturating_add(width).min(buffer_width);
    let max_y = y.saturating_add(height).min(buffer_height);

    for py in y.min(buffer_height)..max_y {
        for px in x.min(buffer_width)..max_x {
            let offset = ((py * buffer_width + px) * 4) as usize;
            pixels[offset..offset + 4].copy_from_slice(&pixel);
        }
    }
}

/// Draws a string with the 5x7 bitmap font, scaled 2x.
///
/// Each glyph occupies 10x14 pixels with a 12-pixel advance. Unsupported
/// characters render as blank space.
fn draw_text(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    text: &str,
    color: (u8, u8, u8),
) {
    const SCALE: u32 = 2;
    const ADVANCE: u32 = 12;

    for (index, character) in text.chars().enumerate() {
        let rows = glyph(character);
        let origin_x = x + index as u32 * ADVANCE;

        for (row_index, bits) in rows.iter().enumerate() {
            for column in 0..5 {
                if bits & (1 << (4 - column)) == 0 {
                    continue;
                }

                fill_rect(
                    pixels,
                    width,
                    height,
                    origin_x + column * SCALE,
                    y + row_index as u32 * SCALE,
                    SCALE,
                    SCALE,
                    color,
                );
            }
        }
    }
}

/// Returns the seven rows of a 5x7 bitmap glyph.
///
/// Bits are read from bit 4 (left) to bit 0 (right). Characters outside this
/// compact table render blank; the current UI only uses covered characters.
fn glyph(character: char) -> [u8; 7] {
    match character {
        '0' => [14, 17, 19, 21, 25, 17, 14],
        '1' => [4, 12, 4, 4, 4, 4, 14],
        '2' => [14, 17, 1, 2, 4, 8, 31],
        '3' => [30, 1, 1, 14, 1, 1, 30],
        '4' => [2, 6, 10, 18, 31, 2, 2],
        '5' => [31, 16, 16, 30, 1, 1, 30],
        '6' => [14, 16, 16, 30, 17, 17, 14],
        '7' => [31, 1, 2, 4, 8, 8, 8],
        '8' => [14, 17, 17, 14, 17, 17, 14],
        '9' => [14, 17, 17, 15, 1, 1, 14],
        'A' => [14, 17, 17, 31, 17, 17, 17],
        'B' => [30, 17, 17, 30, 17, 17, 30],
        'C' => [14, 17, 16, 16, 16, 17, 14],
        'D' => [30, 17, 17, 17, 17, 17, 30],
        'E' => [31, 16, 16, 30, 16, 16, 31],
        'F' => [31, 16, 16, 30, 16, 16, 16],
        'G' => [14, 17, 16, 23, 17, 17, 15],
        'H' => [17, 17, 17, 31, 17, 17, 17],
        'I' => [14, 4, 4, 4, 4, 4, 14],
        'J' => [7, 2, 2, 2, 2, 18, 12],
        'K' => [17, 18, 20, 24, 20, 18, 17],
        'L' => [16, 16, 16, 16, 16, 16, 31],
        'M' => [17, 27, 21, 21, 17, 17, 17],
        'N' => [17, 17, 25, 21, 19, 17, 17],
        'O' => [14, 17, 17, 17, 17, 17, 14],
        'P' => [30, 17, 17, 30, 16, 16, 16],
        'Q' => [14, 17, 17, 17, 21, 18, 13],
        'R' => [30, 17, 17, 30, 20, 18, 17],
        'S' => [15, 16, 16, 14, 1, 1, 30],
        'T' => [31, 4, 4, 4, 4, 4, 4],
        'U' => [17, 17, 17, 17, 17, 17, 14],
        'V' => [17, 17, 17, 17, 17, 10, 4],
        'W' => [17, 17, 17, 21, 21, 21, 10],
        'X' => [17, 17, 10, 4, 10, 17, 17],
        'Y' => [17, 17, 10, 4, 4, 4, 4],
        'Z' => [31, 1, 2, 4, 8, 16, 31],
        ':' => [0, 4, 4, 0, 4, 4, 0],
        '-' => [0, 0, 0, 31, 0, 0, 0],
        '.' => [0, 0, 0, 0, 0, 12, 12],
        '_' => [0, 0, 0, 0, 0, 0, 31],
        '/' => [1, 2, 2, 4, 8, 8, 16],
        '+' => [0, 4, 4, 31, 4, 4, 0],
        '%' => [17, 2, 4, 8, 17, 0, 0],
        ' ' => [0; 7],
        _ => [0; 7],
    }
}

/// Binds the globals P3 needs as the registry advertises them.
impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" if state.compositor.is_none() => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" if state.shm.is_none() => {
                    state.shm = Some(registry.bind(name, 1, qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                    state.layer_shell = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

/// Records whether the compositor supports the required ARGB8888 format.
impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { format } = event
            && format == WEnum::Value(wl_shm::Format::Argb8888)
        {
            state.argb8888_supported = true;
        }
    }
}

/// Creates the pointer object when the seat advertises pointer capability.
impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let WEnum::Value(capabilities) = capabilities else {
                return;
            };
            if capabilities.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

/// Tracks pointer motion and button clicks for the Bluetooth panel.
impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => {
                if button == BTN_LEFT
                    && button_state == WEnum::Value(wl_pointer::ButtonState::Pressed)
                {
                    let in_bar = state.pointer_y < BAR_HEIGHT as f64;
                    let in_bt = state.pointer_x >= BT_HIT_LEFT as f64
                        && state.pointer_x <= BT_HIT_RIGHT as f64;

                    if in_bar && in_bt {
                        state.panel_open = !state.panel_open;
                        state.animation_deadline = Some(Instant::now());
                        state.panel_detached = false;
                        state.dirty = true;

                        if state.panel_open && state.panel_buffer.is_none() {
                            let created = state.shm.as_ref().and_then(|shm| {
                                create_shm_buffer(
                                    shm,
                                    state.panel_size.0,
                                    state.panel_size.1,
                                    qh,
                                    PanelRole,
                                )
                                .ok()
                            });
                            if let Some(buffer) = created {
                                state.panel_buffer = Some(buffer);
                                state.panel_released = true;
                            }
                        }
                    }
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;
            }
            wl_pointer::Event::Leave { .. } => {
                if state.panel_open {
                    state.panel_open = false;
                    state.animation_deadline = Some(Instant::now());
                    state.dirty = true;
                }
            }
            _ => {}
        }
    }
}

/// Handles configure and close events for the bar's layer surface.
impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, BarRole> for State {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &BarRole,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer_surface.ack_configure(serial);

                if width == 0 || height == 0 {
                    eprintln!("Layer-shell configure returned an empty size.");
                    state.running = false;
                    return;
                }

                if state.buffer.is_none() {
                    let Some(shm) = state.shm.as_ref() else {
                        eprintln!("wl_shm is unavailable.");
                        state.running = false;
                        return;
                    };

                    match create_shm_buffer(shm, width, height, qh, BarRole) {
                        Ok(buffer) => {
                            state.buffer = Some(buffer);
                            state.buffer_released = true;
                            state.dirty = true;
                            println!("Configured {}x{} bar.", width, height);
                        }
                        Err(error) => {
                            eprintln!("Shared-memory buffer creation failed: {error}");
                            state.running = false;
                        }
                    }
                } else if let Some(buffer) = state.buffer.as_ref()
                    && (buffer.width != width || buffer.height != height)
                {
                    if let Some(old) = state.buffer.take() {
                        old.proxy.destroy();
                    }

                    let Some(shm) = state.shm.as_ref() else {
                        eprintln!("wl_shm is unavailable.");
                        state.running = false;
                        return;
                    };

                    match create_shm_buffer(shm, width, height, qh, BarRole) {
                        Ok(buffer) => {
                            state.buffer = Some(buffer);
                            state.buffer_released = true;
                            state.dirty = true;
                        }
                        Err(error) => {
                            eprintln!("Shared-memory buffer resize failed: {error}");
                            state.running = false;
                        }
                    }
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.running = false;
            }
            _ => {}
        }
    }
}

/// Handles configure and close events for the panel's overlay layer surface.
impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, PanelRole> for State {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &PanelRole,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer_surface.ack_configure(serial);

                if width == 0 || height == 0 {
                    return;
                }

                state.panel_size = (width, height);
                state.panel_configured = true;

                // Allocate only while the panel is open. Hyprland may first
                // configure the full output size, which a closed panel must
                // not turn into an allocation.
                if !state.panel_open {
                    return;
                }

                // Rebuild the buffer when the configured size changes so a
                // full-screen frame is never painted.
                if state
                    .panel_buffer
                    .as_ref()
                    .is_some_and(|buffer| buffer.width != width || buffer.height != height)
                    && let Some(old) = state.panel_buffer.take()
                {
                    old.proxy.destroy();
                }

                if state.panel_buffer.is_none() {
                    let Some(shm) = state.shm.as_ref() else {
                        state.running = false;
                        return;
                    };

                    match create_shm_buffer(shm, width, height, qh, PanelRole) {
                        Ok(buffer) => {
                            state.panel_buffer = Some(buffer);
                            state.panel_released = true;
                            state.panel_configured = true;
                            state.dirty = true;
                        }
                        Err(error) => {
                            eprintln!("Panel buffer creation failed: {error}");
                            state.running = false;
                        }
                    }
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.panel_configured = false;
            }
            _ => {}
        }
    }
}

/// Marks a released buffer reusable, for either the bar or the panel.
impl Dispatch<wl_buffer::WlBuffer, BarRole> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &BarRole,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.buffer_released = true;
        }
    }
}

/// Marks the panel buffer reusable when the compositor releases it.
impl Dispatch<wl_buffer::WlBuffer, PanelRole> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &PanelRole,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.panel_released = true;
            if !state.panel_open && state.panel_detached {
                state.panel_buffer = None;
            }
        }
    }
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mem_total_and_available() {
        let sample = "MemTotal:       1000 kB\nMemFree: 100 kB\nMemAvailable:    250 kB\n";
        assert_eq!(parse_meminfo(sample), Some((1000, 250)));
    }

    #[test]
    fn missing_available_returns_none() {
        assert_eq!(parse_meminfo("MemTotal: 1000 kB\n"), None);
    }

    #[test]
    fn malformed_values_are_ignored() {
        let sample = "MemTotal: nope kB\nMemAvailable: 250 kB\n";
        assert_eq!(parse_meminfo(sample), None);
    }

    #[test]
    fn percent_uses_used_memory_and_rounds() {
        assert_eq!(memory_percent(1000, 250), Some(75));
        assert_eq!(memory_percent(3, 2), Some(33));
        assert_eq!(memory_percent(3, 1), Some(67));
    }

    #[test]
    fn percent_handles_invalid_totals() {
        assert_eq!(memory_percent(0, 0), None);
        assert_eq!(memory_percent(1000, 1001), Some(0));
    }

    #[test]
    fn cpu_percent_uses_busy_delta() {
        assert_eq!(cpu_percent((100, 40), (200, 90)), Some(50));
        assert_eq!(cpu_percent((100, 40), (100, 40)), None);
        assert_eq!(cpu_percent((200, 90), (100, 40)), None);
    }

    #[test]
    fn json_string_handles_keys_and_escaped_quotes() {
        let sample = r#"{
            "name": "3",
            "title": "A \"quoted\" title",
            "class": "steam_app_322170"
        }"#;

        assert_eq!(json_string(sample, "name"), Some("3"));
        assert_eq!(json_string(sample, "title"), Some(r#"A \"quoted\" title"#));
        assert_eq!(json_string(sample, "missing"), None);
    }

    #[test]
    fn clean_label_uppercases_and_replaces_unsupported() {
        assert_eq!(clean_label("Geometry Dash", 18), "GEOMETRY DASH");
        assert_eq!(clean_label("A😀B", 10), "A B");
        assert_eq!(clean_label("abcdef", 3), "ABC");
    }

    #[test]
    fn metric_formats_value_or_placeholder() {
        assert_eq!(metric('C', Some(12)), "C12");
        assert_eq!(metric('B', None), "B--");
    }

    #[test]
    fn notification_count_keeps_partial_trailing_line() {
        let mut buffer = b"member=Notify\nmember=No".to_vec();
        assert_eq!(take_notifications(&mut buffer), 1);
        assert_eq!(buffer.as_slice(), b"member=No");
        assert_eq!(take_notifications(&mut buffer), 0);

        buffer.extend_from_slice(b"tify\n");
        assert_eq!(take_notifications(&mut buffer), 1);
        assert!(buffer.is_empty());
    }

    #[test]
    fn notification_count_counts_complete_notify_lines() {
        let mut buffer = b"member=Notify\nstring \"app\"\nmember=Notify\n".to_vec();
        assert_eq!(take_notifications(&mut buffer), 2);
        assert!(buffer.is_empty());
    }

    #[test]
    fn hypr_event_filter_ignores_unrelated_events() {
        assert!(hypr_event_refreshes_label(b"workspace>>2\n"));
        assert!(hypr_event_refreshes_label(
            b"activewindow>>kitty,Terminal\n"
        ));
        assert!(!hypr_event_refreshes_label(b"configreloaded>>\n"));
        assert!(!hypr_event_refreshes_label(b"monitoradded>>HDMI-A-1\n"));
        assert!(!hypr_event_refreshes_label(b"unterminated"));
    }
}
