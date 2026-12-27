//! Hyprland IPC: workspace/window state via the event socket and
//! targeted JSON queries, kept apart from the sysfs/proc metrics in
//! `metrics.rs`.

use std::{
    io::{Read, Write},
    net::Shutdown,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    time::{Duration, Instant},
};

/// Workspace name and focused window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceInfo {
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) class: String,
    pub(crate) active_address: Option<String>,
    /// Workspaces that currently exist (occupied or active).
    pub(crate) occupied: Vec<String>,
    /// Workspaces that signalled urgency.
    pub(crate) urgent: Vec<String>,
    /// Active keymap submap (resize/move/etc.), if any.
    pub(crate) submap: Option<String>,
    /// Active keyboard layout name for the focused keyboard.
    pub(crate) layout: String,
    /// Active workspace name per monitor, for per-output bars.
    pub(crate) active_by_monitor: std::collections::HashMap<String, String>,
    /// Occupied workspace names per monitor, for per-output filtering.
    pub(crate) occupied_by_monitor: std::collections::HashMap<String, Vec<String>>,
    /// Monitors whose active workspace has a fullscreen window.
    pub(crate) fullscreen_by_monitor:
        std::collections::HashMap<String, std::collections::HashSet<String>>,
    /// Workspaces per monitor holding a maximized (`fullscreen == 1`)
    /// window; used to pause animated wallpapers when covered.
    /// (Hyprland 0.57.2: 1 = maximized, 2 = fullscreen.)
    pub(crate) maximized_by_monitor:
        std::collections::HashMap<String, std::collections::HashSet<String>>,
    /// Workspaces per monitor holding a pseudo-fullscreen client: a
    /// floating window covering (nearly) the whole output, or a
    /// window latched from an earlier fullscreen/covering state
    /// (see `cover_latch`). Games that fake fullscreen with a
    /// borderless floating window report `fullscreen == 0`, so the
    /// fullscreen map alone misses them.
    pub(crate) covering_by_monitor:
        std::collections::HashMap<String, std::collections::HashSet<String>>,
    /// Monitor -> window address latched as covering-fullscreen.
    /// Set on true fullscreen or floating full-output cover; kept
    /// while that window stays floating and loosely covering, so
    /// mode-switch wobbles do not bring the bar back. Cleared when
    /// the window tiles, shrinks well below full output, or closes.
    /// Hyprland path only (MinRust replies carry no geometry).
    pub(crate) cover_latch: std::collections::HashMap<String, String>,
}

/// Compositor backend behind the monitor. Hyprland wins when present;
/// MinRustWM is selected only otherwise (see `detect_backend`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Backend {
    #[default]
    Hypr,
    MinRust,
}

/// Follows the compositor event socket from the main loop.
///
/// The socket is non-blocking and polled with the Wayland and D-Bus fds, so no
/// worker thread is needed. When the socket is unavailable, the periodic tick
/// falls back to the previous polled query.
pub(crate) struct WorkspaceMonitor {
    backend: Backend,
    /// Last successful MinRust state query (or last throttled attempt).
    last_query: Option<Instant>,
    /// Submap tracked from MinRust `submap-enter`/`submap-exit` events;
    /// state queries carry no submap field.
    minrust_submap: Option<String>,
    info: WorkspaceInfo,
    stream: Option<UnixStream>,
    buffer: Vec<u8>,
    /// Start of unread lines inside `buffer`; consumed bytes are compacted in
    /// batches instead of drained per event.
    start: usize,
    next_retry: Instant,
    /// Current connect-retry backoff, doubling up to 30s on repeated
    /// failure (the status-query fallback is expensive per attempt).
    retry_backoff: Duration,
    /// A rename carries the new name only, so ask Hyprland for the full map.
    resync: bool,
}

impl WorkspaceMonitor {
    pub(crate) fn start() -> Self {
        let mut monitor = Self {
            backend: detect_backend(),
            last_query: None,
            minrust_submap: None,
            info: WorkspaceInfo::default(),
            stream: None,
            buffer: Vec::new(),
            start: 0,
            next_retry: Instant::now(),
            retry_backoff: Duration::from_millis(500),
            resync: false,
        };
        if monitor.backend == Backend::MinRust {
            if monitor.connect_minrust().is_none()
                && monitor.stream.is_none()
                && let Some(info) = monitor.minrust_status_current()
            {
                monitor.info = info;
            }
        } else if monitor.connect().is_none() && monitor.stream.is_none() {
            monitor.info = workspace_status(&std::collections::HashMap::new());
        }
        monitor
    }

    pub(crate) fn snapshot(&self) -> WorkspaceInfo {
        self.info.clone()
    }

