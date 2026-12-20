//! Hyprrust: a small, configurable Wayland status bar for Hyprland.
//!
//! `main` installs signal handlers, loads configuration, connects to Wayland,
//! creates the layer surfaces, and hands the state to the runtime loop. Feature
//! code lives in `actions`, `audio`, `bus`, `config`, `content`, `dbus`/`wire`,
//! `draw`, `hypr`, `ipc`, `launcher`, `layout`, `metrics`, `paint`, `panel`,
//! `png`, `render`, `runtime`, `session`, `shm`, `state`, `system`, `text`,
//! `wayland`, `widget`, and `xkb`.
//!
//! Data sources: Hyprland IPC, `libc::localtime_r`, `/proc/stat`,
//! `/proc/meminfo`, `/sys/class/thermal`, `statvfs`, `/sys/class/power_supply`,
//! BlueZ, NetworkManager, libpulse, MPRIS, and the notification server.
//! Every source is optional.
//!
//! Worker threads exist only around external needs: the libpulse audio
//! worker, exec popup/command capture, and one child reaper. There is no
//! render thread, timer file descriptor, GPU library, or continuous
//! rendering. `draw_bar` fills pixels directly; `text` shapes and
//! rasterizes with hand-written FreeType/HarfBuzz FFI and fontdb
//! discovery, plus a bundled font.

mod actions;
mod audio;
mod bus;
mod clipboard;
mod config;
mod content;
mod dbus;
#[cfg(test)]
mod dbus_fixtures;
mod draw;
mod hypr;
mod icon;
mod input;
mod ipc;
mod launcher;
mod layout;
mod metrics;
mod paint;
mod panel;
mod png;
mod render;
mod runtime;
mod session;
mod shm;
mod state;
mod svg;
mod system;
mod text;
mod transient;
mod wallpaper;
mod wayland;
mod widget;
mod wire;
mod xkb;

use std::{error::Error, io, time::Instant};

use wayland_client::Connection;
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::{
    dbus::DbusMonitor,
    hypr::WorkspaceMonitor,
    metrics::{MetricNeeds, clock_signature, sample_metrics, tick_interval},
    panel::{panel_anchor, panel_margins, panel_size},
    runtime::run,
    state::{APP_ID, State, SurfaceRole, install_signal_handlers},
    text::TextRenderer,
};

