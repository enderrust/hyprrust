//! Clock, system metrics, and Hyprland workspace label.

use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::config::{ModuleConfig, ModuleKind};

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
}

/// Follows the Hyprland event socket from the main loop.
///
/// The socket is non-blocking and polled with the Wayland and D-Bus fds, so no
/// worker thread is needed. When the socket is unavailable, the periodic tick
/// falls back to the previous polled query.
pub(crate) struct WorkspaceMonitor {
    info: WorkspaceInfo,
    stream: Option<UnixStream>,
    buffer: Vec<u8>,
    /// Start of unread lines inside `buffer`; consumed bytes are compacted in
    /// batches instead of drained per event.
    start: usize,
    next_retry: Instant,
    /// A rename carries the new name only, so ask Hyprland for the full map.
    resync: bool,
}

impl WorkspaceMonitor {
    pub(crate) fn start() -> Self {
        let mut monitor = Self {
            info: WorkspaceInfo::default(),
            stream: None,
            buffer: Vec::new(),
            start: 0,
            next_retry: Instant::now(),
            resync: false,
        };
        if monitor.connect().is_none() && monitor.stream.is_none() {
            monitor.info = workspace_status();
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
            changed |= self.apply_event(&line);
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
        if std::mem::take(&mut self.resync) {
            let next = workspace_status();
            if next != self.info {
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
        if self.stream.is_some() {
            return None;
        }
        if Instant::now() < self.next_retry {
            return None;
        }
        if let Some(info) = self.connect() {
            return Some(info);
        }
        self.next_retry = Instant::now() + Duration::from_millis(500);
        let next = workspace_status();
        if next == self.info {
            None
        } else {
            self.info = next;
            Some(self.info.clone())
        }
    }

    fn connect(&mut self) -> Option<WorkspaceInfo> {
        let Some(path) = hypr_socket(".socket2.sock") else {
            self.next_retry = Instant::now() + Duration::from_millis(500);
            return None;
        };
        let Ok(stream) = UnixStream::connect(path) else {
            self.next_retry = Instant::now() + Duration::from_millis(500);
            return None;
        };
        if stream.set_nonblocking(true).is_err() {
            self.next_retry = Instant::now() + Duration::from_millis(500);
            return None;
        }
        self.stream = Some(stream);
        self.buffer.clear();
        self.start = 0;
        // Events between the previous socket and this one are lost, so resync.
        let next = workspace_status();
        let changed = next != self.info;
        self.info = next;
        changed.then(|| self.info.clone())
    }

    fn disconnect(&mut self) {
        self.stream = None;
        self.buffer.clear();
        self.start = 0;
        self.next_retry = Instant::now() + Duration::from_millis(500);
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
            return changed;
        }

        if let Some(rest) = line.strip_prefix("createworkspacev2>>") {
            let Some((_, name)) = rest.split_once(',') else {
                return false;
            };
            let name = clean_label(name);
            if name.is_empty() || self.info.occupied.iter().any(|entry| entry == &name) {
                return false;
            }
            self.info.occupied.push(name);
            return true;
        }

        if let Some(rest) = line.strip_prefix("destroyworkspacev2>>") {
            let Some((_, name)) = rest.split_once(',') else {
                return false;
            };
            let name = clean_label(name);
            let before = self.info.occupied.len();
            self.info.occupied.retain(|entry| entry != &name);
            self.info.urgent.retain(|entry| entry != &name);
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

/// Formats the current local time with a `strftime` pattern.
///
/// Uses libc directly to avoid a date/time crate. If the pattern or
/// `localtime_r` fails, returns a fixed placeholder so the bar keeps rendering.
pub(crate) fn format_clock(format: &str) -> String {
    if format.is_empty() {
        return String::new();
    }

    let Ok(format) = std::ffi::CString::new(format) else {
        return "--:--:--".to_string();
    };

    unsafe {
        let mut timestamp: libc::time_t = 0;
        libc::time(&mut timestamp);

        let mut local: libc::tm = std::mem::zeroed();

        if libc::localtime_r(&timestamp, &mut local).is_null() {
            return "--:--:--".to_string();
        }

        let mut buffer = [0u8; 256];
        let length = libc::strftime(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            format.as_ptr(),
            &local,
        );

        if length == 0 {
            return "--:--:--".to_string();
        }

        String::from_utf8_lossy(&buffer[..length]).into_owned()
    }
}

/// Formats every configured clock module, joined into one change signature.
pub(crate) fn clock_signature(modules: &[crate::config::ModuleConfig]) -> String {
    let mut signature = String::new();
    for module in modules
        .iter()
        .filter(|module| module.kind == crate::config::ModuleKind::Clock)
    {
        signature.push_str(&format_clock(module.text_format()));
        signature.push('\0');
    }
    signature
}

/// Reads `/proc/meminfo` and returns used memory as a percentage.
///
/// Used memory is `MemTotal - MemAvailable`, matching what tools such as
/// `free` report as used memory. Any read or parse failure returns `None` so
/// the bar can show `R--` instead of terminating.
fn memory_percent_now() -> Option<u8> {
    let contents = fs::read_to_string("/proc/meminfo").ok()?;
    let (total, available) = parse_meminfo(&contents)?;
    memory_percent(total, available)
}

/// Extracts `MemTotal` and `MemAvailable` from `/proc/meminfo` text.
///
/// Both values are in the same unit (kB), so their ratio is unit-independent.
/// Returns `None` if either key is missing or has a non-numeric value.
fn parse_meminfo(contents: &str) -> Option<(u64, u64)> {
    let mut total = None;
    let mut available = None;

    for line in contents.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };

        let Some(value) = rest
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };

        match key {
            "MemTotal" => total = Some(value),
            "MemAvailable" => available = Some(value),
            _ => {}
        }

        // Both values live near the top of the file; stop scanning the rest.
        if total.is_some() && available.is_some() {
            break;
        }
    }

    Some((total?, available?))
}

/// Computes rounded used-memory percentage, clamped to `0..=100`.
fn memory_percent(total: u64, available: u64) -> Option<u8> {
    if total == 0 {
        return None;
    }

    let used = total.saturating_sub(available);
    let percent = (used as u128 * 100 + (total as u128) / 2) / total as u128;
    Some(percent.min(100) as u8)
}

/// One system metric sample. Missing values stay `None` so modules can hide.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SystemMetrics {
    pub(crate) cpu: Option<u32>,
    pub(crate) ram: Option<u32>,
    pub(crate) temp: Option<u32>,
    pub(crate) storage: Option<u32>,
    pub(crate) battery: Option<u32>,
}

/// Metrics that configured modules actually display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MetricNeeds {
    cpu: bool,
    ram: bool,
    temp: bool,
    storage: bool,
    battery: bool,
}

