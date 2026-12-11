//! Clock formatting and system metrics (CPU, RAM, temperature, storage,
//! battery) from `/proc` and `/sys`. Hyprland state lives in `hypr.rs`.

use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::Duration,
};

use crate::config::{ModuleConfig, ModuleKind};

/// Formats the current local time with a `strftime` pattern.
///
/// Uses libc directly to avoid a date/time crate. If the pattern or
/// `localtime_r` fails, returns a fixed placeholder so the bar keeps rendering.
pub(crate) fn format_clock_with(format: &str, fallback: &str) -> String {
    if format.is_empty() {
        return String::new();
    }

    let Ok(format) = std::ffi::CString::new(format) else {
        return fallback.to_string();
    };

    unsafe {
        let mut timestamp: libc::time_t = 0;
        libc::time(&mut timestamp);

        let mut local: libc::tm = std::mem::zeroed();

        if libc::localtime_r(&timestamp, &mut local).is_null() {
            return fallback.to_string();
        }

        let mut buffer = [0u8; 256];
        let length = libc::strftime(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            format.as_ptr(),
            &local,
        );

        if length == 0 {
            return fallback.to_string();
        }

        String::from_utf8_lossy(&buffer[..length]).into_owned()
    }
}

/// Formats every configured clock module, joined into one change signature.
pub(crate) fn clock_signature(modules: &[crate::config::ModuleConfig], fallback: &str) -> String {
    let mut signature = String::new();
    for module in modules
        .iter()
        .filter(|module| module.kind == crate::config::ModuleKind::Clock)
    {
        signature.push_str(&format_clock_with(module.text_format(), fallback));
        signature.push('\0');
    }
    signature
}

/// First configured `device=` for a metric kind (backlight actions).
pub(crate) fn device_for(modules: &[ModuleConfig], kind: MetricKind) -> Option<&str> {
    modules
        .iter()
        .find(|m| MetricKind::of(m) == Some(kind))
        .and_then(|m| m.device.as_deref())
        .filter(|d| !d.is_empty())
}

/// Reads `/proc/meminfo` and returns used memory as a percentage.
///
/// Used memory is `MemTotal - MemAvailable`, matching what tools such as
/// `free` report as used memory. Any read or parse failure returns `None` so
/// the bar can show `R--` instead of terminating.
fn memory_percent_now(path: &str) -> Option<u8> {
    let contents = fs::read_to_string(path).ok()?;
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
    pub(crate) brightness: Option<u32>,
    pub(crate) gpu: Option<u32>,
    pub(crate) cpu_freq: Option<u32>,
    pub(crate) privacy_camera: bool,
}

/// Network snapshot from NetworkManager (empty when unavailable).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct NetworkInfo {
    pub(crate) state: String,
    pub(crate) interface: String,
    pub(crate) ssid: String,
    pub(crate) strength: u8,
    /// Whether a VPN connection is active (NetworkManager).
    pub(crate) vpn: bool,
}

/// Audio snapshot from the PulseAudio-protocol worker.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct AudioInfo {
    pub(crate) available: bool,
    pub(crate) volume: u32,
    pub(crate) muted: bool,
    pub(crate) source_available: bool,
    pub(crate) source_volume: u32,
    pub(crate) source_muted: bool,
}

/// MPRIS player snapshot (preferred player: playing first, else first seen).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct MediaInfo {
    pub(crate) status: String,
    pub(crate) title: String,
    pub(crate) artist: String,
    pub(crate) player: String,
    /// Playback position and track length in seconds (0 = unknown).
    pub(crate) position: f64,
    pub(crate) length: f64,
}

/// One system-tray icon (RGBA8888 pixels converted from the SNI pixmap).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TrayIcon {
    pub(crate) service: String,
    pub(crate) title: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Shared so snapshots/frames clone the pointer, not the pixels.
    pub(crate) rgba: std::rc::Rc<Vec<u8>>,
}