    pub(crate) fn fd(&self) -> Option<RawFd> {
        self.stream.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Reads pending events. Returns a new snapshot only when it changed.
    pub(crate) fn pump(&mut self) -> Option<WorkspaceInfo> {
        let mut dead = false;
        if let Some(stream) = self.stream.as_mut() {
            let mut chunk = [0u8; 4096];
            for _ in 0..64 {
                match stream.read(&mut chunk) {
                    Ok(0) => {
                        dead = true;
                        break;
                    }
                    Ok(count) => self.buffer.extend_from_slice(&chunk[..count]),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        dead = true;
                        break;
                    }
                }
            }
        }
        if dead {
            self.disconnect();
        }

        let mut changed = false;
        while let Some(offset) = self.buffer[self.start..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let end = self.start + offset;
            let line = String::from_utf8_lossy(&self.buffer[self.start..end]).into_owned();
            self.start = end + 1;
            changed |= if self.backend == Backend::MinRust {
                self.apply_minrust_event(&line)
            } else {
                self.apply_event(&line)
            };
        }
        if self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        } else if self.start >= 64 * 1024 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }

        // A rename only tells us the new name. Rebuild the workspace list from
        // Hyprland so the old name disappears instead of lingering as stale.
        // MinRust events carry no payload enough to patch state, so any
        // event line reruns the state queries instead.
        if std::mem::take(&mut self.resync) {
            let next = if self.backend == Backend::MinRust {
                self.minrust_status_current()
            } else {
                Some(workspace_status(&self.info.cover_latch))
            };
            if let Some(next) = next
                && next != self.info
            {
                self.info = next;
                changed = true;
            }
        }

        if self.buffer.len() - self.start > 64 * 1024 {
            // A single line this long is not a Hyprland event.
            self.disconnect();
        }

        changed.then(|| self.info.clone())
    }

    /// Reconnects or polls when there is no event socket.
    pub(crate) fn tick(&mut self) -> Option<WorkspaceInfo> {
        if self.backend == Backend::MinRust {
            return self.tick_minrust();
        }
        if self.stream.is_some() {
            return None;
        }
        if Instant::now() < self.next_retry {
            return None;
        }
        if let Some(info) = self.connect() {
            return Some(info);
        }
        if self.stream.is_some() {
            // Connected but nothing changed; connect() already
            // recorded any failure, so do not penalize again.
            return None;
        }
        let next = workspace_status(&self.info.cover_latch);
        if next == self.info {
            None
        } else {
            self.info = next;
            Some(self.info.clone())
        }
    }

    /// MinRust tick: (re)subscribe when disconnected, query-poll as the
    /// connect fallback, and refresh a stale (>5s) successful query.
    fn tick_minrust(&mut self) -> Option<WorkspaceInfo> {
        if self.stream.is_none() {
            if Instant::now() < self.next_retry {
                return None;
            }
            if let Some(info) = self.connect_minrust() {
                return Some(info);
            }
            if self.stream.is_some() {
                return None;
            }
            return self.refresh_minrust();
        }
        let stale = self
            .last_query
            .is_none_or(|queried| queried.elapsed() > Duration::from_secs(5));
        if !stale {
            return None;
        }
        let info = self.refresh_minrust();
        if info.is_none()
            && self
                .last_query
                .is_none_or(|queried| queried.elapsed() > Duration::from_secs(5))
        {
            // Failed attempt: throttle the next refresh to the same 5s
            // cadence instead of re-querying on every tick.
            self.last_query = Some(Instant::now());
        }
        info
    }

    /// One MinRust state query round; returns the snapshot when changed.
    fn refresh_minrust(&mut self) -> Option<WorkspaceInfo> {
        let next = self.minrust_status_current()?;
        if next == self.info {
            None
        } else {
            self.info = next;
            Some(self.info.clone())
        }
    }

    fn minrust_status_current(&mut self) -> Option<WorkspaceInfo> {
        let info = minrust_workspace_status(self.minrust_submap.clone())?;
        self.last_query = Some(Instant::now());
        Some(info)
    }

    /// Subscribes to the MinRust event stream, then resyncs state.
    fn connect_minrust(&mut self) -> Option<WorkspaceInfo> {
        let mut stream = match UnixStream::connect(minrust_socket_path()) {
            Ok(stream) => stream,
            Err(_) => {
                self.note_connect_failure();
                return None;
            }
        };
        if stream.write_all(b"subscribe\n").is_err() || stream.set_nonblocking(true).is_err() {
            self.note_connect_failure();
            return None;
        }
        self.retry_backoff = Duration::from_millis(500);
        self.stream = Some(stream);
        self.buffer.clear();
        self.start = 0;
        let next = self.minrust_status_current()?;
        let changed = next != self.info;
        self.info = next;
        changed.then(|| self.info.clone())
    }

    /// MinRust event lines are bare notifications (plus the leading
    /// `subscribed` greeting): track the submap, then let the pump's
    /// resync rerun the state queries.
    fn apply_minrust_event(&mut self, line: &str) -> bool {
        if line.is_empty() || line == "subscribed" {
            return false;
        }
        if let Some(rest) = line.strip_prefix("submap-enter ") {
            let name = clean_label(rest.trim());
            self.minrust_submap = (!name.is_empty()).then_some(name);
        } else if line == "submap-exit" {
            self.minrust_submap = None;
        }
        let changed = self.info.submap != self.minrust_submap;
        self.info.submap = self.minrust_submap.clone();
        self.resync = true;
        changed
    }

    fn note_connect_failure(&mut self) {
        self.next_retry = Instant::now() + self.retry_backoff;
        self.retry_backoff = (self.retry_backoff * 2).min(Duration::from_secs(30));
    }

    fn connect(&mut self) -> Option<WorkspaceInfo> {
        let Some(path) = hypr_socket(".socket2.sock") else {
            self.note_connect_failure();
            return None;
        };
        let Ok(stream) = UnixStream::connect(path) else {
            self.note_connect_failure();
            return None;
        };
        if stream.set_nonblocking(true).is_err() {
            self.note_connect_failure();
            return None;
        }
        self.retry_backoff = Duration::from_millis(500);
        self.stream = Some(stream);
        self.buffer.clear();
        self.start = 0;
        // Events between the previous socket and this one are lost, so resync.
        let next = workspace_status(&self.info.cover_latch);
        let changed = next != self.info;
        self.info = next;
        changed.then(|| self.info.clone())
    }

    fn disconnect(&mut self) {
        self.stream = None;
        self.buffer.clear();
        self.start = 0;
        self.note_connect_failure();
    }

    /// Applies one Hyprland event line and reports whether the label changed.
    fn apply_event(&mut self, line: &str) -> bool {
        if let Some(rest) = line.strip_prefix("workspacev2>>") {
            let Some((_, name)) = rest.split_once(',') else {
                return false;
            };
            let name = clean_label(name);
            if name.is_empty() {
                return false;
            }
            let mut changed = false;
            if name != self.info.name {
                self.info.name = name.clone();
                changed = true;
            }
            if !self.info.occupied.iter().any(|entry| entry == &name) {
                self.info.occupied.push(name.clone());
                changed = true;
            }
            self.info.urgent.retain(|entry| entry != &name);
            // focusedmon does not fire on same-monitor switches, so the
            // per-monitor active map (and fullscreen map) would go stale;
            // rebuild both from a status query on every switch.
            self.resync = true;
            return changed;
        }

        if let Some(rest) = line.strip_prefix("createworkspacev2>>") {
            let Some((_, name)) = rest.split_once(',') else {
                return false;
            };
            let name = clean_label(name);
            // The monitor is not in the event; resync the per-monitor map.
            self.resync = true;
            if name.is_empty() || self.info.occupied.iter().any(|entry| entry == &name) {
                return false;
            }
            self.info.occupied.push(name);
            return true;
        }

        if let Some(rest) = line.strip_prefix("focusedmon>>") {
            let Some((monitor, name)) = rest.split_once(',') else {
                return false;
            };
            let (monitor, name) = (clean_label(monitor.trim()), clean_label(name.trim()));
            if monitor.is_empty() || name.is_empty() {
                return false;
            }
            let changed = self.info.active_by_monitor.get(&monitor) != Some(&name);
            self.info.active_by_monitor.insert(monitor, name.clone());
            // The focused workspace is also the global active one.
            let name_changed = self.info.name != name;
            self.info.name = name;
            return changed || name_changed;
        }

        if line.starts_with("monitoradded>>") || line.starts_with("monitorremoved>>") {
            self.resync = true;
            return false;
        }

        if line.starts_with("fullscreen>>") {
            // Which monitor/workspace it affects needs a status query.
            self.resync = true;
            return false;
        }

        // Window lifecycle events can silently stale the fullscreen
        // maps (fullscreen window closed without untoggling, moved
        // within/across workspaces or monitors, pinned, or shown
        // via a special workspace): resync on each. The pump
        // coalesces these into one query per batch.
        if line.starts_with("openwindow>>")
            || line.starts_with("closewindow>>")
            || line.starts_with("moveworkspacev2>>")
            || line.starts_with("movewindowv2>>")
            || line.starts_with("movewindow>>")
            || line.starts_with("specialworkspacev2>>")
            || line.starts_with("specialworkspace>>")
            || line.starts_with("pin>>")
        {
            self.resync = true;
            return false;
        }

        if let Some(rest) = line.strip_prefix("destroyworkspacev2>>") {
            let Some((_, name)) = rest.split_once(',') else {
                return false;
            };
            let name = clean_label(name);
            let before = self.info.occupied.len();
            self.info.occupied.retain(|entry| entry != &name);
            self.info.urgent.retain(|entry| entry != &name);
            for list in self.info.occupied_by_monitor.values_mut() {
                list.retain(|entry| entry != &name);
            }
            self.info
                .active_by_monitor
                .retain(|_, active| active != &name);
            return self.info.occupied.len() != before;
        }

        if line.starts_with("renameworkspacev2>>") || line.starts_with("renameworkspace>>") {
            // The old name is not in the event; resync on the next pump.
            self.resync = true;
            return false;
        }

        if let Some(rest) = line.strip_prefix("activewindow>>") {
            let (class, title) = rest.split_once(',').unwrap_or((rest, ""));
            let class = clean_label(class);
            let title = clean_label(title);
            let title = if title.is_empty() {
                class.clone()
            } else {
                title
            };
            let address_changed = self.info.active_address.take().is_some();
            if class == self.info.class && title == self.info.title && !address_changed {
                return false;
            }
            self.info.class = class;
            self.info.title = title;
            return true;
        }

        if let Some(address) = line.strip_prefix("activewindowv2>>") {
            let address = (!address.is_empty()).then(|| address.to_string());
            if self.info.active_address == address {
                return false;
            }
            self.info.active_address = address;
            return true;
        }

        if let Some(address) = line.strip_prefix("urgent>>") {
            // The event carries a window address, not a workspace name, so
            // resolve it through one clients query (rare, and read-capped).
            let Some(json) = hypr_json("j/clients") else {
                return false;
            };
            let names = clients_workspaces(&json, address.trim());
            let mut changed = false;
            for name in names {
                if !self.info.urgent.contains(&name) {
                    self.info.urgent.push(name);
                    changed = true;
                }
            }
            return changed;
        }

        if let Some(rest) = line.strip_prefix("windowtitlev2>>") {
            let Some((address, title)) = rest.split_once(',') else {
                return false;
            };
            if self.info.active_address.as_deref() != Some(address) {
                return false;
            }
            let title = clean_label(title);
            let title = if title.is_empty() && !self.info.class.is_empty() {
                self.info.class.clone()
            } else {
                title
            };
            if title == self.info.title {
                return false;
            }
            self.info.title = title;
            return true;
        }

        // `windowtitle>>` contains the window address, not its title.
        if line.starts_with("windowtitle>>") {
            return false;
        }

        if let Some(rest) = line.strip_prefix("submap>>") {
            let name = clean_label(rest.trim());
            let next = (!name.is_empty()).then_some(name);
            let changed = self.info.submap != next;
            self.info.submap = next;
            return changed;
        }

        // `activelayout>>keyboard,layout` and `activelayoutv2>>addr,layout`.
        for prefix in ["activelayoutv2>>", "activelayout>>"] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let Some((_, layout)) = rest.split_once(',') else {
                    return false;
                };
                let layout = clean_label(layout.trim());
                let changed = self.info.layout != layout;
                self.info.layout = layout;
                return changed;
            }
        }

        false
    }
}

