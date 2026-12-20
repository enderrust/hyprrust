//! Single-threaded Wayland event loop and periodic update tick.

use std::{
    error::Error,
    io,
    os::fd::{AsFd, AsRawFd},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wayland_client::Connection;

use crate::{
    actions, config,
    hypr::WorkspaceInfo,
    metrics::{MetricNeeds, clock_signature, sample_metrics, tick_interval},
    panel::{
        close_panel, open_popup, panel_anchor, refresh_popup, resize_panel, update_panel_margin,
    },
    render::maybe_render,
    state::{State, shutdown_requested},
    wayland::{apply_bar_geometry, pump_session_bus, pump_system_bus},
};

/// True for transient IO errors (EAGAIN/EINTR) anywhere in an
/// error's source chain. The Wayland socket is non-blocking: under
/// compositor load a flush/read/dispatch can legitimately return
/// WouldBlock, and treating that as fatal turned a busy moment
/// into a systemd restart loop (exit → reconfigure → EAGAIN).
fn is_transient_io(error: &(dyn Error + 'static)) -> bool {
    fn transient_kind(kind: io::ErrorKind) -> bool {
        matches!(kind, io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
    }
    if let Some(io) = error.downcast_ref::<io::Error>() {
        return transient_kind(io.kind());
    }
    // WaylandError overrides legacy `cause()`, not `source()`, so the
    // generic source-chain walk below never reaches its io::Error and
    // every flush WouldBlock used to be fatal. Unwrap it directly.
    if let Some(wayland) = error.downcast_ref::<wayland_client::backend::WaylandError>() {
        return matches!(wayland, wayland_client::backend::WaylandError::Io(io) if transient_kind(io.kind()));
    }
    if let Some(dispatch) = error.downcast_ref::<wayland_client::DispatchError>() {
        return matches!(
            dispatch,
            wayland_client::DispatchError::Backend(wayland_client::backend::WaylandError::Io(io))
                if transient_kind(io.kind())
        );
    }
    let mut current = error.source();
    while let Some(err) = current {
        if let Some(io) = err.downcast_ref::<io::Error>() {
            return transient_kind(io.kind());
        }
        current = err.source();
    }
    false
}

/// Re-reads the config on each tick when its modification time changed.
///
/// A broken file never replaces the running bar: the parse error stays visible
/// until the next successful reload.
fn reload_config(state: &mut State, qh: &wayland_client::QueueHandle<State>) {
    let mtime = config::modified(&state.config_path);
    if mtime == state.config_mtime {
        return;
    }
    state.config_mtime = mtime;

    match config::Config::reload_from(&state.config_path, &state.config) {
        Ok(next) => {
            state.config_error = None;
            state.dirty = true;
            if let Some(next) = next {
                apply_config(state, next, qh);
            }
        }
        Err(error) => {
            eprintln!("Hyprrust config reload rejected: {error}");
            state.config_error = Some(short_error(&error));
            state.dirty = true;
        }
    }
}

/// Applies a validated config and requests only the updates it needs.
fn apply_config(state: &mut State, next: config::Config, qh: &wayland_client::QueueHandle<State>) {
    let old = std::mem::replace(&mut state.config, next);
    let config_dir = state
        .config_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    state.text.set_icon_base_dir(config_dir.as_path());

    let font_changed = old.font != state.config.font;
    let bar_changed = old.bar != state.config.bar;
    let layer_changed = old.bar.layer != state.config.bar.layer;
    let panel_changed = old.panel != state.config.panel || old.popups != state.config.popups;

    if font_changed {
        state.text.set_font(&state.config.font);
    }
    if old.max_volume != state.config.max_volume
        && let Some(sender) = state.audio_sender.as_ref()
    {
        let _ = sender.send(crate::audio::AudioCmd::SetMax(state.config.max_volume));
    }

    // Apply animated-wallpaper changes from a config edit the same
    // way the chooser does: clear = stop the engine, set = (re)launch.
    if old.wallpaper.engine != state.config.wallpaper.engine {
        let engine = state.config.wallpaper.engine.trim().to_string();
        if engine.is_empty() {
            // Cancel first: a switch thread still polling for its
            // launch to map must not resurrect the engine we are
            // about to stop (its dead-pid fallback would).
            crate::wallpaper::cancel_engine_switches();
            crate::actions::spawn_shell(crate::wallpaper::ENGINE_STOP_COMMAND);
        } else {
            // Fresh launch: any previous pause flag referred to the
            // old engine process; the sync below (and the tick)
            // re-decides for the new one once it exists.
            state.engine_paused = false;
            let target = state.config.resolved_wallpaper(&engine);
            let outputs: Vec<String> = state.outputs.iter().map(|o| o.name.clone()).collect();
            crate::wallpaper::spawn_engine(&target, &outputs, true);
        }
    }
    sync_engine_pause(state);

    state.clock = clock_signature(
        &state.config.runtime_modules,
        &state.config.font.clock_fallback,
    );
    state.clock_cache.clear();
    state.metric_paths.sensors = state.config.sensors.clone();
    state.tick_interval = tick_interval(&state.config.runtime_modules);
    state.metrics_tick = 0;
    state
        .commands
        .outputs
        .resize(state.config.runtime_modules.len(), String::new());
    state
        .commands
        .next
        .resize(state.config.runtime_modules.len(), Instant::now());
    state.commands.outputs.fill(String::new());
    state.commands.next.fill(Instant::now());
    state.commands.generation = state.commands.generation.wrapping_add(1);
    // Results from the old generation are ignored, so their running markers
    // must not block the freshly scheduled commands for the same indexes.
    state.commands.running.clear();
    state.histories = crate::metrics::graph_history_slots(&state.config.runtime_modules);

    if layer_changed {
        // The protocol layer is selected when the surface is created.
        eprintln!("Hyprrust: bar.layer changes take effect after a restart.");
    }

    if bar_changed || old.output_overrides != state.config.output_overrides {
        for idx in 0..state.bars.len() {
            let name = state.output_name(state.bars[idx].id).to_owned();
            state.bars[idx].config_override = state.config.for_output(&name);
        }
    }

    if bar_changed {
        crate::wayland::reconcile_bars(state, qh);
        apply_bar_geometry(state);
        update_panel_margin(state);
    }

    if bar_changed
        || old.wallpaper != state.config.wallpaper
        || old.output_overrides != state.config.output_overrides
    {
        // bar geometry feeds the wallpaper negative margin, so a bar
        // change must recreate wallpaper surfaces too.
        crate::wayland::reconcile_wallpapers(state, qh);
    }

    if panel_changed {
        let panel = state
            .config
            .popup_panel(&state.panel.popup_name)
            .cloned()
            .unwrap_or_default();
        if let Some(layer_surface) = state.panel.panel_layer.as_ref() {
            layer_surface.set_anchor(panel_anchor(&panel));
        }
        update_panel_margin(state);
        if state.panel.panel_open {
            resize_panel(state);
        }
    }

    // Close a popup that no longer exists or lost its trigger module.
    if state.panel.panel_open {
        let popup_exists = state.config.popup(&state.panel.popup_name).is_some();
        let module_valid = state.panel.popup_module.is_none_or(|index| {
            state
                .config
                .runtime_modules
                .get(index)
                .and_then(config::ModuleConfig::popup_name)
                == Some(state.panel.popup_name.as_str())
        });
        if !popup_exists || !module_valid {
            close_panel(state);
        } else if state.panel.popup_module.is_none() {
            state.panel.popup_module =
                state.config.runtime_modules.iter().position(|module| {
                    module.popup_name() == Some(state.panel.popup_name.as_str())
                });
        }
    }

    if !state
        .config
        .runtime_modules
        .iter()
        .any(|module| module.kind == config::ModuleKind::Bluetooth)
    {
        // Drop a stale hit box before the next frame so pointer input cannot
        // reopen a panel whose anchor module no longer exists.
        for bar in &mut state.bars {
            bar.layout.bluetooth_boxes.clear();
        }
        if state.panel.popup_name == "bluetooth" {
            state.panel.panel_trigger_x = None;
            close_panel(state);
        }
    }

    state.dirty = true;
    println!("Hyprrust: config reloaded.");
}

/// Appends the current metrics to the graph histories.
fn push_history(state: &mut State) {
    let values = [
        state.metrics.cpu,
        state.metrics.ram,
        state.metrics.temp,
        state.metrics.storage,
        state.metrics.battery,
        state.metrics.brightness,
        state.metrics.gpu,
        state.metrics.cpu_freq,
    ];

    for (history, value) in state.histories.iter_mut().zip(values) {
        if history.capacity() == 0 {
            continue;
        }
        let Some(value) = value else { continue };
        push_history_value(history, value);
    }
}

fn push_history_value(history: &mut std::collections::VecDeque<u8>, value: u32) {
    const LIMIT: usize = 60;
    if history.len() == LIMIT {
        history.pop_front();
    }
    history.push_back(value.min(100) as u8);
}

/// Runs due `custom` modules and `exec:` sources, caching their first line.
fn update_custom(state: &mut State, now: Instant) {
    let mut changed = false;

    while let Ok((index, generation, output)) = state.commands.results.try_recv() {
        if state.commands.running.get(&index) == Some(&generation) {
            state.commands.running.remove(&index);
        }
        if generation == state.commands.generation
            && let Some(slot) = state.commands.outputs.get_mut(index)
            && *slot != output
        {
            *slot = output;
            changed = true;
        }
    }

    for index in 0..state.config.runtime_modules.len() {
        let module = &state.config.runtime_modules[index];
        let command = module.command.as_deref().or_else(|| {
            module
                .source
                .as_deref()
                .and_then(|source| source.strip_prefix("exec:"))
        });
        let Some(command) = command else { continue };

        let next = state.commands.next.get(index).copied().unwrap_or(now);
        if now < next {
            continue;
        }
        if state.commands.running.contains_key(&index) {
            continue;
        }

        let interval = Duration::from_secs(module.interval.unwrap_or(30));
        if let Some(slot) = state.commands.next.get_mut(index) {
            *slot = now + interval;
        }

        let command = command.to_string();
        let sender = state.commands.sender.clone();
        let generation = state.commands.generation;
        state.commands.running.insert(index, generation);
        std::thread::spawn(move || {
            let output = actions::capture(&command).unwrap_or_default();
            let _ = sender.send((index, generation, output));
        });
    }

    if changed {
        state.dirty = true;
    }
}

/// Copies a changed Hyprland label into the bar state.
fn apply_workspace(state: &mut State, mut workspace: WorkspaceInfo) {
    let output_names: Vec<String> = state.outputs.iter().map(|o| o.name.clone()).collect();
    crate::hypr::expand_global_monitors(&mut workspace, &output_names);
    if workspace.name == state.workspace.name
        && workspace.title == state.workspace.title
        && workspace.class == state.workspace.class
        && workspace.occupied == state.workspace.occupied
        && workspace.urgent == state.workspace.urgent
        && workspace.submap == state.workspace.submap
        && workspace.layout == state.workspace.layout
        && workspace.active_by_monitor == state.workspace.active_by_monitor
        && workspace.occupied_by_monitor == state.workspace.occupied_by_monitor
        && workspace.fullscreen_by_monitor == state.workspace.fullscreen_by_monitor
        && workspace.maximized_by_monitor == state.workspace.maximized_by_monitor
        && workspace.covering_by_monitor == state.workspace.covering_by_monitor
    {
        state.workspace.active_address = workspace.active_address;
        // Unchanged snapshot (e.g. first pump after startup): the
        // engine pause state may still need its first evaluation.
        sync_engine_pause(state);
        return;
    }

    state.workspace.name = workspace.name;
    state.workspace.title = workspace.title;
    state.workspace.class = workspace.class;
    state.workspace.active_address = workspace.active_address;
    state.workspace.occupied = workspace.occupied;
    state.workspace.urgent = workspace.urgent;
    state.workspace.submap = workspace.submap;
    state.workspace.layout = workspace.layout;
    state.workspace.active_by_monitor = workspace.active_by_monitor;
    state.workspace.occupied_by_monitor = workspace.occupied_by_monitor;
    state.workspace.fullscreen_by_monitor = workspace.fullscreen_by_monitor;
    state.workspace.maximized_by_monitor = workspace.maximized_by_monitor;
    state.workspace.covering_by_monitor = workspace.covering_by_monitor;
    // Mark bars whose fullscreen auto-hide state flipped so the render
    // loop applies/releases the blanked state on its next pass.
    let bar_names: Vec<(usize, String)> = state
        .bars
        .iter()
        .enumerate()
        .map(|(i, b)| (i, state.output_name(b.id).to_string()))
        .collect();
    for (idx, monitor) in bar_names {
        let auto_hide = state.bars[idx]
            .config_override
            .as_ref()
            .map(|c| c.bar.auto_hide_fullscreen)
            .unwrap_or(state.config.bar.auto_hide_fullscreen);
        let hide = auto_hide
            && state
                .workspace
                .active_by_monitor
                .get(&monitor)
                .is_some_and(|active| {
                    let in_set = |map: &std::collections::HashMap<
                        String,
                        std::collections::HashSet<String>,
                    >| {
                        map.get(&monitor).is_some_and(|set| set.contains(active))
                    };
                    in_set(&state.workspace.fullscreen_by_monitor)
                        || in_set(&state.workspace.covering_by_monitor)
                });
        if hide != state.bars[idx].hidden_applied {
            state.bars[idx].dirty = true;
        }
    }
    sync_engine_pause(state);
    state.dirty = true;
}

/// Pause the animated wallpaper engine while every output is
/// covered by a fullscreen/maximized window (it would keep
/// rendering unseen frames at full cost); resume on uncover.
/// SIGSTOP/SIGCONT freeze and resume it in place — the last frame
/// stays under the windows. Called on workspace snapshots and on
/// config applies (a reload that launches an engine while covered
/// must pause it without waiting for the next Hyprland event).
fn sync_engine_pause(state: &mut State) {
    if state.config.wallpaper.engine.trim().is_empty() {
        state.engine_paused = false;
        return;
    }
    let names: Vec<String> = state.outputs.iter().map(|o| o.name.clone()).collect();
    let covered = crate::wallpaper::outputs_covered(
        &names,
        &state.workspace.active_by_monitor,
        &state.workspace.fullscreen_by_monitor,
        &state.workspace.maximized_by_monitor,
    );
    if covered != state.engine_paused {
        // Synchronous: only record the pause state that actually
        // applied (no pid yet during a launch = retry next tick).
        let signaled = crate::wallpaper::signal_engine(if covered { "-STOP" } else { "-CONT" });
        if signaled {
            state.engine_paused = covered;
        }
    }
}

/// Keeps the in-bar error label short.
fn short_error(error: &str) -> String {
    let first = error
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("invalid config");
    first.chars().take(80).collect()
}

/// Logs when a tick segment exceeds `HYPRRUST_SLOW_MS` (if set).
fn budget_log(label: &str, started: Instant, threshold_ms: Option<u64>) {
    if let Some(ms) = threshold_ms {
        let elapsed = started.elapsed().as_millis() as u64;
        if elapsed > ms {
            eprintln!("Hyprrust slow {label}: {elapsed}ms (budget {ms}ms)");
        }
    }
}

/// Applies one IPC command line: `toggle:<popup>` opens the popup, or
/// closes it when it is already open (keybind-friendly);
/// `screenshot[:edit|:full|:full-edit]` runs the screenshot action;
/// `reload` re-reads the config on the next tick.
fn apply_ipc_command(state: &mut State, command: &str, qh: &wayland_client::QueueHandle<State>) {
    if command == "reload" {
        eprintln!("Hyprrust: config reload requested via IPC");
        crate::wayland::run_action(state, "reload_config", None, qh);
        return;
    }
    // Whitelist exact screenshot commands: anything else falls
    // through to run_action's raw-shell fallback, which must never
    // be reachable from the IPC socket.
    if matches!(
        command,
        "screenshot"
            | "screenshot:edit"
            | "screenshot:region"
            | "screenshot:region-edit"
            | "screenshot:full"
            | "screenshot:full-edit"
    ) {
        crate::wayland::run_action(state, command, None, qh);
        return;
    }
    let Some(name) = command.strip_prefix("toggle:") else {
        eprintln!("Hyprrust: ignoring unknown IPC command {command:?}");
        return;
    };
    if state.panel.panel_open && state.panel.popup_name == name {
        state.panel.hover_suppressed = true;
        close_panel(state);
    } else {
        open_popup(state, name, None, qh);
    }
}

/// Runs until the compositor closes the surface, a fatal error occurs, or a
/// shutdown signal arrives.
pub fn run(
    state: &mut State,
    conn: &Connection,
    queue: &mut wayland_client::EventQueue<State>,
) -> Result<(), Box<dyn Error>> {
    // IPC socket for `hyprrust toggle-popup <name>` (optional: the bar
    // runs fine without XDG_RUNTIME_DIR, it just cannot be keybound).
    let mut ipc = match crate::ipc::IpcServer::bind() {
        Ok(server) => Some(server),
        Err(error) => {
            eprintln!("Hyprrust: IPC socket unavailable: {error}");
            None
        }
    };
    // Relaunch the persisted animated wallpaper (if any) once at
    // startup. A previous bar instance may have SIGSTOP-paused the
    // engine (covered outputs); our in-memory pause flag starts
    // unset, so explicitly CONT it or it would stay frozen until
    // the next cover/uncover cycle.
    let engine = state.config.wallpaper.engine.trim().to_string();
    if !engine.is_empty() {
        let target = state.config.resolved_wallpaper(&engine);
        let outputs: Vec<String> = state.outputs.iter().map(|o| o.name.clone()).collect();
        crate::wallpaper::spawn_engine(&target, &outputs, false);
        crate::wallpaper::cont_engine();
    }
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let until_next_second =
        Duration::from_secs(1) - Duration::from_nanos(since_epoch.subsec_nanos().into());
    let mut next_tick = Instant::now() + until_next_second;
    let qh = queue.handle();
    let slow_ms = std::env::var("HYPRRUST_SLOW_MS")
        .ok()
        .and_then(|v| v.parse().ok());

    while state.running {
        if shutdown_requested() {
            state.running = false;
            break;
        }

        match queue.dispatch_pending(state) {
            Ok(_) => {}
            Err(e) if is_transient_io(&e) => {}
            Err(e) => return Err(e.into()),
        }

        if !state.running {
            break;
        }

        // Key repeat: re-apply the held key when its deadline passed.
        crate::input::poll_key_repeat(state, &qh);

        // Delayed hover-open: fire once the pointer has dwelled on the
        // module for its configured delay (pending cleared on move-away).
        if let Some((name, index, deadline)) = state.panel.hover_pending.clone()
            && Instant::now() >= deadline
        {
            state.panel.hover_pending = None;
            if state.bars.iter().any(|b| b.hover_module == Some(index)) {
                state.panel.opened_by_hover = true;
                open_popup(state, &name, Some(index), &qh);
            }
        }

        let now = Instant::now();
        if now >= next_tick {
            let seg = Instant::now();
            reload_config(state, &qh);
            budget_log("config reload", seg, slow_ms);
            // Workspace snapshots arrive only on Hyprland events;
            // a covered output with no events (e.g. a fullscreen
            // game at startup) still needs its pause evaluated.
            sync_engine_pause(state);

            if state
                .config
                .runtime_modules
                .iter()
                .any(|module| module.kind == config::ModuleKind::Clock)
            {
                let updated_clock = clock_signature(
                    &state.config.runtime_modules,
                    &state.config.font.clock_fallback,
                );
                if updated_clock != state.clock {
                    state.clock = updated_clock;
                    state.dirty = true;
                }
                for module in &state.config.runtime_modules {
                    if module.kind == config::ModuleKind::Clock {
                        let fmt = module.text_format();
                        state.clock_cache.insert(
                            fmt.to_string(),
                            crate::metrics::format_clock_with(
                                fmt,
                                &state.config.font.clock_fallback,
                            ),
                        );
                    }
                }
            }

            let seg = Instant::now();
            if let Some(workspace) = state.workspace.monitor.tick() {
                apply_workspace(state, workspace);
            }
            budget_log("workspace tick", seg, slow_ms);

            // Reconnect dead buses (throttled inside the monitor).
            let reconnected = state
                .dbus_monitor
                .as_mut()
                .is_some_and(|monitor| monitor.tick_reconnect(now));
            if reconnected {
                crate::wayland::sync_bluetooth(state);
                state.dirty = true;
            }

            state.metrics_tick = state.metrics_tick.wrapping_add(1);
            let mut needs = MetricNeeds::from_modules(&state.config.runtime_modules);
            // The control-center popup and brightness OSD read the
            // brightness metric even without a brightness module.
            if state
                .config
                .popups
                .iter()
                .any(|p| matches!(p.source.trim(), "control" | "brightness" | "dashboard"))
            {
                needs.include_brightness();
            }
            let seg = Instant::now();
            let updated_metrics = sample_metrics(
                &mut state.cpu_prev,
                needs,
                state.metrics,
                state.metrics_tick,
                &mut state.metric_paths,
            );
            budget_log("metrics sample", seg, slow_ms);
            if updated_metrics != state.metrics {
                state.metrics = updated_metrics;
                state.dirty = true;
            }
            // Transient volume/brightness OSDs on change (quickshell-style).
            match (state.osd_brightness, state.metrics.brightness) {
                (None, Some(v)) => state.osd_brightness = Some(v),
                (Some(prev), Some(v)) if v != prev => {
                    let panel = crate::panel::osd_panel_config(state, "brightness");
                    state.brightness_rows = crate::panel::brightness_osd_rows(v, &panel);
                    crate::panel::show_osd(state, "brightness", &qh);
                    state.osd_brightness = Some(v);
                }
                (_, None) => state.osd_brightness = None,
                _ => {}
            }
            let audio_now = state
                .audio
                .lock()
                .map(|g| (g.volume, g.muted))
                .unwrap_or_default();
            match state.osd_volume {
                None => state.osd_volume = Some(audio_now),
                Some(prev) if prev != audio_now => {
                    let panel = crate::panel::osd_panel_config(state, "volume");
                    state.volume_rows =
                        crate::panel::volume_osd_rows(audio_now.0, audio_now.1, &panel);
                    crate::panel::show_osd(state, "volume", &qh);
                    state.osd_volume = Some(audio_now);
                }
                _ => {}
            }
            push_history(state);
            update_custom(state, now);
            // Position polling costs a D-Bus round-trip per tick; only
            // pay it when something displays playback position (media
            // circle rings or the open media popup).
            let media_position_needed = state.panel.panel_open
                && matches!(
                    state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                    Some(crate::config::PopupSource::Media)
                )
                || state.config.runtime_modules.iter().any(|m| {
                    m.kind == config::ModuleKind::Media
                        && m.render == Some(config::RenderKind::Circle)
                });
            if media_position_needed && let Some(monitor) = state.dbus_monitor.as_mut() {
                monitor.poll_playing_media();
            }

            while next_tick <= now {
                next_tick += state.tick_interval;
            }
        }

        // Drain/spawn popup workers every iteration; the interval gate inside
        // keeps this from launching more often than the popup's own period.
        refresh_popup(state, now, false);

        if let Some(deadline) = state.panel.animation_deadline
            && now >= deadline
        {
            state.panel.animation_deadline = None;
        }

        if let Some(deadline) = state.panel.panel_close_deadline
            && now >= deadline
        {
            state.panel.panel_close_deadline = None;
            close_panel(state);
        }

        crate::panel::tick_transient(state, now);

        if state.panel.animation_deadline.is_none()
            && state.panel.panel_progress != if state.panel.panel_open { 1.0 } else { 0.0 }
        {
            let target = if state.panel.panel_open { 1.0 } else { 0.0 };
            let animation_ms = state
                .config
                .popup_panel(&state.panel.popup_name)
                .map(|panel| panel.animation_ms)
                .unwrap_or(0);
            let step = if animation_ms == 0 {
                1.0
            } else {
                (40.0 / animation_ms as f32).max(0.01)
            };
            state.panel.panel_progress = if state.panel.panel_progress < target {
                (state.panel.panel_progress + step).min(target)
            } else {
                (state.panel.panel_progress - step).max(target)
            };
            // Panel-only change: do not fan out to every bar.
            state.panel.panel_dirty = true;

            if state.panel.panel_progress != target {
                state.panel.animation_deadline = Some(now + Duration::from_millis(40));
            }
        }

        let seg = Instant::now();
        maybe_render(state)?;
        budget_log("render", seg, slow_ms);

        if !state.running {
            break;
        }

        // A full socket buffer under compositor load is transient:
        // pending requests stay queued and flush retries next loop.
        match conn.flush() {
            Ok(()) => {}
            Err(e) if is_transient_io(&e) => {}
            Err(e) => return Err(e.into()),
        }

        let Some(guard) = conn.prepare_read() else {
            continue;
        };

        let mut wake = state
            .panel
            .animation_deadline
            .into_iter()
            .chain(state.panel.panel_close_deadline)
            .chain(state.transient.deadline)
            .chain(crate::panel::transient_frame_deadline(state, now))
            .chain(state.panel.hover_pending.as_ref().map(|(_, _, at)| *at))
            .chain(state.input.repeat.deadline)
            .fold(next_tick, Instant::min);
        if state.panel.popup_running {
            // Wake soon to apply the worker's result instead of waiting for
            // the next 1–5 s tick.
            wake = wake.min(Instant::now() + Duration::from_millis(100));
        }
        let timeout = wake.saturating_duration_since(Instant::now());
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;

        let wayland_fd = conn.as_fd().as_raw_fd();
        let (session_fd, system_fd, monitor_fd) =
            state
                .dbus_monitor
                .as_ref()
                .map_or((None, None, None), |monitor| {
                    (
                        monitor.session_fd(),
                        monitor.system_fd(),
                        monitor.session_monitor_fd(),
                    )
                });

        // Wayland, session bus, system bus, Hyprland events. poll() ignores
        // entries whose fd is negative, so a missing socket drops out.
        let mut fds = [
            libc::pollfd {
                fd: wayland_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: session_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: system_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: state.workspace.monitor.fd().unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: monitor_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: ipc.as_ref().map_or(-1, crate::ipc::IpcServer::fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };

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
                match guard.read() {
                    Ok(_) => {}
                    Err(e) if is_transient_io(&e) => {}
                    Err(e) => return Err(e.into()),
                }
            } else {
                drop(guard);
            }

            // Any event on a bus socket, including HUP and ERR, goes to the
            // pump: its read reports EOF or the error and closes that bus.
            if fds[1].revents != 0 || fds[4].revents != 0 {
                pump_session_bus(state, &qh);
            }

            if fds[2].revents != 0 {
                pump_system_bus(state);
            }

            if fds[3].revents != 0
                && let Some(workspace) = state.workspace.monitor.pump()
            {
                apply_workspace(state, workspace);
            }

            if fds[5].revents != 0
                && let Some(server) = ipc.as_mut()
            {
                for command in server.poll_commands() {
                    apply_ipc_command(state, &command, &qh);
                }
            }
        } else {
            drop(guard);
        }
    }

    // The engine is a transient unit that survives the bar by
    // design; don't leave it SIGSTOP-frozen after a clean exit.
    if state.engine_paused {
        crate::wallpaper::cont_engine();
    }

    Ok(())
}

#[cfg(test)]
mod history_tests {
    use std::collections::VecDeque;

    #[test]
    fn transient_io_unwraps_wayland_error_variants() {
        use super::is_transient_io;
        use std::io;
        let would_block = || io::Error::from(io::ErrorKind::WouldBlock);
        // Bare io errors.
        assert!(is_transient_io(&would_block()));
        assert!(!is_transient_io(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
        // WaylandError::Io (cause()-only chain: the regression this
        // guards — flush errors arrive in exactly this shape).
        let wayland_err = wayland_client::backend::WaylandError::Io(would_block());
        assert!(is_transient_io(&wayland_err));
        let fatal = wayland_client::backend::WaylandError::Io(io::Error::from(
            io::ErrorKind::ConnectionReset,
        ));
        assert!(!is_transient_io(&fatal));
        // DispatchError::Backend wrapping.
        let dispatch_err = wayland_client::DispatchError::from(wayland_err);
        assert!(is_transient_io(&dispatch_err));
        // Protocol errors are never transient.
        assert!(!format!("{dispatch_err}").is_empty());
    }

    #[test]
    fn bounded_history_discards_oldest_sample() {
        let mut history: VecDeque<u8> = (0..60).collect();
        super::push_history_value(&mut history, 99);
        assert_eq!(history.len(), 60);
        assert_eq!(history.front(), Some(&1));
        assert_eq!(history.back(), Some(&99));
    }
}