/// Metrics that configured modules actually display.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MetricNeeds {
    cpu: bool,
    ram: bool,
    temp: bool,
    storage: bool,
    battery: bool,
    brightness: bool,
    gpu: bool,
    cpu_freq: bool,
    privacy: bool,
    battery_scope: String,
    battery_device: Option<String>,
    brightness_device: Option<String>,
    gpu_device: Option<String>,
}

/// Allocates histories only for metrics used by graph modules.
pub(crate) fn graph_history_slots(modules: &[ModuleConfig]) -> Vec<VecDeque<u8>> {
    let mut slots = vec![false; 8];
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
    Brightness,
    Gpu,
    CpuFreq,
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
            Some("sys.brightness") => Some(Brightness),
            Some("sys.gpu") => Some(Gpu),
            Some("sys.cpu_freq") => Some(CpuFreq),
            Some(_) => None,
            None => match module.kind {
                ModuleKind::Cpu => Some(Cpu),
                ModuleKind::Ram => Some(Ram),
                ModuleKind::Temp => Some(Temp),
                ModuleKind::Storage => Some(Storage),
                ModuleKind::Battery => Some(Battery),
                ModuleKind::Brightness => Some(Brightness),
                ModuleKind::Gpu => Some(Gpu),
                ModuleKind::CpuFreq => Some(CpuFreq),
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
            Self::Brightness => 5,
            Self::Gpu => 6,
            Self::CpuFreq => 7,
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
        assert_eq!(slots.len(), 8);
        assert!(slots[0].capacity() >= 60);
        assert!(slots[1].is_empty());
    }
}

impl MetricNeeds {
    pub(crate) fn include_brightness(&mut self) {
        self.brightness = true;
    }