/// Allocates histories only for metrics used by graph modules.
pub(crate) fn graph_history_slots(modules: &[ModuleConfig]) -> Vec<VecDeque<u8>> {
    let mut slots = vec![false; 5];
    for module in modules {
        if module.render == Some(crate::config::RenderKind::Graph)
            && let Some(index) = metric_history_index(module)
        {
            slots[index] = true;
        }
    }
    slots
        .into_iter()
        .map(|enabled| {
            if enabled {
                VecDeque::with_capacity(60)
            } else {
                VecDeque::new()
            }
        })
        .collect()
}

/// The one mapping from a module to its system metric. History slots,
/// sampling needs, and draw values all switch on this, never on raw strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MetricKind {
    Cpu,
    Ram,
    Temp,
    Storage,
    Battery,
}

impl MetricKind {
    pub(crate) fn of(module: &ModuleConfig) -> Option<Self> {
        use MetricKind::*;
        match module.source.as_deref() {
            Some("sys.cpu") => Some(Cpu),
            Some("sys.ram") => Some(Ram),
            Some("sys.temp") => Some(Temp),
            Some("sys.storage") => Some(Storage),
            Some("sys.battery") => Some(Battery),
            Some(_) => None,
            None => match module.kind {
                ModuleKind::Cpu => Some(Cpu),
                ModuleKind::Ram => Some(Ram),
                ModuleKind::Temp => Some(Temp),
                ModuleKind::Storage => Some(Storage),
                ModuleKind::Battery => Some(Battery),
                _ => None,
            },
        }
    }

