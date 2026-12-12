//! Pointer action parsing and shell command execution.
//!
//! Actions run detached from the event loop. One long-lived reaper thread
//! reaps every detached child so repeated clicks do not accumulate zombies.
//! Captured commands (`custom`/`exec:`) run with a deadline and output cap
//! so a hanging or flooding command cannot strand a worker or grow memory.

use std::{
    process::{Child, Command},
    sync::{OnceLock, mpsc},
};

/// One configured interaction.
pub(crate) enum Action {
    Shell(String),
    Reload,
    TogglePopup(String),
    WorkspaceNext,
    WorkspacePrevious,
    /// MPRIS player control (`playpause`, `next`, `previous`, `stop`, …).
    Media(String),
    /// Audio volume/mute control handled by the PulseAudio worker.
    Audio(crate::audio::AudioCmd),
    /// Backlight adjustment by percent delta.
    Brightness(i32),
    /// Toggle the Wayland idle inhibitor.
    IdleToggle,
    /// Toggle NetworkManager wireless.
    WifiToggle,
    /// Toggle Bluetooth adapter power.
    BluetoothToggle,
    /// Toggle notification DND.
    NotificationsDnd,
    /// Screenshot via grim/slurp/satty (region by default, full screen
    /// when `full`, opened in satty when `edit`).
    Screenshot {
        edit: bool,
        full: bool,
    },
}

/// Parses `exec:...`, `reload_config`, `toggle_popup:bluetooth`, and
/// `workspace:next|prev`. Any other value is a raw shell command.
pub(crate) fn parse(action: &str) -> Option<Action> {
    let action = action.trim();
    if action.is_empty() {
        return None;
    }

    if let Some(command) = action.strip_prefix("exec:") {
        return Some(Action::Shell(command.trim().to_string()));
    }

    if let Some(command) = action.strip_prefix("media:") {
        let command = command.trim();
        return (!command.is_empty()).then(|| Action::Media(command.to_string()));
    }

    if let Some(name) = action.strip_prefix("toggle_popup:") {
        let name = name.trim();
        return (!name.is_empty()).then(|| Action::TogglePopup(name.to_string()));
    }

    match action {
        "audio:up" | "volume:up" => Some(Action::Audio(crate::audio::AudioCmd::Adjust(5))),
        "audio:down" | "volume:down" => Some(Action::Audio(crate::audio::AudioCmd::Adjust(-5))),
        "audio:mute" | "volume:mute" => Some(Action::Audio(crate::audio::AudioCmd::ToggleMute)),
        "mic:up" => Some(Action::Audio(crate::audio::AudioCmd::AdjustSource(5))),
        "mic:down" => Some(Action::Audio(crate::audio::AudioCmd::AdjustSource(-5))),
        "mic:mute" => Some(Action::Audio(crate::audio::AudioCmd::ToggleSourceMute)),
        "brightness:up" => Some(Action::Brightness(5)),
        "brightness:down" => Some(Action::Brightness(-5)),
        // Power actions are fixed commands (no user input): lock via
        // hyprlock, the rest via logind/systemctl. Suspend locks
        // first through hypridle's before_sleep_cmd when it runs.
        "power:lock" => Some(Action::Shell("pidof hyprlock || hyprlock".to_string())),
        "power:suspend" => Some(Action::Shell("systemctl suspend".to_string())),
        "power:restart" => Some(Action::Shell("systemctl reboot".to_string())),
        "power:shutdown" => Some(Action::Shell("systemctl poweroff".to_string())),
        "power:logoff" => Some(Action::Shell("loginctl terminate-user $USER".to_string())),
        "idle:toggle" => Some(Action::IdleToggle),
        "wifi:toggle" => Some(Action::WifiToggle),
        "bluetooth:toggle" => Some(Action::BluetoothToggle),
        "notifications:dnd" => Some(Action::NotificationsDnd),
        "screenshot" | "screenshot:region" => Some(Action::Screenshot {
            edit: false,
            full: false,
        }),
        "screenshot:edit" | "screenshot:region-edit" => Some(Action::Screenshot {
            edit: true,
            full: false,
        }),
        "screenshot:full" => Some(Action::Screenshot {
            edit: false,
            full: true,
        }),
        "screenshot:full-edit" => Some(Action::Screenshot {
            edit: true,
            full: true,
        }),
        "reload_config" => Some(Action::Reload),
        "workspace:next" => Some(Action::WorkspaceNext),
        "workspace:prev" => Some(Action::WorkspacePrevious),
        _ => Some(Action::Shell(action.to_string())),
    }
}

