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
            while let Ok(mut child) = receiver.recv() {
                let _ = child.wait();
            }
        });
        sender
    })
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

/// Runs a command and returns all non-empty output lines.
pub(crate) fn capture_lines(command: &str) -> Option<Vec<String>> {
    if command.trim().is_empty() {
        return None;
    }

    let output = Command::new("sh").arg("-c").arg(command).output().ok()?;
    if !output.status.success() {
        return None;
    }

    Some(
        String::from_utf8_lossy(&output.stdout)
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
