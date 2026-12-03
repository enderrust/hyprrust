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
//! Two worker threads listen to D-Bus without blocking the UI: one watches
//! notification method calls on the session bus, and one watches BlueZ
//! signals on the system bus. They hand changes to the loop through a pipe
//! and a shared snapshot.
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
//!   The metric is omitted when no system battery exists.
//! - Bluetooth: BlueZ `ObjectManager` on the system bus, updated on signals.
//! - Notifications: new `org.freedesktop.Notifications.Notify` calls in D-Bus
//!   monitor mode on the session bus; updates with `replaces_id` are ignored.
//!
//! Every source is optional. A failed read renders `--` for that metric and
//! never stops the bar; an absent system battery omits the whole `B` slot.
//!
//! There are no timer threads, timer file descriptors, font or GPU libraries,
//! and no continuous rendering. `draw_bar` fills pixels directly; text uses a
//! small 5x7 bitmap font scaled 2x.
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
//!   teardown; process exit then releases the OS resources and ends the D-Bus
//!   worker threads.

mod lifecycle;
mod resources;

use lifecycle::Lifecycle;
use resources::{CancellationToken, ResourceScope};

use std::{
    collections::HashMap,
    error::Error,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use zbus::{
    MatchRule,
    blocking::{Connection as DBusConnection, MessageIterator, Proxy as DBusProxy},
    message::{Message, Type as MessageType},
    zvariant::{OwnedObjectPath, OwnedValue, Structure},
};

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
/// Panel text starts at this x offset and uses a 12-pixel glyph advance.
const PANEL_TEXT_X: u32 = 12;
const PANEL_CHAR_WIDTH: u32 = 12;
/// Panel padding: 12px left/right, 8px top/bottom.
const PANEL_PAD_X: u32 = 24;
const PANEL_PAD_Y: u32 = 8;
/// Panel rows: title at y=8, list starts at y=32, 20px per device, max 4.
const PANEL_TITLE_Y: u32 = 8;
const PANEL_LIST_Y: u32 = 32;
const PANEL_ROW_HEIGHT: u32 = 20;
const PANEL_MAX_DEVICES: usize = 4;
const PANEL_MAX_CHARS: usize = 28;
/// Horizontal position of `BT ON`/`BT OFF` and its click target.
const BT_TEXT_X: u32 = 560;
const BT_HIT_LEFT: u32 = 548;
const BT_HIT_RIGHT: u32 = 640;
/// Horizontal position of the notification counter.
const NOTIFICATION_TEXT_X: u32 = 640;
/// Linux input event code for the left mouse button.
const BTN_LEFT: u32 = 0x110;
/// Layer-shell namespace. Compositors use this to identify the surface.
const APP_ID: &str = "hyprrust";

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

/// Live D-Bus state for Bluetooth and notification method calls.
///
/// Notifications arrive on the session bus. BlueZ lives on the system bus.
/// Both are collected by worker threads and exposed without subprocesses.
struct DbusMonitor {
    /// Notification thread writes one `N` byte per `Notify` method call.
    reader: UnixStream,
    bluetooth: Arc<Mutex<BluetoothState>>,
    _threads: Vec<JoinHandle<()>>,
}

/// Snapshot of BlueZ adapter and connected-device state.
#[derive(Clone, Default, PartialEq)]
struct BluetoothState {
    powered: Option<bool>,
    devices: Vec<String>,
}

type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

impl DbusMonitor {
    fn start(token: CancellationToken) -> Option<Self> {
        let session = DBusConnection::session().ok()?;
        let (reader, writer) = UnixStream::pair().ok()?;
        reader.set_nonblocking(true).ok()?;

        let notification_writer = writer.try_clone().ok()?;
        drop(writer);

        let mut threads = Vec::new();
        let notification_token = token.clone();
        threads.push(thread::spawn(move || {
            notification_loop(session, notification_writer, notification_token);
        }));

        let bluetooth = Arc::new(Mutex::new(BluetoothState::default()));

        if let Ok(system) = DBusConnection::system() {
            refresh_bluetooth(&system, &bluetooth);
            let shared = Arc::clone(&bluetooth);
            let bluetooth_token = token.clone();
            threads.push(thread::spawn(move || {
                bluetooth_loop(system, shared, bluetooth_token);
            }));
        }

        Some(Self {
            reader,
            bluetooth,
            _threads: threads,
        })
    }

    fn bluetooth_snapshot(&self) -> BluetoothState {
        self.bluetooth
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// Watches `org.freedesktop.Notifications.Notify` calls and signals the main loop.
///
/// Other clients' method calls only arrive in D-Bus monitor mode; a normal
/// match rule would just subscribe to calls addressed to this process.
fn notification_loop(
    connection: DBusConnection,
    mut writer: UnixStream,
    token: CancellationToken,
) {
    let Ok(proxy) = DBusProxy::new(
        &connection,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus.Monitoring",
    ) else {
        return;
    };

    let rules = ["type='method_call',interface='org.freedesktop.Notifications',member='Notify'"];
    if proxy
        .call::<_, _, ()>("BecomeMonitor", &(&rules as &[&str], 0u32))
        .is_err()
    {
        return;
    }

    let mut messages = MessageIterator::from(connection);
    while let Some(Ok(message)) = messages.next() {
        if token.is_cancelled() {
            break;
        }
        // A non-zero `replaces_id` updates an existing notification. Counting
        // it again would inflate the counter on every progress update.
        if notification_replaces_id(&message).is_some_and(|id| id == 0)
            && writer.write_all(b"N").is_err()
        {
            break;
        }
    }
}

/// Returns the `replaces_id` from a notification `Notify` call body.
///
/// The body is `susssasa{sv}i`; `replaces_id` is the second field. A parse
/// failure returns `None` and the call is not counted.
fn notification_replaces_id(message: &Message) -> Option<u32> {
    let body = message.body();
    let structure: Structure<'_> = body.deserialize().ok()?;
    structure.fields().get(1)?.downcast_ref::<u32>().ok()
}

/// Watches BlueZ property changes and refreshes the shared snapshot.
fn bluetooth_loop(
    connection: DBusConnection,
    shared: Arc<Mutex<BluetoothState>>,
    token: CancellationToken,
) {
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender("org.bluez")
        .expect("valid bus name")
        .interface("org.freedesktop.DBus.Properties")
        .expect("valid interface name")
        .member("PropertiesChanged")
        .expect("valid member name")
        .path_namespace("/org/bluez")
        .expect("valid path namespace")
        .build();

    let Ok(mut messages) = MessageIterator::for_match_rule(rule, &connection, Some(64)) else {
        return;
    };

    while let Some(Ok(_)) = messages.next() {
        if token.is_cancelled() {
            break;
        }
        refresh_bluetooth(&connection, &shared);
    }
}

/// Reads BlueZ managed objects and stores adapter power plus connected devices.
fn refresh_bluetooth(connection: &DBusConnection, shared: &Mutex<BluetoothState>) {
    let Ok(proxy) = DBusProxy::new(
        connection,
        "org.bluez",
        "/",
        "org.freedesktop.DBus.ObjectManager",
    ) else {
        return;
    };

    let Ok(objects) = proxy.call::<_, _, ManagedObjects>("GetManagedObjects", &()) else {
        return;
    };

    let next = bluetooth_state_from_objects(&objects);
    let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());

    if *state != next {
        *state = next;
    }
}

/// Extracts adapter power and connected device names from BlueZ objects.
fn bluetooth_state_from_objects(objects: &ManagedObjects) -> BluetoothState {
    let mut adapter_found = false;
    let mut powered = false;
    let mut devices = Vec::new();

    for interfaces in objects.values() {
        if let Some(adapter) = interfaces.get("org.bluez.Adapter1") {
            adapter_found = true;
            powered |= bool_property(adapter, "Powered").unwrap_or(false);
        }

        if let Some(device) = interfaces.get("org.bluez.Device1")
            && bool_property(device, "Connected").unwrap_or(false)
        {
            let name = string_property(device, "Alias")
                .or_else(|| string_property(device, "Name"))
                .unwrap_or_else(|| "UNKNOWN DEVICE".to_string());
            devices.push(name);
        }
    }

    devices.sort();
    devices.dedup();

    BluetoothState {
        powered: adapter_found.then_some(powered),
        devices,
    }
}

fn bool_property(properties: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    properties.get(key)?.downcast_ref::<bool>().ok()
}

fn string_property(properties: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    properties.get(key)?.downcast_ref::<String>().ok()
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
    /// Current panel surface size, driven by its text content.
    panel_width: u32,
    panel_height: u32,
    // True when visible text changed and a redraw is pending.
    dirty: bool,
    argb8888_supported: bool,
    // Text sampled on the one-second tick.
    workspace: String,
    clock: String,
    metrics: String,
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
    panel_close_deadline: Option<Instant>,
    input_dirty: bool,
    pointer_x: f64,
    pointer_y: f64,
    pointer_on_bar: bool,
    // Notification and Bluetooth state from D-Bus.
    notifications: u32,
    dbus_monitor: Option<DbusMonitor>,
}

/// Set by the SIGTERM/SIGINT handler so the main loop can tear down cleanly.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn request_shutdown(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

/// Turns SIGTERM and SIGINT into a normal loop exit instead of an abrupt kill.
fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGTERM, request_shutdown as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, request_shutdown as *const () as libc::sighandler_t);
    }
}

