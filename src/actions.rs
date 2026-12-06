//! Pointer action parsing and shell command execution.
//!
//! Actions run detached from the event loop. A short-lived waiter thread
//! reaps the child so repeated clicks do not accumulate zombies.

use std::process::Command;

/// One configured interaction.
pub(crate) enum Action {
    Shell(String),
    Reload,
    Bluetooth,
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

    match action {
        "reload_config" => Some(Action::Reload),
        "toggle_popup:bluetooth" => Some(Action::Bluetooth),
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
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => eprintln!("Hyprrust action failed: {error}"),
    }
}

/// Runs a command and returns its first non-empty output line.
pub(crate) fn capture(command: &str) -> Option<String> {
    if command.trim().is_empty() {
        return None;
    }

    let output = Command::new("sh").arg("-c").arg(command).output().ok()?;
    if !output.status.success() {
        return None;
    }

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// Sends a workspace navigation request through `hyprctl`.
pub(crate) fn dispatch_workspace(forward: bool) {
    let step = if forward { "+1" } else { "-1" };
    spawn_shell(&format!("hyprctl dispatch workspace e{step}"));
}