/// Opens one of Hyprland's runtime sockets. Returns `None` outside Hyprland.
fn hypr_socket(name: &str) -> Option<PathBuf> {
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok()?;
    Some(
        PathBuf::from(runtime)
            .join("hypr")
            .join(signature)
            .join(name),
    )
}

/// Hyprland is present when its instance signature is set or its event
/// socket file exists.
pub(crate) fn hypr_present() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|value| !value.is_empty())
        || hypr_socket(".socket2.sock").is_some_and(|path| path.exists())
}

/// `$XDG_RUNTIME_DIR/minrustwm.sock`, fallback `/tmp/minrustwm-$USER.sock`
/// (mirrors MinRustWM `ipc::socket_path()`).
pub(crate) fn minrust_socket_path() -> PathBuf {
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR")
        && !runtime.is_empty()
    {
        return PathBuf::from(runtime).join("minrustwm.sock");
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    PathBuf::from(format!("/tmp/minrustwm-{user}.sock"))
}

/// MinRustWM would be selected: its socket exists and Hyprland is absent
/// (Hyprland wins ties, matching `detect_backend`).
pub(crate) fn minrust_active() -> bool {
    !hypr_present() && minrust_socket_path().exists()
}

fn detect_backend() -> Backend {
    if hypr_present() {
        Backend::Hypr
    } else if minrust_socket_path().exists() {
        Backend::MinRust
    } else {
        Backend::Hypr
    }
}

/// One short IPC round-trip: connect, send `payload`, read the reply
/// (250 ms timeout, 64 KiB cap). Shared by the Hyprland and MinRust
/// query paths so timeout/cap policy lives in exactly one place.
fn socket_query(socket_path: &std::path::Path, payload: &[u8]) -> Option<String> {
    let mut stream = UnixStream::connect(socket_path).ok()?;
    // Keep a stalled compositor from freezing the bar's event loop.
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok()?;
    stream.write_all(payload).ok()?;
    stream.shutdown(Shutdown::Write).ok()?;
    let mut response = String::new();
    // Cap the read: a stalled or bogus peer must not grow memory without bound.
    stream.take(64 * 1024).read_to_string(&mut response).ok()?;
    Some(response)
}

/// One MinRust query on a short connection: sends `query <query>\n` and
/// returns the reply without its trailing newline. `err:` replies and
/// transport failures are `None`.
fn minrust_query(socket_path: &std::path::Path, query: &str) -> Option<String> {
    let response = socket_query(socket_path, format!("query {query}\n").as_bytes())?;
    let response = response.trim_end_matches(['\n', '\r']);
    (!response.starts_with("err:")).then(|| response.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MinRustWindow {
    focused: bool,
    id: String,
    ws: String,
    app: String,
    title: String,
    floating: bool,
    fullscreen: bool,
    covering: bool,
    output: usize,
    pinned: bool,
}

/// Parses one `query windows` line:
/// `{*}{id} ws={} app={} title={} float={} key=value ...`. The title is
/// free text, so the fields are read from the last ` float=` on; unknown
/// keys are skipped, so MinRustWM can add more.
fn parse_minrust_window_line(line: &str) -> Option<MinRustWindow> {
    let (focused, rest) = match line.strip_prefix('*') {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let (id, rest) = rest.split_once(' ')?;
    let rest = rest.strip_prefix("ws=")?;
    let (ws, rest) = rest.split_once(" app=")?;
    let (app, rest) = rest.split_once(" title=")?;
    let (title, fields) = rest.rsplit_once(" float=").unwrap_or((rest, ""));

    let mut tokens = fields.split_whitespace();
    let floating = tokens.next() == Some("true");
    let mut fullscreen = false;
    let mut covering = false;
    let mut output = 0usize;
    let mut pinned = false;
    for (key, value) in tokens.filter_map(|token| token.split_once('=')) {
        match key {
            "fullscreen" => fullscreen = value == "true",
            "covering" => covering = value == "true",
            "output" => output = value.parse().unwrap_or(0),
            "pinned" => pinned = value == "true",
            _ => {}
        }
    }

    Some(MinRustWindow {
        focused,
        id: clean_label(id),
        ws: clean_label(ws),
        app: clean_label(app),
        title: clean_label(title),
        floating,
        fullscreen,
        covering,
        output,
        pinned,
    })
}

fn parse_minrust_windows(text: &str) -> Vec<MinRustWindow> {
    text.lines().filter_map(parse_minrust_window_line).collect()
}

/// Parses one `query workspaces` line:
/// `{name}{*} windows={n} output={idx} layout={kind}` (the output/
/// layout suffixes are absent on older replies). The name may
/// contain spaces (and the ` windows=` marker is cut from the right).
/// Returns (name, window count, output index).
fn parse_minrust_workspace_line(line: &str) -> Option<(String, usize, usize)> {
    let (prefix, tail) = line.rsplit_once(" windows=")?;
    let mut fields = tail.split_whitespace();
    let count: usize = fields.next()?.parse().ok()?;
    let mut output = 0usize;
    for token in fields {
        if let Some(v) = token.strip_prefix("output=") {
            output = v.parse().unwrap_or(0);
        }
    }
    let name = clean_label(prefix.strip_suffix('*').unwrap_or(prefix));
    (!name.is_empty()).then_some((name, count, output))
}

/// Builds a snapshot from MinRust query replies; `None` when every
/// query failed. Per-output maps are keyed by decimal output index
/// (from the replies' `output=` fields and the per-output active
/// queries); `expand_global_monitors` translates them to output
/// names (and fans out a legacy `""` global bucket if present).
fn minrust_info_from_replies(
    active: Option<&str>,
    workspaces: Option<&str>,
    windows: Option<&str>,
    keyboard_layout: Option<&str>,
    active_by_index: &std::collections::HashMap<usize, String>,
    submap: Option<String>,
) -> Option<WorkspaceInfo> {
    if active.is_none() && workspaces.is_none() && windows.is_none() {
        return None;
    }
    let windows: Vec<MinRustWindow> = windows.map(parse_minrust_windows).unwrap_or_default();
    let focused = windows.iter().find(|window| window.focused);

    let name = active
        .and_then(|reply| reply.lines().next())
        .map(clean_label)
        .filter(|name| !name.is_empty())
        .or_else(|| focused.map(|window| window.ws.clone()))
        .unwrap_or_else(|| "?".to_string());

    let mut occupied: Vec<String> = Vec::new();
    let mut occupied_by_monitor: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    if let Some(text) = workspaces {
        for (ws_name, count, output) in text.lines().filter_map(parse_minrust_workspace_line) {
            if count > 0 {
                occupied.push(ws_name.clone());
                occupied_by_monitor
                    .entry(output.to_string())
                    .or_default()
                    .push(ws_name);
            }
        }
    }

    let class = focused.map(|window| window.app.clone()).unwrap_or_default();
    let title = focused
        .map(|window| window.title.clone())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| class.clone());
    let active_address =
        focused.and_then(|window| (!window.id.is_empty()).then(|| window.id.clone()));

    let mut fullscreen_by_monitor: std::collections::HashMap<
        String,
        std::collections::HashSet<String>,
    > = std::collections::HashMap::new();
    for window in windows.iter().filter(|w| w.fullscreen) {
        fullscreen_by_monitor
            .entry(window.output.to_string())
            .or_default()
            .insert(window.ws.clone());
    }
    let mut covering_by_monitor: std::collections::HashMap<
        String,
        std::collections::HashSet<String>,
    > = std::collections::HashMap::new();
    for window in windows.iter().filter(|w| w.covering) {
        covering_by_monitor
            .entry(window.output.to_string())
            .or_default()
            .insert(window.ws.clone());
    }
    let active_by_monitor: std::collections::HashMap<String, String> = active_by_index
        .iter()
        .map(|(idx, ws)| (idx.to_string(), ws.clone()))
        .collect();

    let layout = keyboard_layout
        .and_then(|reply| reply.lines().next())
        .map(clean_label)
        .filter(|layout| !layout.is_empty() && layout != "none")
        .unwrap_or_default();

    Some(WorkspaceInfo {
        name,
        title,
        class,
        active_address,
        occupied,
        urgent: Vec::new(),
        submap,
        layout,
        active_by_monitor,
        occupied_by_monitor,
        fullscreen_by_monitor,
        maximized_by_monitor: std::collections::HashMap::new(),
        covering_by_monitor,
        cover_latch: std::collections::HashMap::new(),
    })
}

fn minrust_workspace_status(submap: Option<String>) -> Option<WorkspaceInfo> {
    let path = minrust_socket_path();
    let active = minrust_query(&path, "active-workspace");
    let workspaces = minrust_query(&path, "workspaces");
    let windows = minrust_query(&path, "windows");
    let keyboard_layout = minrust_query(&path, "keyboard-layout");
    // Derive the output count from the replies, then ask for each
    // output's active workspace by index.
    let mut count = 1usize;
    if let Some(text) = &windows {
        for window in parse_minrust_windows(text) {
            count = count.max(window.output + 1);
        }
    }
    if let Some(text) = &workspaces {
        for line in text.lines() {
            if let Some((_, _, output)) = parse_minrust_workspace_line(line) {
                count = count.max(output + 1);
            }
        }
    }
    let mut active_by_index: std::collections::HashMap<usize, String> =
        std::collections::HashMap::new();
    for idx in 0..count {
        if let Some(reply) = minrust_query(&path, &format!("active-workspace {idx}"))
            && let Some(name) = reply.lines().next().map(clean_label)
            && !name.is_empty()
            && name != "none"
        {
            active_by_index.insert(idx, name);
        }
    }
    minrust_info_from_replies(
        active.as_deref(),
        workspaces.as_deref(),
        windows.as_deref(),
        keyboard_layout.as_deref(),
        &active_by_index,
        submap,
    )
}

/// Translates decimal output-index keys in the per-monitor maps
/// to output names (by position in `outputs`, matching the
/// compositor's output order), and fans a legacy global (`""`-keyed)
/// fullscreen entry out to every output. No-op without either.
pub(crate) fn expand_global_monitors(info: &mut WorkspaceInfo, outputs: &[String]) {
    if outputs.is_empty() {
        return;
    }
    fn translate<T>(map: &mut std::collections::HashMap<String, T>, outputs: &[String]) {
        let keys: Vec<String> = map
            .keys()
            .filter(|k| k.parse::<usize>().is_ok())
            .cloned()
            .collect();
        for key in keys {
            if let Some(value) = map.remove(&key)
                && let Some(name) = key.parse::<usize>().ok().and_then(|i| outputs.get(i))
            {
                map.insert(name.clone(), value);
            }
        }
    }
    translate(&mut info.active_by_monitor, outputs);
    translate(&mut info.fullscreen_by_monitor, outputs);
    translate(&mut info.covering_by_monitor, outputs);
    translate(&mut info.occupied_by_monitor, outputs);
    if let Some(global) = info.fullscreen_by_monitor.remove("") {
        for output in outputs {
            if !info.name.is_empty() && !info.active_by_monitor.contains_key(output) {
                info.active_by_monitor
                    .insert(output.clone(), info.name.clone());
            }
            info.fullscreen_by_monitor
                .entry(output.clone())
                .or_insert_with(|| global.clone());
        }
    }
}

/// One MinRust query on the default socket path (for the wallpaper
/// overlap-switch layer poll).
pub(crate) fn query_minrust(query: &str) -> Option<String> {
    minrust_query(&minrust_socket_path(), query)
}

/// Reads one JSON command from the Hyprland IPC socket.
///
/// Hyprland exposes `.socket.sock` at
/// `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/`. A fresh connection is
/// used per query because the socket has no response delimiter. This avoids
/// spawning `hyprctl` every second. Returns `None` outside Hyprland.
fn hypr_json(query: &str) -> Option<String> {
    socket_query(&hypr_socket(".socket.sock")?, query.as_bytes())
}

/// Extracts one string value from a Hyprland JSON response.
///
/// This is a targeted lookup, not a general JSON parser: it finds
/// `"key": "` and reads until the next unescaped quote. That is enough for
/// `name`, `title`, and `class`, and avoids a JSON dependency.
fn json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\": \"");
    let start = json.find(&needle)? + needle.len();
    let bytes = json.as_bytes();
    let mut index = start;

    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return json.get(start..index).map(unescape_json),
            _ => index += 1,
        }
    }

    None
}