    pub(crate) fn from_modules(modules: &[ModuleConfig]) -> Self {
        use MetricKind::*;
        let mut needs = Self::default();
        for module in modules {
            match MetricKind::of(module) {
                Some(Cpu) => needs.cpu = true,
                Some(Ram) => needs.ram = true,
                Some(Temp) => needs.temp = true,
                Some(Storage) => needs.storage = true,
                Some(Battery) => {
                    needs.battery = true;
                    // First configured device/scope wins (single sample path).
                    if needs.battery_device.is_none() {
                        needs.battery_device = module.device.clone();
                    }
                    if needs.battery_scope.is_empty() {
                        needs.battery_scope = module.battery_scope.clone().unwrap_or_default();
                    }
                }
                Some(Brightness) => {
                    needs.brightness = true;
                    if needs.brightness_device.is_none() {
                        needs.brightness_device = module.device.clone();
                    }
                }
                Some(Gpu) => {
                    needs.gpu = true;
                    if needs.gpu_device.is_none() {
                        needs.gpu_device = module.device.clone();
                    }
                }
                Some(CpuFreq) => needs.cpu_freq = true,
                None => {
                    if module.kind == ModuleKind::Privacy
                        || module
                            .source
                            .as_deref()
                            .is_some_and(|s| s.starts_with("privacy."))
                    {
                        needs.privacy = true;
                    }
                }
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
    battery_key: Option<(String, String)>,
    backlight: Option<(String, PathBuf)>,
    gpu: Option<(String, PathBuf)>,
    /// Negative-cache deadlines: absent hardware is rescanned at most
    /// once a minute instead of every slow tick forever.
    thermal_retry: Option<std::time::Instant>,
    battery_retry: Option<std::time::Instant>,
    backlight_retry: Option<std::time::Instant>,
    gpu_retry: Option<std::time::Instant>,
    pub(crate) sensors: crate::config::SensorsConfig,
}

/// How long a failed hardware scan is remembered before rescanning.
const SCAN_RETRY: Duration = Duration::from_secs(60);

fn retry_pending(retry: Option<std::time::Instant>) -> bool {
    retry.is_some_and(|at| std::time::Instant::now() < at)
}

impl MetricPaths {
    pub(crate) fn with_sensors(sensors: crate::config::SensorsConfig) -> Self {
        Self {
            sensors,
            ..Default::default()
        }
    }
}

/// Slow metrics are refreshed at this cadence, in ticks.
const SLOW_METRIC_TICKS: u64 = 10;
/// RAM changes less often than CPU but more often than hardware sensors.
const RAM_METRIC_TICKS: u64 = 2;

/// Returns the event-loop tick period for the configured modules.
/// Minute-precision clocks alone tick once a minute (aligned to the
/// wall-clock minute by the runtime loop); second-precision clocks
/// and fast metrics keep the 1s tick; anything else idles at 5s.
pub(crate) fn tick_interval(modules: &[ModuleConfig]) -> Duration {
    let mut minute_clock = false;
    for module in modules {
        let is_clock =
            module.kind == ModuleKind::Clock || module.source.as_deref() == Some("clock");
        if is_clock {
            let fmt = module.text_format();
            if fmt.contains("%S") || fmt.contains("%T") {
                return Duration::from_secs(1);
            }
            minute_clock = true;
            continue;
        }
        if matches!(
            module.kind,
            ModuleKind::Cpu
                | ModuleKind::Ram
                | ModuleKind::Temp
                | ModuleKind::Storage
                | ModuleKind::Battery
                | ModuleKind::Custom
        ) || module.source.is_some()
        {
            return Duration::from_secs(1);
        }
    }
    if minute_clock {
        Duration::from_secs(60)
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
    let current = if needs.cpu {
        cpu_sample(&paths.sensors.proc_stat)
    } else {
        None
    };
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
            memory_percent_now(&paths.sensors.proc_meminfo).map(u32::from)
        } else {
            previous.ram
        },
        temp: if !needs.temp {
            None
        } else if tick.is_multiple_of(SLOW_METRIC_TICKS) || tick == 1 {
            temperature_celsius(paths)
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
            battery_percent(paths, &needs).map(u32::from)
        } else {
            previous.battery
        },
        brightness: if !needs.brightness {
            None
        } else if tick.is_multiple_of(SLOW_METRIC_TICKS) || tick == 1 {
            brightness_percent(paths, &needs)
        } else {
            previous.brightness
        },
        gpu: if !needs.gpu {
            None
        } else if tick.is_multiple_of(SLOW_METRIC_TICKS) || tick == 1 {
            gpu_percent(paths, &needs)
        } else {
            previous.gpu
        },
        cpu_freq: if !needs.cpu_freq {
            None
        } else if tick.is_multiple_of(SLOW_METRIC_TICKS) || tick == 1 {
            cpu_freq_mhz(&paths.sensors.cpu_freq_path)
        } else {
            previous.cpu_freq
        },
        privacy_camera: if !needs.privacy {
            false
        } else if tick.is_multiple_of(SLOW_METRIC_TICKS) || tick == 1 {
            camera_in_use()
        } else {
            previous.privacy_camera
        },
    }
}

/// Samples total and idle CPU jiffies from the aggregate `/proc/stat` line.
///
/// Fields are `user nice system idle iowait irq softirq steal ...`. Only the
/// first eight are summed so guest time is not counted twice. Idle includes
/// `idle` and `iowait`.
pub(crate) fn cpu_sample(path: &str) -> Option<(u64, u64)> {
    let mut line = String::new();
    BufReader::new(File::open(path).ok()?)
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
fn temperature_celsius(paths: &mut MetricPaths) -> Option<u32> {
    if let Some(zones) = paths.thermal.as_ref() {
        if let Some(degrees) = read_thermal(zones) {
            return Some(degrees);
        }
        paths.thermal = None;
    }
    if retry_pending(paths.thermal_retry) {
        return None;
    }
    let Some(zones) = scan_thermal_zones(&paths.sensors.thermal_dir) else {
        paths.thermal_retry = Some(std::time::Instant::now() + SCAN_RETRY);
        return None;
    };
    let degrees = read_thermal(&zones);
    paths.thermal = Some(zones);
    paths.thermal_retry = None;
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
fn scan_thermal_zones(root: &str) -> Option<Vec<(PathBuf, bool)>> {
    let entries = fs::read_dir(root).ok()?;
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

/// Returns the battery charge percentage for the configured scope/device.
fn battery_percent(paths: &mut MetricPaths, needs: &MetricNeeds) -> Option<u8> {
    let key = (
        needs.battery_scope.clone(),
        needs.battery_device.clone().unwrap_or_default(),
    );
    if paths.battery_key.as_ref() == Some(&key)
        && let Some(path) = paths.battery.as_ref()
        && let Some(capacity) = read_battery(path)
    {
        return Some(capacity);
    }
    if retry_pending(paths.battery_retry) {
        return None;
    }
    let Some(path) = scan_battery(
        &paths.sensors.power_supply_dir,
        &needs.battery_scope,
        needs.battery_device.as_deref(),
    ) else {
        paths.battery_retry = Some(std::time::Instant::now() + SCAN_RETRY);
        return None;
    };
    paths.battery_retry = None;
    let capacity = read_battery(&path);
    paths.battery = Some(path);
    paths.battery_key = Some(key);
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

/// Resolves a battery by scope/device under the configured power-supply root.
fn scan_battery(root: &str, scope: &str, device: Option<&str>) -> Option<PathBuf> {
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = device
            && path.file_name().is_none_or(|n| n != name)
        {
            continue;
        }
        let is_battery =
            fs::read_to_string(path.join("type")).is_ok_and(|kind| kind.trim() == "Battery");
        if !is_battery && device.is_none() {
            continue;
        }
        let is_system = fs::read_to_string(path.join("scope"))
            .map(|scope| scope.trim() == "System")
            .unwrap_or(true);
        let scope_ok = match scope {
            "any" => true,
            "device" => !is_system,
            _ => is_system,
        };
        if scope_ok && path.join("capacity").exists() {
            return Some(path);
        }
    }
    None
}

/// Returns backlight brightness as a rounded percentage for the configured
/// device (first found when unset).
fn brightness_percent(paths: &mut MetricPaths, needs: &MetricNeeds) -> Option<u32> {
    let path = resolve_backlight(paths, needs.brightness_device.as_deref())?;
    read_brightness(&path)
}

fn read_brightness(path: &Path) -> Option<u32> {
    let current: u32 = fs::read_to_string(path.join("brightness"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let max: u32 = fs::read_to_string(path.join("max_brightness"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if max == 0 {
        return None;
    }
    Some(((current as u64 * 100 + max as u64 / 2) / max as u64).min(100) as u32)
}

/// Current backlight state: (device name, current raw, max raw).
pub(crate) fn backlight_state(
    paths: &mut MetricPaths,
    device: Option<&str>,
) -> Option<(String, u32, u32)> {
    let path = resolve_backlight(paths, device)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let current: u32 = fs::read_to_string(path.join("brightness"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let max: u32 = fs::read_to_string(path.join("max_brightness"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some((name, current, max))
}

/// Adjusts backlight brightness by `delta` percent (writes sysfs when
/// permitted) and returns the new percentage.
pub(crate) fn adjust_brightness(
    paths: &mut MetricPaths,
    device: Option<&str>,
    delta: i32,
) -> Option<u32> {
    let path = resolve_backlight(paths, device)?;
    let current: u32 = fs::read_to_string(path.join("brightness"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let max: u32 = fs::read_to_string(path.join("max_brightness"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if max == 0 {
        return None;
    }
    let pct = ((current as u64 * 100 + max as u64 / 2) / max as u64) as i32;
    let new_pct = (pct + delta).clamp(0, 100);
    let new_raw = (new_pct as u64 * max as u64 / 100) as u32;
    fs::write(path.join("brightness"), new_raw.to_string()).ok()?;
    Some(new_pct as u32)
}

/// Resolves a backlight device (by name when given) under the configured root.
fn scan_backlight(root: &str, device: Option<&str>) -> Option<PathBuf> {
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = device
            && path.file_name().is_none_or(|n| n != name)
        {
            continue;
        }
        if path.join("brightness").exists() && path.join("max_brightness").exists() {
            return Some(path);
        }
    }
    None
}

fn resolve_backlight(paths: &mut MetricPaths, device: Option<&str>) -> Option<PathBuf> {
    let want = device.unwrap_or_default().to_string();
    if let Some((name, path)) = &paths.backlight
        && *name == want
        && read_brightness(path).is_some()
    {
        return Some(path.clone());
    }
    if retry_pending(paths.backlight_retry) {
        return None;
    }
    let Some(path) = scan_backlight(&paths.sensors.backlight_dir, device) else {
        paths.backlight_retry = Some(std::time::Instant::now() + SCAN_RETRY);
        return None;
    };
    paths.backlight_retry = None;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    paths.backlight = Some((name, path.clone()));
    Some(path)
}

/// GPU busy percent from the first AMD DRM card exposing
/// `gpu_busy_percent` (other vendors report None; use `exec:` there).
fn gpu_percent(paths: &mut MetricPaths, needs: &MetricNeeds) -> Option<u32> {
    let want = needs.gpu_device.clone().unwrap_or_default();
    let path = match &paths.gpu {
        Some((name, p)) if *name == want => p.clone(),
        _ => {
            if retry_pending(paths.gpu_retry) {
                return None;
            }
            let Some(found) = scan_gpu(&paths.sensors.drm_dir, needs.gpu_device.as_deref()) else {
                paths.gpu_retry = Some(std::time::Instant::now() + SCAN_RETRY);
                return None;
            };
            paths.gpu_retry = None;
            let name = found
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            paths.gpu = Some((name, found.clone()));
            found
        }
    };
    fs::read_to_string(path.join("gpu_busy_percent"))
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
        .map(|v| v.min(100))
}

fn scan_gpu(root: &str, device: Option<&str>) -> Option<PathBuf> {
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = device
            && path.file_name().is_none_or(|n| n != name)
        {
            continue;
        }
        let dev = path.join("device");
        if dev.join("gpu_busy_percent").exists() {
            return Some(dev);
        }
    }
    None
}

/// Current CPU frequency in MHz from the configured cpufreq path.
fn cpu_freq_mhz(path: &str) -> Option<u32> {
    let khz: u32 = fs::read_to_string(path).ok()?.trim().parse().ok()?;
    Some((khz + 500) / 1000)
}

/// True when any process holds a `/dev/video*` device open. Bounded scan;
/// runs only on the slow tick when a privacy module exists.
fn camera_in_use() -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    let mut checked = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        checked += 1;
        if checked > 1024 {
            break;
        }
        let Ok(fds) = fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = fd.path().read_link()
                && target.to_string_lossy().starts_with("/dev/video")
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn tick_interval_follows_configured_modules() {
        let clock: ModuleConfig = toml::from_str("zone=\"center\"\ntype=\"clock\"").unwrap();
        assert_eq!(tick_interval(&[clock]), Duration::from_secs(1));

        // Minute-precision clock alone ticks once a minute.
        let minute: ModuleConfig =
            toml::from_str("zone=\"center\"\ntype=\"clock\"\nformat=\"%H:%M\"").unwrap();
        assert_eq!(
            tick_interval(std::slice::from_ref(&minute)),
            Duration::from_secs(60)
        );

        // ...but a fast metric alongside keeps the 1s tick.
        let cpu: ModuleConfig = toml::from_str("zone=\"left\"\ntype=\"cpu\"").unwrap();
        assert_eq!(tick_interval(&[minute, cpu]), Duration::from_secs(1));

        let text: ModuleConfig = toml::from_str("zone=\"left\"\ntype=\"text\"").unwrap();
        assert_eq!(tick_interval(&[text]), Duration::from_secs(5));
    }

    #[test]
    fn clock_format_uses_strftime() {
        let value = format_clock_with("%H:%M:%S", "--:--:--");
        assert_eq!(value.len(), 8);
        assert!(value.as_bytes()[2] == b':' && value.as_bytes()[5] == b':');
        assert_eq!(format_clock_with("%H:%M", "--:--:--").len(), 5);
        assert_eq!(format_clock_with("", "--:--:--"), "");
    }

    #[test]
    fn generic_system_sources_request_their_metrics() {
        let module: ModuleConfig = toml::from_str("zone='left'\nsource='sys.cpu'\n").unwrap();
        let needs = MetricNeeds::from_modules(&[module]);
        assert!(needs.cpu);
        assert!(!needs.ram);
    }
}