    pub(crate) const fn history_index(self) -> usize {
        match self {
            Self::Cpu => 0,
            Self::Ram => 1,
            Self::Temp => 2,
            Self::Storage => 3,
            Self::Battery => 4,
        }
    }
}

fn metric_history_index(module: &ModuleConfig) -> Option<usize> {
    MetricKind::of(module).map(MetricKind::history_index)
}

#[cfg(test)]
mod graph_history_tests {
    use super::*;

    #[test]
    fn only_graph_metrics_allocate_history() {
        let mut cpu: ModuleConfig =
            toml::from_str("zone='left'\ntype='cpu'\nrender='graph'\n").unwrap();
        cpu.render = Some(crate::config::RenderKind::Graph);
        let ram: ModuleConfig = toml::from_str("zone='right'\ntype='ram'\n").unwrap();
        let slots = graph_history_slots(&[cpu, ram]);
        assert_eq!(slots.len(), 5);
        assert!(slots[0].capacity() >= 60);
        assert!(slots[1].is_empty());
    }
}

impl MetricNeeds {
    pub(crate) fn from_modules(modules: &[ModuleConfig]) -> Self {
        use MetricKind::*;
        let mut needs = Self::default();
        for module in modules {
            match MetricKind::of(module) {
                Some(Cpu) => needs.cpu = true,
                Some(Ram) => needs.ram = true,
                Some(Temp) => needs.temp = true,
                Some(Storage) => needs.storage = true,
                Some(Battery) => needs.battery = true,
                None => {}
            }
        }
        needs
    }
}

/// Paths resolved once, so idle ticks read one file per slow metric.
#[derive(Default)]
pub(crate) struct MetricPaths {
    thermal: Option<Vec<(PathBuf, bool)>>,
    battery: Option<PathBuf>,
}

/// Slow metrics are refreshed at this cadence, in ticks.
const SLOW_METRIC_TICKS: u64 = 10;
/// RAM changes less often than CPU but more often than hardware sensors.
const RAM_METRIC_TICKS: u64 = 2;

/// Returns the event-loop tick period for the configured modules.
pub(crate) fn tick_interval(modules: &[ModuleConfig]) -> Duration {
    if modules.iter().any(|module| {
        matches!(
            module.kind,
            ModuleKind::Clock
                | ModuleKind::Cpu
                | ModuleKind::Ram
                | ModuleKind::Temp
                | ModuleKind::Storage
                | ModuleKind::Battery
                | ModuleKind::Custom
        ) || module.source.is_some()
    }) {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(5)
    }
}

/// Samples the metrics the configuration uses, refreshing slow ones on a
/// separate cadence. CPU needs the previous counter sample.
pub(crate) fn sample_metrics(
    cpu_prev: &mut Option<(u64, u64)>,
    needs: MetricNeeds,
    previous: SystemMetrics,
    tick: u64,
    paths: &mut MetricPaths,
) -> SystemMetrics {
    let current = if needs.cpu { cpu_sample() } else { None };
    let cpu = match (*cpu_prev, current) {
        (Some(previous), Some(current)) => cpu_percent(previous, current).map(u32::from),
        _ => None,
    };
    if needs.cpu {
        *cpu_prev = current;
    }

    SystemMetrics {
        cpu: if needs.cpu { cpu } else { None },
        ram: if !needs.ram {
            None
        } else if tick.is_multiple_of(RAM_METRIC_TICKS) || tick == 1 {
            memory_percent_now().map(u32::from)
        } else {
            previous.ram
        },
        temp: if !needs.temp {
            None
        } else if tick.is_multiple_of(SLOW_METRIC_TICKS) || tick == 1 {
            temperature_celsius(&mut paths.thermal)
        } else {
            previous.temp
        },
        storage: if !needs.storage {
            None
        } else if tick.is_multiple_of(SLOW_METRIC_TICKS) || tick == 1 {
            storage_percent().map(u32::from)
        } else {
            previous.storage
        },
        battery: if !needs.battery {
            None
        } else if tick.is_multiple_of(SLOW_METRIC_TICKS) || tick == 1 {
            battery_percent(&mut paths.battery).map(u32::from)
        } else {
            previous.battery
        },
    }
}

