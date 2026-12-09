//! Pointer action parsing and shell command execution.
//!
//! Actions run detached from the event loop. A short-lived waiter thread
//! reaps the child so repeated clicks do not accumulate zombies.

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

    if let Some(name) = action.strip_prefix("toggle_popup:") {
        let name = name.trim();
        return (!name.is_empty()).then(|| Action::TogglePopup(name.to_string()));
    }

    match action {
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

    match Command::new("sh").arg("-c").arg(command).spawn() {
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

/// One long-lived thread reaps every detached action process, so rapid clicks
/// do not spawn a waiter thread each.
fn reaper() -> &'static mpsc::Sender<Child> {
    static REAPER: OnceLock<mpsc::Sender<Child>> = OnceLock::new();

    REAPER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<Child>();
        std::thread::spawn(move || {
            // Poll so one long-lived child cannot strand later ones as zombies.
            let mut pending: Vec<Child> = Vec::new();
            loop {
                match receiver.try_recv() {
                    Ok(child) => pending.push(child),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
                pending.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
                std::thread::sleep(std::time::Duration::from_millis(50));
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

fn capture_capped(command: &str) -> Option<Vec<u8>> {
    capture_capped_with(command, CAPTURE_TIMEOUT)
}

fn capture_capped_with(command: &str, timeout: std::time::Duration) -> Option<Vec<u8>> {
    use std::{io::Read, process::Stdio};

    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 8192];
        let mut out = Vec::new();
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out.len() < CAPTURE_MAX_BYTES {
                        let take = n.min(CAPTURE_MAX_BYTES - out.len());
                        out.extend_from_slice(&buf[..take]);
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
                return rx.recv().ok();
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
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
    capture_lines(command)?.into_iter().next()
}

/// Runs a command and returns all non-empty output lines.
pub(crate) fn capture_lines(command: &str) -> Option<Vec<String>> {
    if command.trim().is_empty() {
        return None;
    }

    Some(
        String::from_utf8_lossy(&capture_capped(command)?)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// Sends a workspace navigation request through `hyprctl`.
pub(crate) fn dispatch_workspace(forward: bool) {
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
    fn capture_returns_first_line() {
        assert_eq!(capture("printf 'a\\nb\\n'").as_deref(), Some("a"));
    }
}