fn main() -> Result<(), Box<dyn Error>> {
    // Cap glibc arenas so freed blocks from the font scan and worker
    // threads return toward the OS instead of being retained per-thread.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        // Route large transient buffers (full-res image decodes for
        // wallpapers/thumbnails) through mmap so freeing them returns
        // memory to the OS instead of stranding it in the arena.
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
    }
    // CLI subcommands that do not need a Wayland connection.
    {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(|s| s.as_str()) {
            Some("--version" | "-V") => {
                println!("hyprrust {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            Some("check") => {
                let path = args
                    .get(2)
                    .map(std::path::PathBuf::from)
                    .or_else(crate::config::config_path)
                    .unwrap_or_else(|| std::path::PathBuf::from("config.toml"));
                return match crate::config::Config::load_from(&path) {
                    Ok(_) => {
                        println!("OK {}", path.display());
                        Ok(())
                    }
                    Err(error) => {
                        eprintln!("{error}");
                        std::process::exit(1);
                    }
                };
            }
            Some("widget") if args.get(2).map(|s| s.as_str()) == Some("init") => {
                let (kind, dest) = (args.get(3).map(|s| s.as_str()), args.get(4));
                let (kind, dest) = match (kind, dest) {
                    (Some(k), Some(d)) => (k, d),
                    _ => {
                        eprintln!("usage: hyprrust widget init <blank|scaffold|prebuilt> <path>");
                        std::process::exit(2);
                    }
                };
                let content = match kind {
                    "blank" => include_str!("../examples/widgets/blank.toml"),
                    "scaffold" => include_str!("../examples/widgets/scaffold.toml"),
                    "prebuilt" => include_str!("../examples/widgets/prebuilt.toml"),
                    other => {
                        eprintln!("unknown widget template: {other}");
                        std::process::exit(2);
                    }
                };
                std::fs::write(dest, content)?;
                println!("wrote {dest}");
                return Ok(());
            }
            Some("toggle-popup") => {
                let Some(name) = args.get(2) else {
                    eprintln!("usage: hyprrust toggle-popup <popup>");
                    std::process::exit(2);
                };
                return match crate::ipc::send(&format!("toggle:{name}")) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        eprintln!("Hyprrust: cannot reach running bar: {error}");
                        std::process::exit(1);
                    }
                };
            }
            Some("reload") => {
                return match crate::ipc::send("reload") {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        eprintln!("Hyprrust: cannot reach running bar: {error}");
                        std::process::exit(1);
                    }
                };
            }
            Some("screenshot") => {
                // `hyprrust screenshot [--edit] [--full]` asks the running
                // bar to run the grim/slurp/satty pipeline (keybind path).
                let (mut edit, mut full) = (false, false);
                for flag in &args[2..] {
                    match flag.as_str() {
                        "--edit" | "-e" => edit = true,
                        "--full" | "-f" => full = true,
                        other => {
                            eprintln!("Hyprrust: unknown screenshot flag {other:?}");
                            std::process::exit(2);
                        }
                    }
                }
                let command = match (edit, full) {
                    (true, true) => "screenshot:full-edit",
                    (true, false) => "screenshot:edit",
                    (false, true) => "screenshot:full",
                    (false, false) => "screenshot",
                };
                return match crate::ipc::send(command) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        eprintln!("Hyprrust: cannot reach running bar: {error}");
                        std::process::exit(1);
                    }
                };
            }
            Some("--preview") => {
                let Some(out) = args.get(2) else {
                    eprintln!("usage: hyprrust --preview <out.png> [config]");
                    std::process::exit(2);
                };
                let cfg = args
                    .get(3)
                    .map(std::path::PathBuf::from)
                    .or_else(crate::config::config_path)
                    .unwrap_or_else(|| std::path::PathBuf::from("config.toml"));
                return crate::widget::preview(&cfg, std::path::Path::new(out));
            }
            _ => {}
        }
    }

    install_signal_handlers();

    let (config_path, config, config_error, config_mtime) = config::load_startup();
    let config_dir = config_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();

    // Retry in-process instead of exiting: when the compositor
    // socket is absent (service started before the session, or
    // after a VT switch away from Hyprland), an exit here becomes
    // a systemd restart loop re-parsing config every 2s forever.
    let mut waits = 0u32;
    let conn = loop {
        if crate::state::shutdown_requested() {
            std::process::exit(0);
        }
        match Connection::connect_to_env() {
            Ok(conn) => break conn,
            Err(error) => {
                waits += 1;
                // Log the first failure and then every ~30s, not
                // once per retry (a long compositor absence would
                // otherwise spam the journal at 2s intervals).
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

    let mut cpu_prev = metrics::cpu_sample(&config.sensors.proc_stat);
    let mut metric_paths = metrics::MetricPaths::with_sensors(config.sensors.clone());
    let needs = MetricNeeds::from_modules(&config.runtime_modules);
    let initial_metrics = sample_metrics(
        &mut cpu_prev,
        needs,
        metrics::SystemMetrics::default(),
        0,
        &mut metric_paths,
    );
    let workspace_monitor = WorkspaceMonitor::start();
    let workspace = workspace_monitor.snapshot();
    let dbus_monitor = DbusMonitor::start(crate::dbus::BusNeeds::from_config(&config));
    let initial_bluetooth = dbus_monitor
        .as_ref()
        .map(DbusMonitor::bluetooth_snapshot)
        .unwrap_or_default();
    let initial_notifications = dbus_monitor
        .as_ref()
        .map_or(0, DbusMonitor::notification_count);
    let mut text = TextRenderer::new(&config.font);
    let style = config.font.style(None);
    let initial_panel_config = config.popup_panel("bluetooth").cloned().unwrap_or_default();
    let initial_panel = panel_size(
        &initial_panel_config,
        &initial_bluetooth.devices,
        style.line_height.ceil() as u32,
        |label| text.measure(label, style, None),
    );
    let clock = clock_signature(&config.runtime_modules, &config.font.clock_fallback);
    let event_tick = tick_interval(&config.runtime_modules);
    let module_count = config.runtime_modules.len();
    let histories = metrics::graph_history_slots(&config.runtime_modules);
    let (command_sender, command_results) = std::sync::mpsc::channel();
    let (popup_sender, popup_results) = std::sync::mpsc::channel();
    let mut state = State {
        running: true,
        config,
        config_path,
        config_mtime,
        config_error,
        engine_paused: false,
        compositor: None,
        fractional_manager: None,
        viewporter: None,
        shm: None,
        layer_shell: None,
        text_input_manager: None,
        seat: None,
        outputs: Vec::new(),
        bars: Vec::new(),
        wallpapers: Vec::new(),
        next_output_id: 0,
        global_outputs: std::collections::HashMap::new(),
        pointer: None,
        pointer_bar: None,
        panel: crate::state::PanelState {
            panel_surface: None,
            panel_layer: None,
            panel_buffer: None,
            panel_released: false,
            panel_configured: false,
            panel_width: 0,
            panel_height: 0,
            panel_trigger_x: None,
            panel_output: None,
            panel_dirty: false,
            scroll_offset: 0,
            scroll_accum: 0.0,
            popup_name: "bluetooth".to_string(),
            popup_module: None,
            popup_lines: Vec::new(),
            popup_next: Instant::now(),
            popup_results,
            popup_sender,
            popup_running: false,
            panel_open: false,
            selected_row: 0,
            panel_progress: 0.0,
            animation_deadline: None,
            panel_close_deadline: None,
            popup_keyboard: false,
            hover_suppressed: false,
            opened_by_hover: false,
            hover_pending: None,
            panel_input_region: None,
        },
        transient: crate::state::TransientState {
            surface: None,
            layer: None,
            buffer: None,
            released: false,
            configured: false,
            output: None,
            width: 0,
            height: 0,
            title: String::new(),
            rows: Vec::new(),
            panel: None,
            deadline: None,
            shown_at: None,
            dirty: false,
        },
        input: crate::state::InputState {
            keyboard: None,
            xkb: None,
            pointer_x: -1.0,
            pointer_y: -1.0,
            pointer_on_bar: false,
            pointer_on_panel: false,
            pointer_on_transient: false,
            repeat: crate::state::KeyRepeat::default(),
            text_input: None,
            text_input_enabled: false,
            preedit: String::new(),
        },
        dirty: true,
        argb8888_supported: false,
        workspace: crate::state::WorkspaceState {
            name: workspace.name,
            title: workspace.title,
            class: workspace.class,
            active_address: workspace.active_address,
            occupied: workspace.occupied,
            urgent: workspace.urgent,
            submap: workspace.submap,
            layout: workspace.layout,
            active_by_monitor: workspace.active_by_monitor,
            occupied_by_monitor: workspace.occupied_by_monitor,
            fullscreen_by_monitor: workspace.fullscreen_by_monitor,
            maximized_by_monitor: workspace.maximized_by_monitor,
            covering_by_monitor: workspace.covering_by_monitor,
            monitor: workspace_monitor,
        },
        commands: crate::state::CommandState {
            outputs: vec![String::new(); module_count],
            next: vec![Instant::now(); module_count],
            results: command_results,
            sender: command_sender,
            running: Default::default(),
            generation: 0,
        },
        histories,
        clock,
        clock_cache: Default::default(),
        metrics: initial_metrics,
        metrics_tick: 0,
        tick_interval: event_tick,
        metric_paths,
        cpu_prev,
        network: Default::default(),
        media: Default::default(),
        tray_icons: Vec::new(),
        notif_latest: String::new(),
        notif_rows: Vec::new(),
        notif_details_prev: Vec::new(),
        dashboard_rows: Vec::new(),
        dashboard_control_start: 0,
        volume_rows: Vec::new(),
        brightness_rows: Vec::new(),
        calendar_rows: Vec::new(),
        control_rows: Vec::new(),
        launcher: crate::launcher::LauncherState::default(),
        clipboard: crate::clipboard::ClipboardState::default(),
        network_rows: Vec::new(),
        network_aps: Vec::new(),
        network_password: None,
        wallpaper_menu: Default::default(),
        osd_volume: None,
        osd_brightness: None,
        media_rows: Vec::new(),
        tray_menu_rows: Vec::new(),
        audio: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
        audio_sender: None,
        idle_manager: None,
        idle_inhibitor: None,
        bluetooth_on: initial_bluetooth.powered,
        bluetooth_devices: initial_bluetooth.devices,
        notifications: initial_notifications,
        dbus_monitor,
        text,
    };
    state.text.set_icon_base_dir(config_dir.as_path());

    // Audio worker starts only when something reads audio state: typed
    // modules, generic audio./mic. sources, or volume/control popups.
    if state.config.runtime_modules.iter().any(|m| {
        matches!(
            m.kind,
            crate::config::ModuleKind::Audio | crate::config::ModuleKind::Mic
        ) || m
            .source
            .as_deref()
            .is_some_and(|s| s.starts_with("audio.") || s.starts_with("mic."))
    }) || state
        .config
        .popups
        .iter()
        .any(|p| matches!(p.source.trim(), "volume" | "control"))
    {
        state.audio_sender = crate::audio::start(state.audio.clone(), state.config.max_volume);
    }

    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let compositor = state
        .compositor
        .clone()
        .ok_or_else(|| io::Error::other("wl_compositor was not advertised"))?;
    let _shm = state
        .shm
        .as_ref()
        .ok_or_else(|| io::Error::other("wl_shm was not advertised"))?;
    let layer_shell = state
        .layer_shell
        .clone()
        .ok_or_else(|| io::Error::other("zwlr_layer_shell_v1 was not advertised"))?;

    if !state.argb8888_supported {
        return Err(io::Error::other("Compositor did not advertise ARGB8888 shared memory").into());
    }

    let empty_region = compositor.create_region(&qh, ());
    state.panel.panel_input_region = Some(empty_region);

    // One bar per output (created here for outputs that are already done;
    // later outputs are created by the wl_output Done handler).
    let output_ids: Vec<u32> = state.outputs.iter().map(|o| o.id).collect();
    for id in output_ids {
        if let Err(error) = crate::wayland::create_bar(&mut state, id, &qh) {
            eprintln!("Hyprrust: bar creation failed: {error}");
        }
        if let Err(error) = crate::wayland::create_wallpaper(&mut state, id, &qh) {
            eprintln!("Hyprrust: wallpaper creation failed: {error}");
        }
    }

    let panel_surface = compositor.create_surface(&qh, ());
    let panel_layer = layer_shell.get_layer_surface(
        &panel_surface,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        format!("{APP_ID}-panel").to_string(),
        &qh,
        SurfaceRole::Panel,
    );
    let (panel_width, panel_height) = initial_panel;
    state.panel.panel_width = panel_width;
    state.panel.panel_height = panel_height;
    panel_layer.set_size(panel_width, panel_height);
    panel_layer.set_anchor(panel_anchor(&initial_panel_config));
    let (top, right, bottom, left) = panel_margins(
        &state.config,
        &initial_panel_config,
        state.output_width(),
        state.output_height(),
        panel_width,
        panel_height,
        state.panel.panel_trigger_x,
    );
    panel_layer.set_margin(top, right, bottom, left);
    panel_layer.set_exclusive_zone(0);
    panel_layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    state.panel.panel_surface = Some(panel_surface);
    state.panel.panel_layer = Some(panel_layer);
    state.panel.panel_output = state.outputs.first().map(|o| o.id);

    state.panel.panel_surface.as_ref().unwrap().commit();
    println!("Hyprrust: waiting for initial layer-shell configure.");

    run(&mut state, &conn, &mut queue)?;
    teardown(&mut state);
    let _ = conn.flush();
    println!("Hyprrust exited cleanly.");
    Ok(())
}

/// Destroys surfaces in role-safe order, then drops the remaining globals.
fn teardown(state: &mut State) {
    if let Some(region) = state.panel.panel_input_region.take() {
        region.destroy();
    }
    if let Some(buffer) = state.panel.panel_buffer.take() {
        buffer.proxy.destroy();
    }
    if let Some(layer_surface) = state.panel.panel_layer.take() {
        layer_surface.destroy();
    }
    if let Some(surface) = state.panel.panel_surface.take() {
        surface.destroy();
    }
    while let Some(layer) = state.wallpapers.pop() {
        if let Some(buffer) = &layer.buffer {
            buffer.proxy.destroy();
        }
        if let Some(layer_surface) = &layer.layer {
            layer_surface.destroy();
        }
        if let Some(surface) = &layer.surface {
            surface.destroy();
        }
    }
    while let Some(bar) = state.bars.pop() {
        if let Some(buffer) = &bar.buffer {
            buffer.proxy.destroy();
        }
        if let Some(layer) = &bar.layer {
            layer.destroy();
        }
        if let Some(surface) = &bar.surface {
            surface.destroy();
        }
    }
    if let Some(layer_shell) = state.layer_shell.take() {
        layer_shell.destroy();
    }
    drop(state.shm.take());
    drop(state.compositor.take());
}