/// Runs one shell command without blocking the event loop.
pub(crate) fn spawn_shell(command: &str) {
    if command.trim().is_empty() {
        return;
    }

    match Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => match reaper().send(child) {
            Ok(()) => {}
            Err(mpsc::SendError(mut child)) => {
                // The reaper never exits while the process runs; this is only
                // a fallback so a lost child is not left as a zombie.
                let _ = child.wait();
            }
        },
        Err(error) => eprintln!("Hyprrust action failed: {error}"),
    }
}

/// Spawns a fully-built command detached (stdio already configured by the
/// caller is respected as-is) and hands it to the shared reaper.
pub(crate) fn spawn_detached(mut command: std::process::Command) {
    match command.spawn() {
        Ok(child) => match reaper().send(child) {
            Ok(()) => {}
            Err(mpsc::SendError(mut child)) => {
                let _ = child.wait();
            }
        },
        Err(error) => eprintln!("Hyprrust: spawn failed: {error}"),
    }
}

/// One long-lived thread reaps every detached action process, so rapid clicks
/// do not spawn a waiter thread each.
fn reaper() -> &'static mpsc::Sender<Child> {
    static REAPER: OnceLock<mpsc::Sender<Child>> = OnceLock::new();

    REAPER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<Child>();
        std::thread::spawn(move || {
            // Block when idle; poll only while children are outstanding, so
            // one long-lived child cannot strand later ones as zombies.
            let mut pending: Vec<Child> = Vec::new();
            loop {
                if pending.is_empty() {
                    match receiver.recv() {
                        Ok(child) => pending.push(child),
                        Err(_) => break,
                    }
                    continue;
                }
                match receiver.try_recv() {
                    Ok(child) => pending.push(child),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
                pending.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
                // 1s poll: a zombie lingering up to a second is invisible,
                // and a long-lived child no longer wakes the thread at 20 Hz.
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        });
        sender
    })
}

/// Shell output is capped and killed after a deadline, so a hanging or
/// flooding command (`exec:sleep 60`, `exec:yes`) cannot freeze the bar,
/// strand a worker thread, or grow memory without bound.
const CAPTURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const CAPTURE_MAX_BYTES: usize = 64 * 1024;

/// Kills the child's whole process group, not just the shell, so detached
/// grandchildren cannot outlive the deadline holding the output pipe.
fn kill_group(child: &Child) {
    let pid = child.id() as libc::pid_t;
    if pid > 1 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
fn capture_capped_with(command: &str, timeout: std::time::Duration) -> Option<Vec<u8>> {
    capture_capped_with_mode(command, timeout, CAPTURE_MAX_BYTES, false)
}

fn capture_capped_first_line(command: &str) -> Option<Vec<u8>> {
    capture_capped_with_mode(command, CAPTURE_TIMEOUT, CAPTURE_MAX_BYTES, true)
}

fn capture_capped_with_mode(
    command: &str,
    timeout: std::time::Duration,
    max_bytes: usize,
    first_line_only: bool,
) -> Option<Vec<u8>> {
    use std::{io::Read, os::unix::process::CommandExt, process::Stdio};

    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Own process group, so the deadline can kill grandchildren too.
        .process_group(0)
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 8192];
        let mut out = Vec::new();
        // First-line mode keeps draining (so the child never blocks on a full
        // pipe) but retains nothing past the first non-empty line.
        let mut done = false;
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut start = 0;
                    while start < n && !done && out.len() < max_bytes {
                        if first_line_only
                            && let Some(rel) = buf[start..n].iter().position(|b| *b == b'\n')
                        {
                            let end = start + rel + 1;
                            // Content of the line ending here: retained bytes
                            // after its last newline plus this chunk segment.
                            let retained_tail = match out.iter().rposition(|b| *b == b'\n') {
                                Some(p) => &out[p + 1..],
                                None => &out[..],
                            };
                            let line_nonblank = retained_tail
                                .iter()
                                .chain(&buf[start..end - 1])
                                .any(|b| !b.is_ascii_whitespace());
                            let take = (end - start).min(max_bytes - out.len());
                            out.extend_from_slice(&buf[start..start + take]);
                            start = end;
                            done = line_nonblank;
                            continue;
                        }
                        let take = (n - start).min(max_bytes - out.len());
                        out.extend_from_slice(&buf[start..start + take]);
                        start += take;
                    }
                }
            }
        }
        let _ = tx.send(out);
    });

    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                // The shell exited, but a grandchild may still hold the pipe
                // open. Bound the wait by whatever deadline remains and kill
                // the group if the pipe never reaches EOF.
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                return match rx.recv_timeout(remaining) {
                    Ok(out) => Some(out),
                    Err(_) => {
                        kill_group(&child);
                        None
                    }
                };
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    kill_group(&child);
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