/// Connects to Wayland, creates the top-centered layer surface, and runs the
/// event loop until the compositor closes the surface or a fatal error occurs.
fn main() -> Result<(), Box<dyn Error>> {
    install_signal_handlers();

    // The scope owns shutdown signalling for the D-Bus workers. Workers block
    // in a D-Bus receive, so they observe cancellation on their next message
    // and are otherwise reaped at process exit.
    let mut scope = ResourceScope::new();
    let mut lifecycle = Lifecycle::Disabled;
    lifecycle.transition(Lifecycle::Active)?;

    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();

    let registry = conn.display().get_registry(&qh, ());

    let mut cpu_prev = cpu_sample();
    let dbus_monitor = DbusMonitor::start(scope.token());
    let initial_bluetooth = dbus_monitor
        .as_ref()
        .map(DbusMonitor::bluetooth_snapshot)
        .unwrap_or_default();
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
        panel_width: 0,
        panel_height: 0,
        dirty: true,
        argb8888_supported: false,
        workspace: workspace_status(),
        clock: local_clock(),
        metrics: system_status(&mut cpu_prev),
        cpu_prev,
        ticks: 0,
        bluetooth_on: initial_bluetooth.powered,
        bluetooth_devices: initial_bluetooth.devices,
        panel_open: false,
        panel_progress: 0.0,
        animation_deadline: None,
        panel_close_deadline: None,
        input_dirty: false,
        pointer_x: -1.0,
        pointer_y: -1.0,
        pointer_on_bar: false,
        notifications: 0,
        dbus_monitor,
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
    let (panel_width, panel_height) = panel_size(&state.bluetooth_devices);
    state.panel_width = panel_width;
    state.panel_height = panel_height;
    panel_layer.set_size(panel_width, panel_height);
    panel_layer.set_anchor(zwlr_layer_surface_v1::Anchor::Top);
    // Hyprland places top-anchored overlays below the bar's 38px exclusive
    // zone and its 6px margin, so a zero margin leaves a 6px gap.
    panel_layer.set_margin(0, 0, 0, 0);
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

            let updated_workspace = workspace_status();
            if updated_workspace != state.workspace {
                state.workspace = updated_workspace;
                state.dirty = true;
            }

            let updated_metrics = system_status(&mut state.cpu_prev);
            if updated_metrics != state.metrics {
                state.metrics = updated_metrics;
                state.dirty = true;
            }

            state.ticks = state.ticks.saturating_add(1);
            sync_bluetooth(&mut state);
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

        if let Some(deadline) = state.panel_close_deadline
            && now >= deadline
        {
            state.panel_close_deadline = None;
            set_panel_open(&mut state, false);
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

        let timeout = state
            .animation_deadline
            .into_iter()
            .chain(state.panel_close_deadline)
            .fold(next_tick, Instant::min)
            .saturating_duration_since(Instant::now());
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;

        let wayland_fd = conn.as_fd().as_raw_fd();
        let monitor_fd = state
            .dbus_monitor
            .as_ref()
            .map(|monitor| monitor.reader.as_raw_fd());

        let mut fds: [libc::pollfd; 2] = [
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
        ];

        if let Some(fd) = monitor_fd {
            fds[1].fd = fd;
            fds[1].events = libc::POLLIN;
        }

        let count = if monitor_fd.is_some() { 2 } else { 1 };
        let result = unsafe { libc::poll(fds.as_mut_ptr(), count, timeout_ms) };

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
                guard.read()?;
            } else {
                drop(guard);
            }

            if count == 2 && fds[1].revents & libc::POLLIN != 0 {
                drain_notifications(&mut state);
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

    // Deliver the destroy requests before the connection closes.
    conn.flush()?;

    lifecycle.transition(Lifecycle::Disabled)?;
    let panicked_cleanups = scope.shutdown();
    if panicked_cleanups > 0 {
        eprintln!("{panicked_cleanups} cleanup callbacks panicked during shutdown");
    }

    println!("Hyprrust exited cleanly.");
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
fn system_status(cpu_prev: &mut Option<(u64, u64)>) -> String {
    let current = cpu_sample();
    let cpu = match (*cpu_prev, current) {
        (Some(previous), Some(current)) => cpu_percent(previous, current).map(u32::from),
        _ => None,
    };
    *cpu_prev = current;

    metric_group(
        cpu,
        memory_percent_now().map(u32::from),
        temperature_celsius(),
        storage_percent().map(u32::from),
        battery_percent().map(u32::from),
    )
}

/// Formats the right-hand metric group.
///
/// The battery slot is omitted when no system battery exists, so a desktop
/// does not show a permanent `B--`.
fn metric_group(
    cpu: Option<u32>,
    ram: Option<u32>,
    temperature: Option<u32>,
    storage: Option<u32>,
    battery: Option<u32>,
) -> String {
    let mut parts = vec![
        metric('C', cpu),
        metric('R', ram),
        metric('T', temperature),
        metric('S', storage),
    ];

    if battery.is_some() {
        parts.push(metric('B', battery));
    }

    parts.join(" ")
}

/// Drains notification events from the D-Bus worker and counts them.
fn drain_notifications(state: &mut State) {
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
fn sync_bluetooth(state: &mut State) {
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

/// Reads one JSON command from the Hyprland IPC socket.
///
/// Hyprland exposes `.socket.sock` at
/// `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/`. A fresh connection is
/// used per query because the socket has no response delimiter. This avoids
/// spawning `hyprctl` every second. Returns `None` outside Hyprland.
fn hypr_json(query: &str) -> Option<String> {
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let path = PathBuf::from(runtime)
        .join("hypr")
        .join(signature)
        .join(".socket.sock");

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

    let path = std::env::temp_dir().join(format!("hyprrust-{}-{nonce}.shm", process::id()));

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
    if !state.running || (!state.dirty && !state.input_dirty) {
        return Ok(());
    }

    let bt_label = match state.bluetooth_on {
        Some(true) => "BT ON",
        Some(false) => "BT OFF",
        None => "BT --",
    };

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
    }

    if state.panel_released && state.panel_configured {
        if state.panel_progress <= 0.0 {
            // Fully closed: detach the buffer once so the overlay draws nothing.
            if !state.panel_detached
                && let Some(surface) = state.panel_surface.as_ref()
            {
                surface.attach(None, 0, 0);
                surface.commit();
                state.panel_detached = true;
            }
            state.panel_released = false;
        } else if let Some(surface) = state.panel_surface.as_ref()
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
        }
    }

    state.dirty = false;
    state.input_dirty = false;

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
        let title_y = PANEL_TITLE_Y;
        draw_text(
            pixels,
            width,
            height,
            PANEL_TEXT_X,
            title_y,
            "BLUETOOTH DEVICES",
            (200, 210, 220),
        );

        if !bluetooth_devices.is_empty() && progress > 0.6 {
            let list_y = PANEL_LIST_Y;
            for (index, device) in bluetooth_devices.iter().take(PANEL_MAX_DEVICES).enumerate() {
                let device_y = list_y + index as u32 * PANEL_ROW_HEIGHT;
                if device_y + 14 > panel_height {
                    break;
                }
                let label: String = device.chars().take(PANEL_MAX_CHARS).collect();
                draw_text(
                    pixels,
                    width,
                    height,
                    PANEL_TEXT_X,
                    device_y,
                    &label,
                    (180, 190, 200),
                );
            }
        } else if progress > 0.6 {
            draw_text(
                pixels,
                width,
                height,
                PANEL_TEXT_X,
                PANEL_LIST_Y,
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

/// Returns the panel size needed for the current title and device list.
///
/// Width follows the longest visible line; height follows the number of rows.
fn panel_size(devices: &[String]) -> (u32, u32) {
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
fn resize_panel(state: &mut State) {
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
fn set_panel_open(state: &mut State, open: bool) {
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
fn over_bluetooth(x: f64, y: f64) -> bool {
    y < BAR_HEIGHT as f64 && x >= BT_HIT_LEFT as f64 && x <= BT_HIT_RIGHT as f64
}

/// Tracks pointer motion and button clicks for the Bluetooth panel.
impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => {
                if button == BTN_LEFT
                    && button_state == WEnum::Value(wl_pointer::ButtonState::Pressed)
                    && state.pointer_on_bar
                    && over_bluetooth(state.pointer_x, state.pointer_y)
                {
                    set_panel_open(state, !state.panel_open);
                }
            }
            wl_pointer::Event::Enter { surface, .. } => {
                state.pointer_on_bar = state.surface.as_ref() == Some(&surface);
                // Entering the bar or panel cancels a pending leave-close so the
                // pointer can travel from the bar down into the panel.
                state.panel_close_deadline = None;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;

                // Motion over the panel must not apply bar-local hit testing.
                if state.pointer_on_bar {
                    // Debug: hovering the Bluetooth area opens the device panel.
                    set_panel_open(state, over_bluetooth(surface_x, surface_y));
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_on_bar = false;
                if state.panel_open {
                    // Give the pointer time to reach the panel before closing.
                    state.panel_close_deadline = Some(Instant::now() + Duration::from_millis(180));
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
                } else if let Some(buffer) = state.panel_buffer.as_ref()
                    && (buffer.width != width || buffer.height != height)
                {
                    // Hyprland sends a full-size configure before the requested
                    // 240x76 one, so replace the buffer instead of keeping it.
                    if let Some(old) = state.panel_buffer.take() {
                        old.proxy.destroy();
                    }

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
                            eprintln!("Panel buffer resize failed: {error}");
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
    fn metric_group_omits_missing_battery() {
        assert_eq!(
            metric_group(Some(1), Some(2), Some(3), Some(4), None),
            "C1 R2 T3 S4"
        );
        assert_eq!(
            metric_group(Some(1), None, Some(3), Some(4), Some(5)),
            "C1 R-- T3 S4 B5"
        );
    }

    #[test]
    fn notification_replaces_id_is_read_from_body() {
        let new = notify_message(0);
        assert_eq!(notification_replaces_id(&new), Some(0));

        let update = notify_message(42);
        assert_eq!(notification_replaces_id(&update), Some(42));
    }

    fn notify_message(replaces_id: u32) -> Message {
        let body = (
            "app".to_string(),
            replaces_id,
            String::new(),
            "summary".to_string(),
            "body".to_string(),
            Vec::<String>::new(),
            HashMap::<String, OwnedValue>::new(),
            5000i32,
        );

        Message::method_call("/org/freedesktop/Notifications", "Notify")
            .unwrap()
            .interface("org.freedesktop.Notifications")
            .unwrap()
            .destination("org.freedesktop.Notifications")
            .unwrap()
            .build(&body)
            .unwrap()
    }

    #[test]
    fn bluez_objects_yield_power_and_connected_devices() {
        let mut objects = ManagedObjects::new();

        let mut adapter = HashMap::new();
        adapter.insert("Powered".to_string(), OwnedValue::from(true));
        objects.insert(
            "/org/bluez/hci0".try_into().unwrap(),
            HashMap::from([("org.bluez.Adapter1".to_string(), adapter)]),
        );

        let mut connected = HashMap::new();
        connected.insert("Connected".to_string(), OwnedValue::from(true));
        connected.insert(
            "Alias".to_string(),
            OwnedValue::try_from(zbus::zvariant::Value::from("Headphones")).unwrap(),
        );
        objects.insert(
            "/org/bluez/hci0/dev_AA".try_into().unwrap(),
            HashMap::from([("org.bluez.Device1".to_string(), connected)]),
        );

        let mut idle = HashMap::new();
        idle.insert("Connected".to_string(), OwnedValue::from(false));
        idle.insert(
            "Alias".to_string(),
            OwnedValue::try_from(zbus::zvariant::Value::from("Idle Mouse")).unwrap(),
        );
        objects.insert(
            "/org/bluez/hci0/dev_BB".try_into().unwrap(),
            HashMap::from([("org.bluez.Device1".to_string(), idle)]),
        );

        let state = bluetooth_state_from_objects(&objects);
        assert_eq!(state.powered, Some(true));
        assert_eq!(state.devices, vec!["Headphones".to_string()]);
    }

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
