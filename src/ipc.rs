//! Minimal IPC: a Unix socket in `$XDG_RUNTIME_DIR` so a fresh
//! `hyprrust toggle-popup <name>` invocation can tell the running bar
//! to open/close a popup (for compositor keybinds). One short line
//! per connection: `toggle:<popup-name>`.

use std::{
    io::{Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
    },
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
    /// Accepted-but-incomplete connections, each nonblocking with its
    /// partial command buffer. Bounded; a client that connects and
    /// never sends cannot stall the UI loop or grow memory.
    pending: Vec<(UnixStream, Vec<u8>)>,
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
        // The runtime dir is already 0700, but the socket must not be
        // connectable by anyone else even if it moves: owner-only.
        if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)) {
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
            pending: Vec::new(),
        })
    }

    pub(crate) fn fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// Accepts pending connections and drains whatever they have
    /// already sent, returning one command per completed line (first
    /// line, trimmed, capped at 256 bytes). Never blocks: accepted
    /// streams are switched to nonblocking, so a client that connects
    /// and sends nothing cannot freeze the UI loop.
    pub(crate) fn poll_commands(&mut self) -> Vec<String> {
        const MAX_PENDING: usize = 16;
        const MAX_COMMAND: usize = 256;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if !peer_is_self(&stream) || stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    if self.pending.len() >= MAX_PENDING {
                        self.pending.remove(0);
                    }
                    self.pending.push((stream, Vec::new()));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        let mut commands = Vec::new();
        let mut index = 0;
        while index < self.pending.len() {
            let (stream, buffer) = &mut self.pending[index];
            let mut chunk = [0u8; 256];
            let mut finished = false;
            match stream.read(&mut chunk) {
                Ok(0) => finished = true,
                Ok(n) => {
                    buffer.extend_from_slice(&chunk[..n]);
                    if buffer.len() >= MAX_COMMAND {
                        finished = true;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => finished = true,
            }
            if buffer.contains(&b'\n') {
                finished = true;
            }
            if finished {
                let (_, buffer) = self.pending.remove(index);
                let text = String::from_utf8_lossy(&buffer);
                if let Some(line) = text.lines().next() {
                    let line = line.trim();
                    if !line.is_empty() {
                        commands.push(line.to_string());
                    }
                }
            } else {
                index += 1;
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

/// Whether the accepted connection comes from this user: local IPC
/// clients are untrusted, and state-changing commands must never run
/// for another uid even if the socket permissions were loosened.
fn peer_is_self(stream: &UnixStream) -> bool {
    #[repr(C)]
    struct PeerCred {
        pid: libc::pid_t,
        uid: libc::uid_t,
        gid: libc::gid_t,
    }
    let mut cred = PeerCred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<PeerCred>() as libc::socklen_t;
    // SAFETY: getsockopt fills a correctly sized, initialized struct
    // for SO_PEERCRED on a connected AF_UNIX socket.
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut PeerCred).cast(),
            &mut len,
        ) == 0
    };
    ok && cred.uid == unsafe { libc::geteuid() }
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
        let mut server = IpcServer {
            listener,
            path: path.clone(),
            pending: Vec::new(),
        };
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.write_all(b"toggle:launcher\n").unwrap();
        let commands = server.poll_commands();
        assert_eq!(commands, vec!["toggle:launcher".to_string()]);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn silent_and_partial_clients_never_block() {
        let dir = std::env::temp_dir().join(format!("hyprrust-ipc-slow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("slow.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut server = IpcServer {
            listener,
            path: path.clone(),
            pending: Vec::new(),
        };
        // Connected but silent: nothing returned, no blocking.
        let mut silent = UnixStream::connect(&path).unwrap();
        assert!(server.poll_commands().is_empty());
        // Half a command: still nothing until the newline arrives.
        let mut slow = UnixStream::connect(&path).unwrap();
        slow.write_all(b"toggle:").unwrap();
        assert!(server.poll_commands().is_empty());
        slow.write_all(b"launcher\n").unwrap();
        assert_eq!(server.poll_commands(), vec!["toggle:launcher".to_string()]);
        // A client that hangs up mid-line is discarded, not retried.
        silent.write_all(b"partial").unwrap();
        drop(silent);
        assert!(server.poll_commands().is_empty());
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bind_refuses_live_owner_and_rebinds_after_stale() {
        let dir = std::env::temp_dir().join(format!("hyprrust-ipc-bind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("live.sock");
        let first = IpcServer::bind_at(&path).unwrap();
        // Owner-only socket, even though it lives in a shared tmp dir.
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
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
