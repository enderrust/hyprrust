//! Minimal IPC: a Unix socket in `$XDG_RUNTIME_DIR` so a fresh
//! `hyprrust toggle-popup <name>` invocation can tell the running bar
//! to open/close a popup (for compositor keybinds). One short line
//! per connection: `toggle:<popup-name>`.

use std::{
    io::{Read, Write},
    os::fd::{AsRawFd, RawFd},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
};

/// Socket path: `$HYPRRUST_IPC_SOCK` override, else
/// `$XDG_RUNTIME_DIR/hyprrust.sock`. `None` disables IPC.
pub(crate) fn socket_path() -> Option<PathBuf> {
    socket_path_from(
        std::env::var_os("HYPRRUST_IPC_SOCK"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )
}

fn socket_path_from(
    override_path: Option<std::ffi::OsString>,
    runtime_dir: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(path) = override_path.filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    runtime_dir
        .filter(|p| !p.is_empty())
        .map(|dir| PathBuf::from(dir).join("hyprrust.sock"))
}

/// Listening socket owned by the runtime loop; polled alongside the
/// Wayland fd and drained whenever it becomes readable.
pub(crate) struct IpcServer {
    listener: UnixListener,
    path: PathBuf,
}

impl IpcServer {
    /// Binds the socket (removing a stale socket file first). A
    /// live owner is never unlinked: a second instance (test run,
    /// manual launch) must not steal the running bar's IPC socket
    /// and then delete it on exit, which would silently kill every
    /// `toggle-popup` keybind until the service restarts.
    pub(crate) fn bind() -> std::io::Result<Self> {
        let path = socket_path()
            .ok_or_else(|| std::io::Error::other("no IPC socket path (set XDG_RUNTIME_DIR)"))?;
        Self::bind_at(&path)
    }

    fn bind_at(path: &std::path::Path) -> std::io::Result<Self> {
        if path.exists() {
            match UnixStream::connect(path) {
                Ok(_) => {
                    return Err(std::io::Error::other(
                        "another hyprrust instance owns the IPC socket",
                    ));
                }
                Err(_) => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    pub(crate) fn fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// Accepts every pending connection and returns one command per
    /// connection (first line, trimmed, capped). Never blocks.
    pub(crate) fn poll_commands(&self) -> Vec<String> {
        let mut commands = Vec::new();
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 256];
                    if let Ok(n) = stream.read(&mut buf) {
                        let text = String::from_utf8_lossy(&buf[..n]);
                        if let Some(line) = text.lines().next() {
                            let line = line.trim();
                            if !line.is_empty() {
                                commands.push(line.to_string());
                            }
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        commands
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Client side (`hyprrust toggle-popup <name>`): connects and sends
/// one command line. Brief retry while the socket is missing or
/// refused: keybinds are live the instant the compositor starts,
/// a few seconds before this service binds its IPC socket at boot,
/// and a press in that window must not vanish silently.
pub(crate) fn send(command: &str) -> std::io::Result<()> {
    let path = socket_path()
        .ok_or_else(|| std::io::Error::other("no IPC socket path (set XDG_RUNTIME_DIR)"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match UnixStream::connect(&path) {
            Ok(mut stream) => {
                return stream.write_all(format!("{command}\n").as_bytes());
            }
            Err(e) => {
                if std::time::Instant::now() >= deadline {
                    return Err(e);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_prefers_override_then_runtime_dir() {
        assert_eq!(
            socket_path_from(Some(" /tmp/x.sock ".into()), Some("/run/user/1000".into())),
            Some(PathBuf::from(" /tmp/x.sock "))
        );
        assert_eq!(
            socket_path_from(None, Some("/run/user/1000".into())),
            Some(PathBuf::from("/run/user/1000/hyprrust.sock"))
        );
        assert_eq!(socket_path_from(None, None), None);
        assert_eq!(socket_path_from(Some("".into()), Some("".into())), None);
    }

    #[test]
    fn client_command_roundtrips_to_server() {
        let dir = std::env::temp_dir().join(format!("hyprrust-ipc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = IpcServer {
            listener,
            path: path.clone(),
        };
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.write_all(b"toggle:launcher\n").unwrap();
        let commands = server.poll_commands();
        assert_eq!(commands, vec!["toggle:launcher".to_string()]);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bind_refuses_live_owner_and_rebinds_after_stale() {
        let dir = std::env::temp_dir().join(format!("hyprrust-ipc-bind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("live.sock");
        let first = IpcServer::bind_at(&path).unwrap();
        // A second bind must not unlink the live owner's socket.
        assert!(IpcServer::bind_at(&path).is_err());
        assert!(path.exists());
        drop(first);
        // After the owner exits, bind works again.
        let second = IpcServer::bind_at(&path).unwrap();
        drop(second);
        // A stale non-socket file is replaced, not fatal.
        std::fs::write(&path, b"stale").unwrap();
        let third = IpcServer::bind_at(&path).unwrap();
        drop(third);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
