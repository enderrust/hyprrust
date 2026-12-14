//! Hyprrust: a small, configurable Wayland status bar for Hyprland.
//!
//! `main` installs signal handlers, loads configuration, connects to Wayland,
//! creates the layer surface, and hands the state to the runtime loop. Feature
//! code lives in `config`, `metrics`, `draw`, `render`,
//! `wayland`, `shm`, and `text`.
//!
//! Data sources: Hyprland IPC, `libc::localtime_r`, `/proc/stat`,
//! `/proc/meminfo`, `/sys/class/thermal`, `statvfs`, and
//! `/sys/class/power_supply`. Every source is optional.
//!
//! There are no worker threads, timer file descriptors, or GPU libraries, and
//! no continuous rendering. `draw_bar` fills pixels directly; `text` shapes
//! and rasterizes through swash and fontdb with the bundled font.

mod config;
mod draw;
mod layout;
mod metrics;
mod render;
mod runtime;
mod shm;
mod state;
mod text;
mod wayland;

use std::{error::Error, io};

use wayland_client::Connection;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;

use crate::{
    layout::APP_ID,
    metrics::{MetricNeeds, WorkspaceMonitor, clock_signature, sample_metrics, tick_interval},
    runtime::run,
    state::{BarRole, State, install_signal_handlers, shutdown_requested},
    text::TextRenderer,
    wayland::{bar_anchor, bar_margins, layer_from_setting},
};

fn main() -> Result<(), Box<dyn Error>> {
    install_signal_handlers();

    let (config_path, config, config_error, config_mtime) = config::load_startup();

    // Retry in-process instead of exiting: when the compositor
    // socket is absent (service started before the session, or
    // after a VT switch away), an exit here becomes a systemd
    // restart loop re-parsing config every few seconds forever.
    // Log the first failure and then every ~30s, not per retry.
    let mut waits = 0u32;
    let conn = loop {
        if shutdown_requested() {
            std::process::exit(0);
        }
        match Connection::connect_to_env() {
            Ok(conn) => break conn,
            Err(error) => {
                waits += 1;
                if waits == 1 || waits.is_multiple_of(15) {
                    eprintln!("Hyprrust: waiting for Wayland compositor: {error}");
                }
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut cpu_prev = metrics::cpu_sample();
    let mut metric_paths = metrics::MetricPaths::default();
    let needs = MetricNeeds::from_modules(&config.modules);
    let initial_metrics = sample_metrics(
        &mut cpu_prev,
        needs,
        metrics::SystemMetrics::default(),
        0,
        &mut metric_paths,
    );
    let workspace_monitor = WorkspaceMonitor::start();
    let workspace = workspace_monitor.snapshot();
    let text = TextRenderer::new(&config.font);
    let clock = clock_signature(&config.modules);
    let event_tick = tick_interval(&config.modules);
    let mut state = State {
        running: true,
        config,
        config_path,
        config_mtime,
        config_error,
        compositor: None,
        shm: None,
        layer_shell: None,
        surface: None,
        layer_surface: None,
        buffer: None,
        buffer_released: false,
        dirty: true,
        argb8888_supported: false,
        workspace_name: workspace.name,
        window_title: workspace.title,
        window_class: workspace.class,
        workspace_monitor,
        clock,
        metrics: initial_metrics,
        metrics_tick: 0,
        tick_interval: event_tick,
        metric_paths,
        cpu_prev,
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

    let surface = compositor.create_surface(&qh, ());
    let layer_surface = layer_shell.get_layer_surface(
        &surface,
        None,
        layer_from_setting(state.config.bar.layer),
        APP_ID.to_string(),
        &qh,
        BarRole,
    );
    let (top, right, bottom, left) = bar_margins(&state.config);
    layer_surface.set_size(state.config.bar.width, state.config.bar.height);
    layer_surface.set_anchor(bar_anchor(&state.config));
    layer_surface.set_margin(top, right, bottom, left);
    layer_surface.set_exclusive_zone(state.config.bar.exclusive_zone as i32);
    layer_surface.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    state.surface = Some(surface);
    state.layer_surface = Some(layer_surface);

    state.surface.as_ref().unwrap().commit();
    println!("Hyprrust: waiting for initial layer-shell configure.");

    run(&mut state, &conn, &mut queue)?;
    teardown(&mut state);
    let _ = conn.flush();
    println!("Hyprrust exited cleanly.");
    Ok(())
}

/// Destroys surfaces in role-safe order, then drops the remaining globals.
fn teardown(state: &mut State) {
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
