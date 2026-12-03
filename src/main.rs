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

mod config;
mod dbus;
mod hypr;
mod lifecycle;
mod metrics;
mod render;
mod resources;
mod shm;
mod state;
mod wayland;

use lifecycle::Lifecycle;
use resources::ResourceScope;

use std::{
    error::Error,
    io::{self},
    os::fd::{AsFd, AsRawFd},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wayland_client::Connection;
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::config::{APP_ID, BAR_HEIGHT, BAR_MARGIN_TOP, BAR_WIDTH};
use crate::dbus::DbusMonitor;
use crate::hypr::workspace_status;
use crate::metrics::{cpu_sample, local_clock, system_status};
use crate::state::{
    BarRole, PanelRole, State, drain_notifications, panel_size, set_panel_open, sync_bluetooth,
};
use crate::wayland::maybe_render;

/// Set by the SIGTERM/SIGINT handler so the main loop can tear down cleanly.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn request_shutdown(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

/// Turns SIGTERM and SIGINT into a normal loop exit instead of an abrupt kill.
fn install_signal_handlers() {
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
