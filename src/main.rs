//! Hyprrust P3: a small, top-centered Wayland status bar.
//!
//! `main` only installs signal handlers, connects to Wayland, creates the
//! layer surfaces, and hands the state to the runtime loop. Feature code lives
//! in `dbus`, `metrics`, `draw`, `render`, `panel`, `wayland`, `shm`, and
//! `text`.
//!
//! Data sources: Hyprland IPC, `libc::localtime_r`, `/proc/stat`,
//! `/proc/meminfo`, `/sys/class/thermal`, `statvfs`, `/sys/class/power_supply`,
//! BlueZ, and notification `Notify` calls. Every source is optional.
//!
//! There are no timer threads, timer file descriptors, or GPU libraries, and
//! no continuous rendering. `draw_bar` fills pixels directly; `text` shapes
//! and rasterizes through cosmic-text and the bundled font.

mod dbus;
mod draw;
mod layout;
mod metrics;
mod panel;
mod render;
mod runtime;
mod shm;
mod state;
mod text;
mod wayland;

use std::{error::Error, io};

use wayland_client::Connection;
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::{
    dbus::DbusMonitor,
    layout::{APP_ID, BAR_HEIGHT, BAR_MARGIN_TOP, BAR_WIDTH},
    metrics::{WorkspaceMonitor, local_clock, system_status},
    panel::{panel_left_margin, panel_size},
    runtime::run,
    state::{BarRole, PanelRole, State, install_signal_handlers},
    text::TextRenderer,
};

fn main() -> Result<(), Box<dyn Error>> {
    install_signal_handlers();

    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut cpu_prev = metrics::cpu_sample();
    let workspace_monitor = WorkspaceMonitor::start();
    let dbus_monitor = DbusMonitor::start();
    let initial_bluetooth = dbus_monitor
        .as_ref()
        .map(DbusMonitor::bluetooth_snapshot)
        .unwrap_or_default();
    let mut text = TextRenderer::new();
    let initial_panel = panel_size(&initial_bluetooth.devices, |label| text.measure(label));
    let mut state = State {
        running: true,
        compositor: None,
        shm: None,
        layer_shell: None,
        seat: None,
        output: None,
        output_width: 0,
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
        panel_width: 0,
        panel_height: 0,
        dirty: true,
        argb8888_supported: false,
        workspace: workspace_monitor.snapshot(),
        workspace_monitor,
        clock: local_clock(),
        metrics: system_status(&mut cpu_prev),
        cpu_prev,
        bluetooth_on: initial_bluetooth.powered,
        bluetooth_devices: initial_bluetooth.devices,
        panel_open: false,
        panel_progress: 0.0,
        animation_deadline: None,
        panel_close_deadline: None,
        hover_suppressed: false,
        pointer_x: -1.0,
        pointer_y: -1.0,
        pointer_on_bar: false,
        pointer_on_panel: false,
        notifications: 0,
        notifications_open: true,
        dbus_monitor,
        panel_input_region: None,
        text,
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

    let empty_region = compositor.create_region(&qh, ());
    state.panel_input_region = Some(empty_region);

    let surface = compositor.create_surface(&qh, ());
    let layer_surface = layer_shell.get_layer_surface(
        &surface,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        APP_ID.to_string(),
        &qh,
        BarRole,
    );
    layer_surface.set_size(BAR_WIDTH, BAR_HEIGHT);
    layer_surface.set_anchor(zwlr_layer_surface_v1::Anchor::Top);
    layer_surface.set_margin(BAR_MARGIN_TOP as i32, 0, 0, 0);
    layer_surface.set_exclusive_zone((BAR_HEIGHT + BAR_MARGIN_TOP) as i32);
    layer_surface.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    state.surface = Some(surface);
    state.layer_surface = Some(layer_surface);

    let panel_surface = compositor.create_surface(&qh, ());
    let panel_layer = layer_shell.get_layer_surface(
        &panel_surface,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        format!("{APP_ID}-panel").to_string(),
        &qh,
        PanelRole,
    );
    let (panel_width, panel_height) = initial_panel;
    state.panel_width = panel_width;
    state.panel_height = panel_height;
    panel_layer.set_size(panel_width, panel_height);
    panel_layer
        .set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
    panel_layer.set_margin(0, 0, 0, panel_left_margin(state.output_width, panel_width));
    panel_layer.set_exclusive_zone(0);
    panel_layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    state.panel_surface = Some(panel_surface);
    state.panel_layer = Some(panel_layer);

    state.surface.as_ref().unwrap().commit();
    state.panel_surface.as_ref().unwrap().commit();
    println!("Hyprrust P3: waiting for initial layer-shell configure.");

    run(&mut state, &conn, &mut queue)?;
    teardown(&mut state);
    conn.flush()?;
    println!("Hyprrust P3 exited cleanly.");
    Ok(())
}

/// Destroys surfaces in role-safe order, then drops the remaining globals.
fn teardown(state: &mut State) {
    if let Some(region) = state.panel_input_region.take() {
        region.destroy();
    }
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
}