/// Extracts every string value for one key from a Hyprland JSON array.
fn json_strings(json: &str, key: &str) -> Vec<String> {
    let needle = format!("\"{key}\": \"");
    let mut values = Vec::new();
    let mut rest = json;

    while let Some(open) = rest.find(&needle) {
        let start = open + needle.len();
        let after = &rest[start..];
        let bytes = after.as_bytes();
        let mut index = 0;
        let mut end = None;
        while index < bytes.len() {
            match bytes[index] {
                b'\\' => index += 2,
                b'"' => {
                    end = Some(index);
                    break;
                }
                _ => index += 1,
            }
        }
        let Some(end) = end else { break };
        values.push(unescape_json(&after[..end]));
        rest = &after[end..];
    }

    values
}

/// Unescapes the JSON string escapes that can appear in a window title.
fn unescape_json(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();

    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }

        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('u') => {
                let Some(code) = read_hex4(&mut chars) else {
                    out.push('\u{fffd}');
                    continue;
                };

                let mut combined = code;
                if (0xD800..=0xDBFF).contains(&code) {
                    let mut lookahead = chars.clone();
                    if lookahead.next() == Some('\\')
                        && lookahead.next() == Some('u')
                        && let Some(low) = read_hex4(&mut lookahead)
                        && (0xDC00..=0xDFFF).contains(&low)
                    {
                        chars = lookahead;
                        combined = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                    }
                }

                out.push(char::from_u32(combined).unwrap_or('\u{fffd}'));
            }
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }

    out
}

fn read_hex4(chars: &mut std::str::Chars<'_>) -> Option<u32> {
    let mut code = 0;
    for _ in 0..4 {
        code = code * 16 + chars.next()?.to_digit(16)?;
    }
    Some(code)
}