/// Runs a command and returns its first non-empty output line.
pub(crate) fn capture(command: &str) -> Option<String> {
    if command.trim().is_empty() {
        return None;
    }

    let bytes = capture_capped_first_line(command)?;
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// Runs a command and returns all non-empty output lines.
pub(crate) fn capture_lines(command: &str) -> Option<Vec<String>> {
    capture_lines_sized(command, CAPTURE_MAX_BYTES)
}

/// Like [`capture_lines`] with a caller-chosen output cap (still
/// deadline-killed), for producers whose legitimate output exceeds
/// the default 64 KiB.
pub(crate) fn capture_lines_sized(command: &str, max_bytes: usize) -> Option<Vec<String>> {
    if command.trim().is_empty() {
        return None;
    }

    Some(
        String::from_utf8_lossy(&capture_capped_with_mode(
            command,
            CAPTURE_TIMEOUT,
            max_bytes,
            false,
        )?)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect(),
    )
}

/// Quotes one path for the screenshot shell pipeline (single-quote
/// escaping; the path comes from the environment, never user text).
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// `$XDG_PICTURES_DIR` (or `~/Pictures`) + `/Screenshots`, matching the
/// incumbent shell's save directory.
fn screenshot_dir() -> String {
    let base = std::env::var("XDG_PICTURES_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            format!("{home}/Pictures")
        });
    format!("{}/Screenshots", base.trim_end_matches('/'))
}

/// Shell pipeline for a screenshot: capture to a timestamped PNG in
/// `~/Pictures/Screenshots`, optionally edit in satty, then copy the
/// final file to the clipboard. Region mode runs `slurp` (cancelling
/// the selection aborts the chain); nothing is interpolated from
/// user input.
pub(crate) fn screenshot_command(edit: bool, full: bool) -> String {
    let dir = shell_quote(&screenshot_dir());
    let capture = if full {
        "grim \"$F\"".to_string()
    } else {
        "grim -g \"$(slurp)\" \"$F\"".to_string()
    };
    let edit_step = if edit {
        "GSK_RENDERER=gl satty --filename \"$F\" --output-filename \"$F\" \
         --copy-command 'wl-copy --type image/png' && "
    } else {
        ""
    };
    format!(
        "mkdir -p {dir} && F={dir}/'Screenshot_'$(date +%Y-%m-%d-%H%M%S)'_$$.png' \
         && {capture} && [ -s \"$F\" ] && {edit_step}wl-copy --type image/png < \"$F\""
    )
}

/// Sends a workspace navigation request through `hyprctl`, or through
/// MinRustWM's IPC when it is the selected backend (`minrustwm msg
/// 'workspace next|prev'`, per MinRustWM `action::parse`).
pub(crate) fn dispatch_workspace(forward: bool) {
    if crate::hypr::minrust_active() {
        let direction = if forward { "next" } else { "prev" };
        spawn_shell(&format!("minrustwm msg 'workspace {direction}'"));
        return;
    }
    let step = if forward { "+1" } else { "-1" };
    spawn_shell(&format!("hyprctl dispatch workspace e{step}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn hanging_command_times_out() {
        let start = std::time::Instant::now();
        assert!(capture_capped_with("sleep 60", Duration::from_millis(100)).is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn flooding_command_is_capped_and_killed() {
        let out = capture_capped_with("yes", Duration::from_millis(200));
        assert!(out.is_none_or(|bytes| bytes.len() <= CAPTURE_MAX_BYTES));
    }

    #[test]
    fn grandchild_holding_stdout_times_out_and_is_killed() {
        let start = std::time::Instant::now();
        let out = capture_capped_with("(sleep 10) & echo hi", Duration::from_millis(300));
        assert!(out.is_none());
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn screenshot_actions_parse() {
        assert!(matches!(
            parse("screenshot"),
            Some(Action::Screenshot {
                edit: false,
                full: false
            })
        ));
        assert!(matches!(
            parse("screenshot:full-edit"),
            Some(Action::Screenshot {
                edit: true,
                full: true
            })
        ));
        assert!(matches!(parse("screenshot:bogus"), Some(Action::Shell(_))));
    }

    #[test]
    fn screenshot_command_shapes() {
        let region = screenshot_command(false, false);
        assert!(region.contains("grim -g \"$(slurp)\""));
        assert!(region.contains("wl-copy --type image/png"));
        assert!(!region.contains("satty"));
        let full_edit = screenshot_command(true, true);
        assert!(full_edit.contains("grim \"$F\""));
        assert!(full_edit.contains("satty --filename \"$F\""));
        assert!(!full_edit.contains("slurp"));
    }

    #[test]
    fn capture_returns_first_line() {
        assert_eq!(capture("printf 'a\\nb\\n'").as_deref(), Some("a"));
        assert_eq!(
            capture("printf '\\n\\nfoo\\nbar\\n'").as_deref(),
            Some("foo")
        );
    }
}
