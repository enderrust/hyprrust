//! Single-threaded Wayland event loop and periodic update tick.

use std::{
    error::Error,
    io,
    os::fd::{AsFd, AsRawFd},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wayland_client::Connection;

use crate::{
    config,
    metrics::{MetricNeeds, WorkspaceInfo, clock_signature, sample_metrics, tick_interval},
    render::maybe_render,
    state::{State, shutdown_requested},
    wayland::apply_bar_geometry,
};

/// True for transient IO errors (EAGAIN/EINTR) anywhere in an
/// error's source chain. The Wayland socket is non-blocking: under
/// compositor load a flush/read/dispatch can legitimately return
/// WouldBlock, and treating that as fatal would exit the bar.
fn is_transient_io(error: &(dyn Error + 'static)) -> bool {
    let mut current: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(err) = current {
        if let Some(io) = err.downcast_ref::<io::Error>() {
            return matches!(
                io.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            );
        }
        current = err.source();
    }
    false
}

/// Re-reads the config on each tick when its modification time changed.
///
/// A broken file never replaces the running bar: the parse error stays visible
/// until the next successful reload.
fn reload_config(state: &mut State) {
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
                apply_config(state, next);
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
fn apply_config(state: &mut State, next: config::Config) {
    let old = std::mem::replace(&mut state.config, next);

    let font_changed = old.font != state.config.font;
    let bar_changed = old.bar != state.config.bar;
    let layer_changed = old.bar.layer != state.config.bar.layer;

    if font_changed {
        state.text.set_font(&state.config.font);
    }

    state.clock = clock_signature(&state.config.modules);
    state.tick_interval = tick_interval(&state.config.modules);
    state.metrics_tick = 0;

    if layer_changed {
        // The protocol layer is selected when the surface is created.
        eprintln!("Hyprrust: bar.layer changes take effect after a restart.");
    }

    if bar_changed {
        apply_bar_geometry(state);
    }

    state.dirty = true;
    println!("Hyprrust: config reloaded.");
}

/// Copies a changed Hyprland label into the bar state.
fn apply_workspace(state: &mut State, workspace: WorkspaceInfo) {
    if workspace.name == state.workspace_name
        && workspace.title == state.window_title
        && workspace.class == state.window_class
    {
        return;
    }

    state.workspace_name = workspace.name;
    state.window_title = workspace.title;
    state.window_class = workspace.class;
    state.dirty = true;
}

/// Keeps the in-bar error label short.
fn short_error(error: &str) -> String {
    let first = error
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("invalid config");
    first.chars().take(80).collect()
}

/// Runs until the compositor closes the surface, a fatal error occurs, or a
/// shutdown signal arrives.
pub fn run(
    state: &mut State,
    conn: &Connection,
    queue: &mut wayland_client::EventQueue<State>,
) -> Result<(), Box<dyn Error>> {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let until_next_second =
        Duration::from_secs(1) - Duration::from_nanos(since_epoch.subsec_nanos().into());
    let mut next_tick = Instant::now() + until_next_second;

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

        let now = Instant::now();
        if now >= next_tick {
            reload_config(state);

            if state
                .config
                .modules
                .iter()
                .any(|module| module.kind == config::ModuleKind::Clock)
            {
                let updated_clock = clock_signature(&state.config.modules);
                if updated_clock != state.clock {
                    state.clock = updated_clock;
                    state.dirty = true;
                }
            }

            if let Some(workspace) = state.workspace_monitor.tick() {
                apply_workspace(state, workspace);
            }

            state.metrics_tick = state.metrics_tick.wrapping_add(1);
            let needs = MetricNeeds::from_modules(&state.config.modules);
            let updated_metrics = sample_metrics(
                &mut state.cpu_prev,
                needs,
                state.metrics,
                state.metrics_tick,
                &mut state.metric_paths,
            );
            if updated_metrics != state.metrics {
                state.metrics = updated_metrics;
                state.dirty = true;
            }

            while next_tick <= now {
                next_tick += state.tick_interval;
            }
        }

        maybe_render(state)?;

        if !state.running {
            break;
        }

        match conn.flush() {
            Ok(()) => {}
            Err(e) if is_transient_io(&e) => {}
            Err(e) => return Err(e.into()),
        }

        let Some(guard) = conn.prepare_read() else {
            continue;
        };

        let timeout = next_tick.saturating_duration_since(Instant::now());
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;

        let wayland_fd = conn.as_fd().as_raw_fd();
        // Wayland and Hyprland events. poll() ignores
        // entries whose fd is negative, so a missing socket drops out.
        let mut fds = [
            libc::pollfd {
                fd: wayland_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: state.workspace_monitor.fd().unwrap_or(-1),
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

            if fds[1].revents != 0
                && let Some(workspace) = state.workspace_monitor.pump()
            {
                apply_workspace(state, workspace);
            }
        } else {
            drop(guard);
        }
    }

    Ok(())
}