/// Reads the workspace name and focused-window title/class.
///
/// Outside Hyprland the workspace is `?` and the window fields stay empty. A
/// missing title falls back to the class so a single label still reads well.
pub(crate) fn workspace_status(
    prev_cover_latch: &std::collections::HashMap<String, String>,
) -> WorkspaceInfo {
    let name = hypr_json("j/activeworkspace")
        .and_then(|json| json_string(&json, "name"))
        .unwrap_or_else(|| "?".to_string());

    let (title, class, active_address) = hypr_json("j/activewindow")
        .map(|json| {
            (
                json_string(&json, "title").unwrap_or_default(),
                json_string(&json, "class").unwrap_or_default(),
                json_string(&json, "address"),
            )
        })
        .unwrap_or_default();

    let class = clean_label(&class);
    let title = {
        let title = clean_label(&title);
        if title.is_empty() {
            class.clone()
        } else {
            title
        }
    };

    let workspaces_json = hypr_json("j/workspaces");
    let mut occupied: Vec<String> = workspaces_json
        .as_deref()
        .map(|json| {
            json_strings(json, "name")
                .into_iter()
                .map(|name| clean_label(&name))
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if !occupied.iter().any(|entry| entry == &name) {
        occupied.push(name.clone());
    }

    // First keyboard's active keymap; targeted scrape like the urgent list.
    let layout = hypr_json("j/devices")
        .and_then(|json| json_string(&json, "active_keymap"))
        .unwrap_or_default();

    let clients_json = hypr_json("j/clients");
    let monitors_json = hypr_json("j/monitors");
    let active_by_monitor: std::collections::HashMap<String, String> = monitors_json
        .as_deref()
        .map(monitor_actives)
        .unwrap_or_default();
    let monitor_names: std::collections::HashMap<i64, String> = monitors_json
        .as_deref()
        .map(monitor_names_by_id)
        .unwrap_or_default();

    let (fullscreen_by_monitor, maximized_by_monitor) = clients_json
        .as_deref()
        .map(|json| fullscreen_maximized_by_monitor(json, &monitor_names))
        .unwrap_or_default();
    let monitor_dims = monitors_json
        .as_deref()
        .map(monitor_dims_by_id)
        .unwrap_or_default();
    let (covering_by_monitor, cover_latch) = clients_json
        .as_deref()
        .map(|json| cover_state(json, &monitor_names, &monitor_dims, prev_cover_latch))
        .unwrap_or_default();

    WorkspaceInfo {
        name,
        title,
        class,
        active_address,
        occupied,
        urgent: clients_json
            .as_deref()
            .map(urgent_workspaces)
            .unwrap_or_default(),
        submap: None,
        layout,
        fullscreen_by_monitor,
        maximized_by_monitor,
        covering_by_monitor,
        cover_latch,
        active_by_monitor,
        occupied_by_monitor: workspaces_json
            .as_deref()
            .map(occupied_by_monitor)
            .unwrap_or_default(),
    }
}

/// Monitor id → name from `j/monitors` (clients report the integer id).
fn monitor_names_by_id(json: &str) -> std::collections::HashMap<i64, String> {
    let mut out = std::collections::HashMap::new();
    for segment in json_objects(json) {
        if let (Some(id), Some(name)) = (json_int(segment, "id"), json_string(segment, "name")) {
            out.insert(id, clean_label(&name));
        }
    }
    out
}

/// (Monitor -> workspaces holding a true-fullscreen client,
/// monitor -> workspaces holding a maximized client). Hyprland
/// 0.57.2 serializes 1 = maximized, 2 = fullscreen (3 = both bits
/// on older versions, counts as fullscreen). Callers check
/// membership of the monitor's ACTIVE workspace, so switching
/// away unhides without needing a resync of these maps, and a
/// fullscreen client on an inactive workspace cannot mask one on
/// the active workspace. Maximized alone never hides the bar, but
/// a maximized window on every output means the animated
/// wallpaper is fully covered and can be paused.
fn fullscreen_maximized_by_monitor(
    clients_json: &str,
    monitor_names: &std::collections::HashMap<i64, String>,
) -> (
    std::collections::HashMap<String, std::collections::HashSet<String>>,
    std::collections::HashMap<String, std::collections::HashSet<String>>,
) {
    type ByMonitor = std::collections::HashMap<String, std::collections::HashSet<String>>;
    let mut full: ByMonitor = std::collections::HashMap::new();
    let mut maximized: ByMonitor = std::collections::HashMap::new();
    for segment in json_objects(clients_json) {
        let target = match json_int(segment, "fullscreen").unwrap_or(0) {
            2 | 3 => &mut full,
            1 => &mut maximized,
            _ => continue,
        };
        let Some(monitor) =
            json_int(segment, "monitor").and_then(|id| monitor_names.get(&id).cloned())
        else {
            continue;
        };
        let Some(pos) = segment.find("\"workspace\"") else {
            continue;
        };
        let Some(workspace) = json_string(&segment[pos..], "name") else {
            continue;
        };
        target
            .entry(monitor)
            .or_default()
            .insert(clean_label(&workspace));
    }
    (full, maximized)
}

/// Monitor id -> (width, height) from `j/monitors`.
fn monitor_dims_by_id(json: &str) -> std::collections::HashMap<i64, (i64, i64)> {
    let mut out = std::collections::HashMap::new();
    for segment in json_objects(json) {
        if let (Some(id), Some(w), Some(h)) = (
            json_int(segment, "id"),
            json_int(segment, "width"),
            json_int(segment, "height"),
        ) {
            out.insert(id, (w, h));
        }
    }
    out
}

/// True when rect (`at` + `size`) covers the output, allowing `tol`
/// px of slack on every edge (games overshoot by a few px, e.g.
/// `at` -6,-6 at exactly output size).
fn covers_output(at: (i64, i64), size: (i64, i64), dims: (i64, i64), tol: i64) -> bool {
    let (x, y) = at;
    let (w, h) = size;
    let (mw, mh) = dims;
    w > 0 && h > 0 && x <= tol && y <= tol && x + w >= mw - tol && y + h >= mh - tol
}

/// (Covering workspaces per monitor, next cover latch) from the
/// client list. A client SETS its monitor's latch when it is truly
/// fullscreen or floating while covering (nearly) the whole output
/// — games that fake fullscreen with a borderless floating window
/// report `fullscreen == 0`, so the fullscreen flag alone misses
/// them. A latched window KEEPS the latch (and stays covering)
/// while it remains floating and loosely covering, so the brief
/// flag/geometry wobbles of a mode switch do not bring the bar
/// back; it clears on tiling (`floating == false`, not fullscreen),
/// shrinking well below full output, or closing.
fn cover_state(
    clients_json: &str,
    monitor_names: &std::collections::HashMap<i64, String>,
    monitor_dims: &std::collections::HashMap<i64, (i64, i64)>,
    prev_latch: &std::collections::HashMap<String, String>,
) -> (
    std::collections::HashMap<String, std::collections::HashSet<String>>,
    std::collections::HashMap<String, String>,
) {
    type ByMonitor = std::collections::HashMap<String, std::collections::HashSet<String>>;
    let mut covering: ByMonitor = std::collections::HashMap::new();
    let mut latch: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for segment in json_objects(clients_json) {
        let Some(monitor_id) = json_int(segment, "monitor") else {
            continue;
        };
        let Some(monitor) = monitor_names.get(&monitor_id).cloned() else {
            continue;
        };
        let Some(dims) = monitor_dims.get(&monitor_id).copied() else {
            continue;
        };
        if dims.0 <= 0 || dims.1 <= 0 {
            continue;
        }
        let Some(pos) = segment.find("\"workspace\"") else {
            continue;
        };
        let Some(workspace) = json_string(&segment[pos..], "name") else {
            continue;
        };
        let workspace = clean_label(&workspace);
        let address = json_string(segment, "address")
            .map(|a| clean_label(&a))
            .unwrap_or_default();
        let floating = json_bool(segment, "floating");
        let true_fullscreen = matches!(json_int(segment, "fullscreen").unwrap_or(0), 2 | 3);
        let (Some(at), Some(size)) = (json_int_pair(segment, "at"), json_int_pair(segment, "size"))
        else {
            // True fullscreen still latches without geometry.
            if true_fullscreen && !address.is_empty() {
                latch.insert(monitor.clone(), address);
                covering.entry(monitor).or_default().insert(workspace);
            }
            continue;
        };
        let enter = true_fullscreen || (floating && covers_output(at, size, dims, 16));
        let keep = floating
            && !address.is_empty()
            && prev_latch.get(&monitor).is_some_and(|a| a == &address)
            && at.0 <= 96
            && at.1 <= 96
            && at.0 + size.0 >= dims.0 - 192
            && at.1 + size.1 >= dims.1 - 192;
        if enter || keep {
            if !address.is_empty() {
                latch.insert(monitor.clone(), address);
            }
            covering.entry(monitor).or_default().insert(workspace);
        }
    }
    (covering, latch)
}

/// First boolean value for `key` in a JSON object segment.
fn json_bool(json: &str, key: &str) -> bool {
    let needle = format!("\"{key}\"");
    let Some(at) = json.find(&needle) else {
        return false;
    };
    let rest = json[at + needle.len()..].trim_start();
    rest.strip_prefix(':')
        .is_some_and(|r| r.trim_start().starts_with("true"))
}

/// First `[a, b]` integer pair for `key` (client `at`/`size`).
fn json_int_pair(json: &str, key: &str) -> Option<(i64, i64)> {
    let needle = format!("\"{key}\"");
    let at = json.find(&needle)? + needle.len();
    let rest = json[at..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('[')?;
    let end = rest.find(']')?;
    let mut nums = rest[..end]
        .split(',')
        .filter_map(|n| n.trim().parse::<i64>().ok());
    Some((nums.next()?, nums.next()?))
}

/// First integer value for `key` in a JSON object segment.
fn json_int(json: &str, key: &str) -> Option<i64> {
    let needle = format!("\"{key}\"");
    let at = json.find(&needle)? + needle.len();
    let rest = json[at..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse().ok()
}

/// Splits a top-level JSON array into object segments by brace depth
/// (string-aware). Indentation-based splitting silently returned one
/// segment for real `hyprctl` output (`[{` openings, `},{` separators).
fn json_objects(json: &str) -> Vec<&str> {
    let bytes = json.as_bytes();
    let mut starts = Vec::new();
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'[' | b'{' => {
                if b == b'{' && depth == 1 {
                    starts.push(i);
                }
                depth += 1;
            }
            b']' | b'}' => depth -= 1,
            _ => {}
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(i, start)| {
            let end = starts.get(i + 1).copied().unwrap_or(json.len());
            &json[*start..end]
        })
        .collect()
}

/// Active workspace name per monitor from `j/monitors`.
fn monitor_actives(json: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for segment in json_objects(json) {
        let Some(name) = json_string(segment, "name") else {
            continue;
        };
        if let Some(pos) = segment.find("\"activeWorkspace\"")
            && let Some(active) = json_string(&segment[pos..], "name")
        {
            out.insert(clean_label(&name), clean_label(&active));
        }
    }
    out
}

/// Occupied workspace names per monitor from `j/workspaces`.
fn occupied_by_monitor(json: &str) -> std::collections::HashMap<String, Vec<String>> {
    let mut out: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for segment in json_objects(json) {
        let (Some(name), Some(monitor)) = (
            json_string(segment, "name"),
            json_string(segment, "monitor"),
        ) else {
            continue;
        };
        out.entry(clean_label(&monitor))
            .or_default()
            .push(clean_label(&name));
    }
    out
}

/// Workspace name owning the client at `address` in `j/clients` JSON, or
/// every workspace with an urgent client when `address` is empty.
///
/// Targeted scrape like `json_string`: objects are segmented by their
/// `"address":` key, which appears once per client.
fn clients_workspaces(clients_json: &str, address: &str) -> Vec<String> {
    // Client boundaries: `"address":` values starting with 0x. The nested
    // workspace object has its own `"address":` (a workspace id), so a plain
    // split would cut every client in two.
    let mut starts = Vec::new();
    let mut from = 0;
    while let Some(at) = clients_json[from..].find("\"address\":") {
        let at = from + at;
        let after = clients_json[at + "\"address\":".len()..].trim_start();
        if after.starts_with("\"0x") {
            starts.push(at);
        }
        from = at + "\"address\":".len();
    }
    let mut urgent = Vec::new();
    for (index, start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(clients_json.len());
        let segment = &clients_json[*start..end];
        let seg_address = segment
            .strip_prefix("\"address\":")
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix('"'))
            .and_then(|rest| rest.split_once('"'))
            .map(|(value, _)| value)
            .unwrap_or_default();
        if !address.is_empty() && seg_address != address {
            continue;
        }
        if address.is_empty() && !segment.contains("\"urgent\": true") {
            continue;
        }
        let Some(workspace) = segment.split("\"workspace\":").nth(1) else {
            continue;
        };
        let Some(name_at) = workspace.find("\"name\":") else {
            continue;
        };
        let rest = workspace[name_at + "\"name\":".len()..].trim_start();
        let Some(rest) = rest.strip_prefix('"') else {
            continue;
        };
        let Some(end) = rest.find('"') else { continue };
        let name = clean_label(&rest[..end]);
        if !name.is_empty() && !urgent.contains(&name) {
            urgent.push(name);
        }
    }
    urgent
}

fn urgent_workspaces(clients_json: &str) -> Vec<String> {
    clients_workspaces(clients_json, "")
}

/// Removes control characters. Case and length are applied per module.
pub(crate) fn clean_label(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn urgent_workspaces_scrapes_clients() {
        let json = "[\n    {\n        \"address\": \"0x1\",\n        \"workspace\": {\n            \"address\": \"1\",\n            \"name\": \"1\"\n        },\n        \"urgent\": false\n    },\n    {\n        \"address\": \"0x2\",\n        \"workspace\": {\n            \"address\": \"3\",\n            \"name\": \"3\"\n        },\n        \"urgent\": true\n    }\n]";
        assert_eq!(urgent_workspaces(json), vec!["3".to_string()]);
        assert_eq!(clients_workspaces(json, "0x1"), vec!["1".to_string()]);
        assert!(urgent_workspaces("[]").is_empty());
    }

    #[test]
    fn json_objects_handles_real_hyprctl_layout() {
        // Real hyprctl output: "[{" opening and "},{" separators.
        let json = "[{\n    \"address\": \"0x1\",\n    \"workspace\": {\n        \"name\": \"1\"\n    },\n    \"urgent\": true\n},{\n    \"address\": \"0x2\",\n    \"workspace\": {\n        \"name\": \"2\"\n    },\n    \"urgent\": false\n}]";
        let segments = json_objects(json);
        assert_eq!(segments.len(), 2);
        assert_eq!(urgent_workspaces(json), vec!["1".to_string()]);
    }

    #[test]
    fn fullscreen_by_monitor_matches_active_workspace() {
        let json = "[\n    {\n        \"address\": \"0x1\",\n        \"monitor\": 1,\n        \"fullscreen\": 1,\n        \"workspace\": {\n            \"id\": 1,\n            \"name\": \"1\"\n        }\n    },\n    {\n        \"address\": \"0x2\",\n        \"monitor\": 1,\n        \"fullscreen\": 1,\n        \"workspace\": {\n            \"id\": 3,\n            \"name\": \"3\"\n        }\n    },\n    {\n        \"address\": \"0x4\",\n        \"monitor\": 1,\n        \"fullscreen\": 2,\n        \"workspace\": {\n            \"id\": 4,\n            \"name\": \"4\"\n        }\n    },\n    {\n        \"address\": \"0x3\",\n        \"monitor\": 1,\n        \"fullscreen\": 0,\n        \"workspace\": {\n            \"id\": 1,\n            \"name\": \"1\"\n        }\n    }\n]";
        let names: std::collections::HashMap<i64, String> =
            [(1i64, "HDMI-A-2".to_string())].into_iter().collect();
        // Hyprland 0.57.2: 2 = fullscreen, 1 = maximized. Only the
        // fullscreen client (ws "4") may hide the bar.
        let (full, maximized) = fullscreen_maximized_by_monitor(json, &names);
        let mut got: Vec<&str> = full
            .get("HDMI-A-2")
            .map(|set| set.iter().map(String::as_str).collect())
            .unwrap_or_default();
        got.sort_unstable();
        assert_eq!(got, vec!["4"]);
        let mut got_max: Vec<&str> = maximized
            .get("HDMI-A-2")
            .map(|set| set.iter().map(String::as_str).collect())
            .unwrap_or_default();
        got_max.sort_unstable();
        assert_eq!(got_max, vec!["1", "3"]);
        let (empty_full, empty_max) = fullscreen_maximized_by_monitor("[]", &names);
        assert!(empty_full.is_empty() && empty_max.is_empty());
    }

    #[test]
    fn cover_state_latches_floating_cover_until_tiled() {
        let names: std::collections::HashMap<i64, String> =
            [(1i64, "HDMI-A-2".to_string())].into_iter().collect();
        let dims: std::collections::HashMap<i64, (i64, i64)> =
            [(1i64, (1920, 1080))].into_iter().collect();
        let no_latch: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let client = |floating: bool, fs: i64, at: &str, size: &str| {
            format!(
                r#"[{{"address": "0xgame", "monitor": 1, "fullscreen": {fs}, "floating": {floating}, "at": {at}, "size": {size}, "workspace": {{"id": 2, "name": "2"}}}}]"#
            )
        };
        let has2 =
            |covering: &std::collections::HashMap<String, std::collections::HashSet<String>>| {
                covering
                    .get("HDMI-A-2")
                    .is_some_and(|set| set.contains("2"))
            };
        // Borderless floating cover (game faking fullscreen):
        // latches and counts as covering even at fullscreen == 0.
        let (covering, latch) = cover_state(
            &client(true, 0, "[-6,-6]", "[1920,1080]"),
            &names,
            &dims,
            &no_latch,
        );
        assert!(has2(&covering));
        assert_eq!(latch.get("HDMI-A-2").map(String::as_str), Some("0xgame"));
        // Mode-switch wobble: smaller and offset, still floating
        // and loosely covering -- the latch holds.
        let (covering, latch) = cover_state(
            &client(true, 0, "[57,9]", "[1854,1062]"),
            &names,
            &dims,
            &latch,
        );
        assert!(has2(&covering));
        assert_eq!(latch.get("HDMI-A-2").map(String::as_str), Some("0xgame"));
        // Tiled again: latch drops, bar may return.
        let (covering, latch) = cover_state(
            &client(false, 0, "[57,9]", "[1854,1062]"),
            &names,
            &dims,
            &latch,
        );
        assert!(!has2(&covering) && latch.is_empty());
        // Shrunk to a windowed floating size: latch drops.
        let (_, latch) = cover_state(
            &client(true, 0, "[300,200]", "[1280,720]"),
            &names,
            &dims,
            &no_latch,
        );
        assert!(latch.is_empty());
        // True fullscreen latches regardless of floating.
        let (covering, latch) = cover_state(
            &client(false, 2, "[0,0]", "[1920,1080]"),
            &names,
            &dims,
            &no_latch,
        );
        assert!(has2(&covering));
        assert_eq!(latch.get("HDMI-A-2").map(String::as_str), Some("0xgame"));
        // A normal tiled window never covers.
        let (covering, latch) = cover_state(
            &client(false, 0, "[57,9]", "[1854,1062]"),
            &names,
            &dims,
            &no_latch,
        );
        assert!(!has2(&covering) && latch.is_empty());
    }

    #[test]
    fn json_string_handles_keys_and_escaped_quotes() {
        let sample = r#"{
            "name": "3",
            "title": "A \"quoted\" title",
            "class": "steam_app_322170"
        }"#;

        assert_eq!(json_string(sample, "name"), Some("3".to_string()));
        assert_eq!(
            json_string(sample, "title"),
            Some("A \"quoted\" title".to_string())
        );
        assert_eq!(json_string(sample, "missing"), None);
    }

    #[test]
    fn json_string_unescapes_control_chars_and_unicode() {
        let sample = r#"{"title": "line\nA \u00e9 \ud83d\ude00"}"#;
        assert_eq!(
            json_string(sample, "title").as_deref(),
            Some("line\nA é 😀")
        );
    }

    #[test]
    fn clean_label_strips_control_characters_and_keeps_unicode() {
        assert_eq!(clean_label("Geometry Dash"), "Geometry Dash");
        assert_eq!(clean_label("A😀B"), "A😀B");
        assert_eq!(clean_label("Grüße"), "Grüße");
        assert_eq!(clean_label("line\nbreak"), "linebreak");
    }

    #[test]
    fn per_monitor_scrapes_parse() {
        let workspaces = "[\n    {\n        \"id\": 1,\n        \"name\": \"1\",\n        \"monitor\": \"DP-1\"\n    },\n    {\n        \"id\": 2,\n        \"name\": \"dev\",\n        \"monitor\": \"HDMI-A-1\"\n    }\n]";
        let occupied = occupied_by_monitor(workspaces);
        assert_eq!(occupied.get("DP-1").map(|v| v.len()), Some(1));
        assert_eq!(occupied.get("HDMI-A-1").unwrap()[0], "dev");

        let monitors = "[\n    {\n        \"name\": \"DP-1\",\n        \"activeWorkspace\": {\n            \"id\": 1,\n            \"name\": \"1\"\n        }\n    }\n]";
        let actives = monitor_actives(monitors);
        assert_eq!(actives.get("DP-1").map(|s| s.as_str()), Some("1"));
    }

    #[test]
    fn workspace_events_update_label() {
        let mut monitor = WorkspaceMonitor {
            backend: Backend::default(),
            last_query: None,
            minrust_submap: None,
            info: WorkspaceInfo::default(),
            stream: None,
            buffer: Vec::new(),
            start: 0,
            next_retry: Instant::now(),
            retry_backoff: Duration::from_millis(500),
            resync: false,
        };

        assert!(!monitor.apply_event("workspace>>55ac6a876d40"));
        assert!(monitor.apply_event("workspacev2>>0x55ac6a876d40,2"));
        assert_eq!(monitor.info.name, "2");
        assert!(!monitor.apply_event("createworkspace>>55ac6a876d40"));
        assert!(!monitor.apply_event("urgent>>55ac6a876d40"));
        assert!(monitor.apply_event("createworkspacev2>>0x55ac6a876d40,3"));
        assert!(
            !monitor
                .info
                .occupied
                .contains(&"0x55ac6a876d40".to_string())
        );
        assert!(monitor.apply_event("destroyworkspacev2>>0x55ac6a876d40,3"));
        assert!(monitor.apply_event("activewindow>>kitty,Terminal"));
        assert_eq!(monitor.info.class, "kitty");
        assert_eq!(monitor.info.title, "Terminal");
        assert!(!monitor.apply_event("windowtitle>>55ac6a876d40"));
        assert_eq!(monitor.info.title, "Terminal");
        assert!(monitor.apply_event("activewindowv2>>55ac6a876d40"));
        assert!(monitor.apply_event("windowtitlev2>>55ac6a876d40,New title"));
        assert_eq!(monitor.info.title, "New title");
        assert!(!monitor.apply_event("windowtitlev2>>different-address,Wrong title"));
        assert_eq!(monitor.info.title, "New title");
        assert!(monitor.apply_event("focusedmon>>DP-1,1"));
        assert_eq!(
            monitor
                .info
                .active_by_monitor
                .get("DP-1")
                .map(|s| s.as_str()),
            Some("1")
        );
        assert!(!monitor.apply_event(""));
    }

    #[test]
    fn rename_event_requests_resync() {
        let mut monitor = WorkspaceMonitor {
            backend: Backend::default(),
            last_query: None,
            minrust_submap: None,
            info: WorkspaceInfo::default(),
            stream: None,
            buffer: Vec::new(),
            start: 0,
            next_retry: Instant::now(),
            retry_backoff: Duration::from_millis(500),
            resync: false,
        };

        assert!(!monitor.apply_event("renameworkspacev2>>1,newname"));
        assert!(monitor.resync);
        assert!(!monitor.apply_event("renameworkspace>>1,newname"));
        assert!(monitor.resync);
    }

    #[test]
    fn workspace_pump_reads_split_events() {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut monitor = WorkspaceMonitor {
            backend: Backend::default(),
            last_query: None,
            minrust_submap: None,
            info: WorkspaceInfo::default(),
            stream: Some(reader),
            buffer: Vec::new(),
            start: 0,
            next_retry: Instant::now(),
            retry_backoff: Duration::from_millis(500),
            resync: false,
        };

        // Split a single event line across two reads. (workspacev2 is
        // covered elsewhere; it now triggers a live resync, which would
        // overwrite this fake state with the real compositor's.)
        writer.write_all(b"activewindow>>kitty,Term").unwrap();
        writer.write_all(b"inal\n").unwrap();
        let info = monitor.pump().unwrap();
        assert_eq!(info.title, "Terminal");

        writer
            .write_all(b"activewindowv2>>0x55ac\nwindowtitlev2>>0x55ac,New\n")
            .unwrap();
        assert_eq!(monitor.pump().unwrap().title, "New");
    }

    #[test]
    fn minrust_window_lines_parse() {
        // Focused, fullscreen, title with spaces, new output/pinned suffixes.
        let focused = parse_minrust_window_line(
            "*42 ws=web app=firefox title=Some Page Title float=true fullscreen=true output=1 pinned=true",
        )
        .unwrap();
        assert!(focused.focused);
        assert_eq!(focused.id, "42");
        assert_eq!(focused.ws, "web");
        assert_eq!(focused.app, "firefox");
        assert_eq!(focused.title, "Some Page Title");
        assert!(focused.floating);
        assert!(focused.fullscreen);
        assert_eq!(focused.output, 1);
        assert!(focused.pinned);

        // Unfocused, neither float nor fullscreen.
        let plain = parse_minrust_window_line(
            "7 ws=1 app=kitty title=Terminal float=false fullscreen=false",
        )
        .unwrap();
        assert!(!plain.focused);
        assert_eq!(plain.id, "7");
        assert_eq!(plain.ws, "1");
        assert_eq!(plain.app, "kitty");
        assert_eq!(plain.title, "Terminal");
        assert!(!plain.floating);
        assert!(!plain.fullscreen);
        assert_eq!(plain.output, 0);
        assert!(!plain.pinned);

        // Workspace names may contain spaces.
        let spaced = parse_minrust_window_line(
            "9 ws=my ws app=code title=main.rs float=false fullscreen=true",
        )
        .unwrap();
        assert_eq!(spaced.ws, "my ws");
        assert!(spaced.fullscreen);
        let current = parse_minrust_window_line(
            "*0 ws=1 app=mpv title=a float=b fullscreen=false float=false fullscreen=true \
             maximized=false minimized=false urgent=false group=none tearing=vsync \
             output=1 pinned=true rect=0,0,1920x1080 covering=true",
        )
        .unwrap();
        assert_eq!(current.title, "a float=b fullscreen=false");
        assert!(current.fullscreen && current.pinned && !current.floating);
        assert!(current.covering);
        assert_eq!(current.output, 1);
        assert!(parse_minrust_window_line("garbage").is_none());
    }

    #[test]
    fn minrust_workspace_lines_parse() {
        assert_eq!(
            parse_minrust_workspace_line("1* windows=2"),
            Some(("1".to_string(), 2, 0))
        );
        assert_eq!(
            parse_minrust_workspace_line("2 windows=0"),
            Some(("2".to_string(), 0, 0))
        );
        assert_eq!(
            parse_minrust_workspace_line("my ws* windows=1"),
            Some(("my ws".to_string(), 1, 0))
        );
        assert_eq!(
            parse_minrust_workspace_line("web* windows=3 output=1 layout=dwindle"),
            Some(("web".to_string(), 3, 1))
        );
        assert_eq!(parse_minrust_workspace_line("1* windows=x"), None);
        assert_eq!(parse_minrust_workspace_line("1*"), None);
    }

    #[test]
    fn minrust_info_from_replies_builds_snapshot() {
        let active_by_index: std::collections::HashMap<usize, String> =
            [(0usize, "1".to_string()), (1usize, "web".to_string())]
                .into_iter()
                .collect();
        let info = minrust_info_from_replies(
            Some("web"),
            Some(
                "web* windows=1 output=1 layout=dwindle\n1 windows=2 output=0 layout=master\n2 windows=0 output=0 layout=dwindle",
            ),
            Some(
                "*42 ws=web app=firefox title=Some Page float=false fullscreen=true output=1 pinned=false\n\
                 7 ws=1 app=kitty title=Terminal float=false fullscreen=false output=0 pinned=false",
            ),
            Some("de"),
            &active_by_index,
            None,
        )
        .unwrap();
        assert_eq!(info.name, "web");
        assert_eq!(info.class, "firefox");
        assert_eq!(info.title, "Some Page");
        assert_eq!(info.active_address.as_deref(), Some("42"));
        assert_eq!(info.layout, "de");
        assert_eq!(info.occupied, vec!["web".to_string(), "1".to_string()]);
        assert!(info.maximized_by_monitor.is_empty());
        assert_eq!(
            info.active_by_monitor.get("1").map(String::as_str),
            Some("web")
        );
        assert_eq!(info.occupied_by_monitor.get("1").map(|v| v.len()), Some(1));
        assert_eq!(info.occupied_by_monitor.get("0").map(|v| v.len()), Some(1));
        assert!(
            info.fullscreen_by_monitor
                .get("1")
                .is_some_and(|set| set.contains("web"))
        );
        assert!(!info.fullscreen_by_monitor.contains_key(""));
        assert!(
            minrust_info_from_replies(
                None,
                None,
                None,
                None,
                &std::collections::HashMap::new(),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn expand_global_monitors_fans_out_global_entry() {
        let mut info = WorkspaceInfo {
            name: "web".to_string(),
            fullscreen_by_monitor: [(String::new(), ["web".to_string()].into_iter().collect())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        expand_global_monitors(&mut info, &["DP-1".to_string()]);
        assert!(!info.fullscreen_by_monitor.contains_key(""));
        assert_eq!(
            info.active_by_monitor.get("DP-1").map(String::as_str),
            Some("web")
        );
        assert!(
            info.fullscreen_by_monitor
                .get("DP-1")
                .is_some_and(|set| set.contains("web"))
        );

        // No global key: untouched (idempotent on a second call too).
        expand_global_monitors(&mut info, &["DP-1".to_string(), "HDMI-A-1".to_string()]);
        assert_eq!(info.active_by_monitor.len(), 1);
        assert!(!info.fullscreen_by_monitor.contains_key("HDMI-A-1"));

        // Decimal index keys translate to output names by position;
        // out-of-range indices are dropped.
        let mut indexed = WorkspaceInfo {
            active_by_monitor: [
                ("0".to_string(), "1".to_string()),
                ("1".to_string(), "web".to_string()),
                ("9".to_string(), "gone".to_string()),
            ]
            .into_iter()
            .collect(),
            occupied_by_monitor: [("1".to_string(), vec!["web".to_string()])]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        expand_global_monitors(&mut indexed, &["DP-1".to_string(), "HDMI-A-1".to_string()]);
        assert_eq!(
            indexed.active_by_monitor.get("DP-1").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            indexed
                .active_by_monitor
                .get("HDMI-A-1")
                .map(String::as_str),
            Some("web")
        );
        assert!(!indexed.active_by_monitor.contains_key("9"));
        assert_eq!(
            indexed.occupied_by_monitor.get("HDMI-A-1").map(|v| v.len()),
            Some(1)
        );
    }

    #[test]
    fn minrust_covering_window_fills_the_covering_map() {
        let info = minrust_info_from_replies(
            Some("2"),
            None,
            Some("7 ws=2 app=game title=g float=true fullscreen=false output=1 covering=true"),
            None,
            &std::collections::HashMap::new(),
            None,
        )
        .unwrap();
        assert!(info.covering_by_monitor["1"].contains("2"));
        assert!(info.fullscreen_by_monitor.is_empty());
    }

    #[test]
    fn minrust_events_track_submap_and_request_resync() {
        let mut monitor = WorkspaceMonitor {
            backend: Backend::MinRust,
            last_query: None,
            minrust_submap: None,
            info: WorkspaceInfo::default(),
            stream: None,
            buffer: Vec::new(),
            start: 0,
            next_retry: Instant::now(),
            retry_backoff: Duration::from_millis(500),
            resync: false,
        };
        assert!(!monitor.apply_minrust_event("subscribed"));
        assert!(!monitor.resync);
        assert!(monitor.apply_minrust_event("submap-enter resize"));
        assert_eq!(monitor.minrust_submap.as_deref(), Some("resize"));
        assert_eq!(monitor.info.submap.as_deref(), Some("resize"));
        assert!(monitor.resync);
        monitor.resync = false;
        assert!(monitor.apply_minrust_event("submap-exit"));
        assert_eq!(monitor.minrust_submap, None);
        assert_eq!(monitor.info.submap, None);
        assert!(monitor.resync);
    }
}
