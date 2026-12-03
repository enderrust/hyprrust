//! Single-threaded Wayland event loop and one-second update tick.

use std::{
    error::Error,
    io,
    os::fd::{AsFd, AsRawFd},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wayland_client::Connection;

use crate::{
    metrics::{local_clock, system_status, workspace_status},
    panel::set_panel_open,
    render::maybe_render,
    state::{State, shutdown_requested},
    wayland::drain_notifications,
};

/// Runs until the compositor closes the surface, a fatal error occurs, or a
/// shutdown signal arrives.
pub fn run(
    state: &mut State,
    conn: &Connection,
    queue: &mut wayland_client::EventQueue<State>,
    _registry: wayland_client::protocol::wl_registry::WlRegistry,
) -> Result<(), Box<dyn Error>> {
    let qh = queue.handle();
    let _ = qh;

    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let until_next_second =
        Duration::from_secs(1) - Duration::from_nanos(since_epoch.subsec_nanos().into());
    let mut next_tick = Instant::now() + until_next_second;

    while state.running {
        if shutdown_requested() {
            state.running = false;
            break;
        }

        queue.dispatch_pending(state)?;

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
            crate::wayland::sync_bluetooth(state);
            drain_notifications(state);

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
            set_panel_open(state, false);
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

        maybe_render(state)?;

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
            .notifications_open
            .then(|| state.dbus_monitor.as_ref())
            .flatten()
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

            if count == 2 {
                if fds[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    state.notifications_open = false;
                }

                if state.notifications_open && fds[1].revents & libc::POLLIN != 0 {
                    drain_notifications(state);
                }
            }
        } else {
            drop(guard);
        }
    }

    Ok(())
}