/// Samples total and idle CPU jiffies from the aggregate `/proc/stat` line.
///
/// Fields are `user nice system idle iowait irq softirq steal ...`. Only the
/// first eight are summed so guest time is not counted twice. Idle includes
/// `idle` and `iowait`.
pub(crate) fn cpu_sample() -> Option<(u64, u64)> {
    let mut line = String::new();
    BufReader::new(File::open("/proc/stat").ok()?)
        .read_line(&mut line)
        .ok()?;
    let mut fields = line.split_whitespace();

    if fields.next()? != "cpu" {
        return None;
    }

    let mut total = 0u64;
    let mut idle = 0u64;

    for (index, field) in fields.take(8).enumerate() {
        let value = field.parse::<u64>().ok()?;
        total = total.saturating_add(value);

        if index == 3 || index == 4 {
            idle = idle.saturating_add(value);
        }
    }

    Some((total, idle))
}

/// Computes rounded busy CPU percentage between two `/proc/stat` samples.
fn cpu_percent(previous: (u64, u64), current: (u64, u64)) -> Option<u8> {
    let total = current.0.checked_sub(previous.0)?;
    let idle = current.1.checked_sub(previous.1)?;

    if total == 0 {
        return None;
    }

    let busy = total.saturating_sub(idle);
    let percent = (busy as u128 * 100 + total as u128 / 2) / total as u128;
    Some(percent.min(100) as u8)
}

/// Returns the hottest CPU temperature in whole degrees Celsius.
///
/// Prefers a package/CPU thermal zone (`x86_pkg_temp`, `k10temp`, or a zone
/// whose type mentions `cpu`). If none is present, uses the hottest zone so
/// the metric still works on other hardware. Missing zones return `None`.
fn temperature_celsius(cache: &mut Option<Vec<(PathBuf, bool)>>) -> Option<u32> {
    if let Some(zones) = cache.as_ref() {
        if let Some(degrees) = read_thermal(zones) {
            return Some(degrees);
        }
        *cache = None;
    }

    let zones = scan_thermal_zones()?;
    let degrees = read_thermal(&zones);
    *cache = Some(zones);
    degrees
}

/// Reads cached zone temperatures without rescanning the directory.
fn read_thermal(zones: &[(PathBuf, bool)]) -> Option<u32> {
    let mut preferred = None;
    let mut hottest = None;

    for (path, is_preferred) in zones {
        // One unreadable sensor must not hide every other zone's temperature.
        let Ok(raw) = fs::read_to_string(path.join("temp")) else {
            continue;
        };
        let Ok(millidegrees) = raw.trim().parse::<i64>() else {
            continue;
        };
        let degrees = (millidegrees / 1000).max(0) as u32;

        hottest = Some(hottest.map_or(degrees, |best: u32| best.max(degrees)));
        if *is_preferred {
            preferred = Some(preferred.map_or(degrees, |best: u32| best.max(degrees)));
        }
    }

    preferred.or(hottest)
}

/// Resolves thermal zone paths and their preferred status once.
fn scan_thermal_zones() -> Option<Vec<(PathBuf, bool)>> {
    let entries = fs::read_dir("/sys/class/thermal").ok()?;
    let mut zones = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.join("temp").exists() {
            continue;
        }

        let kind = fs::read_to_string(path.join("type")).unwrap_or_default();
        let kind = kind.trim().to_ascii_lowercase();
        let preferred = kind == "x86_pkg_temp" || kind == "k10temp" || kind.contains("cpu");
        zones.push((path, preferred));
    }

    (!zones.is_empty()).then_some(zones)
}

/// Returns rounded used space on `/` as a percentage.
///
/// Uses `statvfs` directly so no `df` process is spawned. Reserved blocks are
/// counted as used because they are unavailable to normal writes.
fn storage_percent() -> Option<u8> {
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };

    if unsafe { libc::statvfs(c"/".as_ptr(), &mut stat) } != 0 {
        return None;
    }

    let total = stat.f_blocks as u128;
    if total == 0 {
        return None;
    }

    let used = total.saturating_sub(stat.f_bfree as u128);
    let percent = (used * 100 + total / 2) / total;
    Some(percent.min(100) as u8)
}

/// Returns the system battery charge percentage, if the machine has one.
///
/// Only supplies whose `type` is `Battery` and whose `scope` is `System` are
/// accepted. This avoids reporting a wireless mouse or keyboard battery as the
/// system battery. Desktops without a battery return `None`.
fn battery_percent(cache: &mut Option<PathBuf>) -> Option<u8> {
    if let Some(path) = cache.as_ref() {
        if let Some(capacity) = read_battery(path) {
            return Some(capacity);
        }
        *cache = None;
    }

    let path = scan_battery()?;
    let capacity = read_battery(&path);
    *cache = Some(path);
    capacity
}

fn read_battery(path: &Path) -> Option<u8> {
    let capacity = fs::read_to_string(path.join("capacity")).ok()?;
    capacity
        .trim()
        .parse::<u8>()
        .ok()
        .map(|capacity| capacity.min(100))
}

/// Resolves the system battery path once.
fn scan_battery() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/power_supply").ok()?;

    for entry in entries.flatten() {
        let path = entry.path();

        let is_battery =
            fs::read_to_string(path.join("type")).is_ok_and(|kind| kind.trim() == "Battery");
        if !is_battery {
            continue;
        }

        let is_system = fs::read_to_string(path.join("scope"))
            .map(|scope| scope.trim() == "System")
            .unwrap_or(true);
        if is_system && path.join("capacity").exists() {
            return Some(path);
        }
    }

    None
}

/// Reads one JSON command from the Hyprland IPC socket.
///
/// Hyprland exposes `.socket.sock` at
/// `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/`. A fresh connection is
/// used per query because the socket has no response delimiter. This avoids
/// spawning `hyprctl` every second. Returns `None` outside Hyprland.
fn hypr_json(query: &str) -> Option<String> {
    let mut stream = UnixStream::connect(hypr_socket(".socket.sock")?).ok()?;
    // Keep a stalled compositor from freezing the bar's event loop.
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok()?;
    stream.write_all(query.as_bytes()).ok()?;
    stream.shutdown(Shutdown::Write).ok()?;

    let mut response = String::new();
    // Cap the read: a stalled or bogus peer must not grow memory without bound.
    stream.take(64 * 1024).read_to_string(&mut response).ok()?;
    Some(response)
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

/// Returns every workspace name Hyprland currently knows about.
fn workspace_names() -> Vec<String> {
    hypr_json("j/workspaces")
        .map(|json| json_strings(&json, "name"))
        .unwrap_or_default()
        .into_iter()
        .map(|name| clean_label(&name))
        .filter(|name| !name.is_empty())
        .collect()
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
pub(crate) fn workspace_status() -> WorkspaceInfo {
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

    let mut occupied = workspace_names();
    if !occupied.iter().any(|entry| entry == &name) {
        occupied.push(name.clone());
    }

    WorkspaceInfo {
        name,
        title,
        class,
        active_address,
        occupied,
        urgent: hypr_json("j/clients")
            .map(|json| urgent_workspaces(&json))
            .unwrap_or_default(),
    }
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
    fn parses_mem_total_and_available() {
        let sample = "MemTotal:       1000 kB\nMemFree: 100 kB\nMemAvailable:    250 kB\n";
        assert_eq!(parse_meminfo(sample), Some((1000, 250)));
    }

    #[test]
    fn missing_available_returns_none() {
        assert_eq!(parse_meminfo("MemTotal: 1000 kB\n"), None);
    }

    #[test]
    fn malformed_values_are_ignored() {
        let sample = "MemTotal: nope kB\nMemAvailable: 250 kB\n";
        assert_eq!(parse_meminfo(sample), None);
    }

    #[test]
    fn percent_uses_used_memory_and_rounds() {
        assert_eq!(memory_percent(1000, 250), Some(75));
        assert_eq!(memory_percent(3, 2), Some(33));
        assert_eq!(memory_percent(3, 1), Some(67));
    }

    #[test]
    fn percent_handles_invalid_totals() {
        assert_eq!(memory_percent(0, 0), None);
        assert_eq!(memory_percent(1000, 1001), Some(0));
    }

    #[test]
    fn cpu_percent_uses_busy_delta() {
        assert_eq!(cpu_percent((100, 40), (200, 90)), Some(50));
        assert_eq!(cpu_percent((100, 40), (100, 40)), None);
        assert_eq!(cpu_percent((200, 90), (100, 40)), None);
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
    fn workspace_events_update_label() {
        let mut monitor = WorkspaceMonitor {
            info: WorkspaceInfo::default(),
            stream: None,
            buffer: Vec::new(),
            start: 0,
            next_retry: Instant::now(),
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
        assert!(!monitor.apply_event("focusedmon>>DP-1,1"));
        assert!(!monitor.apply_event(""));
    }

    #[test]
    fn rename_event_requests_resync() {
        let mut monitor = WorkspaceMonitor {
            info: WorkspaceInfo::default(),
            stream: None,
            buffer: Vec::new(),
            start: 0,
            next_retry: Instant::now(),
            resync: false,
        };

        assert!(!monitor.apply_event("renameworkspacev2>>1,newname"));
        assert!(monitor.resync);
        assert!(!monitor.apply_event("renameworkspace>>1,newname"));
        assert!(monitor.resync);
    }

    #[test]
    fn unreadable_thermal_zone_does_not_hide_others() {
        let dir = std::env::temp_dir().join(format!("hyprrust-thermal-{}", std::process::id()));
        let good = dir.join("good");
        let broken = dir.join("broken");
        fs::create_dir_all(&good).unwrap();
        fs::create_dir_all(&broken).unwrap();
        fs::write(good.join("temp"), "45000\n").unwrap();

        let zones = vec![(broken, false), (good, true)];
        assert_eq!(read_thermal(&zones), Some(45));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_pump_reads_split_events() {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut monitor = WorkspaceMonitor {
            info: WorkspaceInfo::default(),
            stream: Some(reader),
            buffer: Vec::new(),
            start: 0,
            next_retry: Instant::now(),
            resync: false,
        };

        writer
            .write_all(b"workspacev2>>0x55ac,2\nactivewindow>>kitty,Term")
            .unwrap();
        writer.write_all(b"inal\n").unwrap();
        let info = monitor.pump().unwrap();
        assert_eq!(info.name, "2");
        assert_eq!(info.title, "Terminal");

        writer
            .write_all(b"activewindowv2>>0x55ac\nwindowtitlev2>>0x55ac,New\n")
            .unwrap();
        assert_eq!(monitor.pump().unwrap().title, "New");
    }

    #[test]
    fn tick_interval_follows_configured_modules() {
        let clock: ModuleConfig = toml::from_str("zone=\"center\"\ntype=\"clock\"").unwrap();
        assert_eq!(tick_interval(&[clock]), Duration::from_secs(1));

        let text: ModuleConfig = toml::from_str("zone=\"left\"\ntype=\"text\"").unwrap();
        assert_eq!(tick_interval(&[text]), Duration::from_secs(5));
    }

    #[test]
    fn clock_format_uses_strftime() {
        let value = format_clock("%H:%M:%S");
        assert_eq!(value.len(), 8);
        assert!(value.as_bytes()[2] == b':' && value.as_bytes()[5] == b':');
        assert_eq!(format_clock("%H:%M").len(), 5);
        assert_eq!(format_clock(""), "");
    }

    #[test]
    fn generic_system_sources_request_their_metrics() {
        let module: ModuleConfig = toml::from_str("zone='left'\nsource='sys.cpu'\n").unwrap();
        let needs = MetricNeeds::from_modules(&[module]);
        assert!(needs.cpu);
        assert!(!needs.ram);
    }
}
