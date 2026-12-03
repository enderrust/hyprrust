//! System metrics and clock sampled on the one-second tick.

use std::fs::{self};

/// Returns the current local wall-clock time as `HH:MM:SS`.
///
/// Uses libc directly to avoid a date/time crate. If `localtime_r` fails,
/// returns a fixed placeholder so the bar keeps rendering.
pub(crate) fn local_clock() -> String {
    unsafe {
        let mut timestamp: libc::time_t = 0;
        libc::time(&mut timestamp);

        let mut local: libc::tm = std::mem::zeroed();

        if libc::localtime_r(&timestamp, &mut local).is_null() {
            return "--:--:--".to_string();
        }

        format!(
            "{:02}:{:02}:{:02}",
            local.tm_hour, local.tm_min, local.tm_sec
        )
    }
}

/// Reads `/proc/meminfo` and returns used memory as a percentage.
///
/// Used memory is `MemTotal - MemAvailable`, matching what tools such as
/// `free` report as used memory. Any read or parse failure returns `None` so
/// the bar can show `R--` instead of terminating.
pub(crate) fn memory_percent_now() -> Option<u8> {
    let contents = fs::read_to_string("/proc/meminfo").ok()?;
    let (total, available) = parse_meminfo(&contents)?;
    memory_percent(total, available)
}

/// Extracts `MemTotal` and `MemAvailable` from `/proc/meminfo` text.
///
/// Both values are in the same unit (kB), so their ratio is unit-independent.
/// Returns `None` if either key is missing or has a non-numeric value.
pub(crate) fn parse_meminfo(contents: &str) -> Option<(u64, u64)> {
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
    }

    Some((total?, available?))
}

/// Computes rounded used-memory percentage, clamped to `0..=100`.
pub(crate) fn memory_percent(total: u64, available: u64) -> Option<u8> {
    if total == 0 {
        return None;
    }

    let used = total.saturating_sub(available);
    let percent = (used as u128 * 100 + (total as u128) / 2) / total as u128;
    Some(percent.min(100) as u8)
}

/// Returns the bar's right-hand metric group: CPU, RAM, temperature, storage,
/// and battery, for example `C12 R55 T56 S68 B--`.
///
/// CPU is a percentage derived from the change since the previous sample. The
/// first sample has no baseline, so CPU shows `--` until the second tick. Any
/// unavailable metric also shows `--` and never stops the bar.
pub(crate) fn system_status(cpu_prev: &mut Option<(u64, u64)>) -> String {
    let current = cpu_sample();
    let cpu = match (*cpu_prev, current) {
        (Some(previous), Some(current)) => cpu_percent(previous, current).map(u32::from),
        _ => None,
    };
    *cpu_prev = current;

    metric_group(
        cpu,
        memory_percent_now().map(u32::from),
        temperature_celsius(),
        storage_percent().map(u32::from),
        battery_percent().map(u32::from),
    )
}

/// Formats the right-hand metric group.
///
/// The battery slot is omitted when no system battery exists, so a desktop
/// does not show a permanent `B--`.
pub(crate) fn metric_group(
    cpu: Option<u32>,
    ram: Option<u32>,
    temperature: Option<u32>,
    storage: Option<u32>,
    battery: Option<u32>,
) -> String {
    let mut parts = vec![
        metric('C', cpu),
        metric('R', ram),
        metric('T', temperature),
        metric('S', storage),
    ];

    if battery.is_some() {
        parts.push(metric('B', battery));
    }

    parts.join(" ")
}

/// Formats one metric as a label plus value, or `--` when the value is absent.
pub(crate) fn metric(label: char, value: Option<u32>) -> String {
    match value {
        Some(value) => format!("{label}{value}"),
        None => format!("{label}--"),
    }
}

/// Samples total and idle CPU jiffies from the aggregate `/proc/stat` line.
///
/// Fields are `user nice system idle iowait irq softirq steal ...`. Only the
/// first eight are summed so guest time is not counted twice. Idle includes
/// `idle` and `iowait`.
pub(crate) fn cpu_sample() -> Option<(u64, u64)> {
    let contents = fs::read_to_string("/proc/stat").ok()?;
    let mut fields = contents.lines().next()?.split_whitespace();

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
pub(crate) fn cpu_percent(previous: (u64, u64), current: (u64, u64)) -> Option<u8> {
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
pub(crate) fn temperature_celsius() -> Option<u32> {
    let entries = fs::read_dir("/sys/class/thermal").ok()?;
    let mut preferred = None;
    let mut hottest = None;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(raw) = fs::read_to_string(path.join("temp")) else {
            continue;
        };
        let Ok(millidegrees) = raw.trim().parse::<i64>() else {
            continue;
        };

        let degrees = (millidegrees / 1000).max(0) as u32;
        hottest = Some(hottest.map_or(degrees, |best: u32| best.max(degrees)));

        let kind = fs::read_to_string(path.join("type")).unwrap_or_default();
        let kind = kind.trim().to_ascii_lowercase();

        if kind == "x86_pkg_temp" || kind == "k10temp" || kind.contains("cpu") {
            preferred = Some(preferred.map_or(degrees, |best: u32| best.max(degrees)));
        }
    }

    preferred.or(hottest)
}

/// Returns rounded used space on `/` as a percentage.
///
/// Uses `statvfs` directly so no `df` process is spawned. Reserved blocks are
/// counted as used because they are unavailable to normal writes.
pub(crate) fn storage_percent() -> Option<u8> {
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
pub(crate) fn battery_percent() -> Option<u8> {
    let entries = fs::read_dir("/sys/class/power_supply").ok()?;

    for entry in entries.flatten() {
        let path = entry.path();

        let is_battery =
            fs::read_to_string(path.join("type")).is_ok_and(|kind| kind.trim() == "Battery");
        if !is_battery {
            continue;
        }

        let is_system =
            fs::read_to_string(path.join("scope")).is_ok_and(|scope| scope.trim() == "System");
        if !is_system {
            continue;
        }

        if let Ok(capacity) = fs::read_to_string(path.join("capacity"))
            && let Ok(capacity) = capacity.trim().parse::<u8>()
        {
            return Some(capacity.min(100));
        }
    }

    None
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
    fn metric_formats_value_or_placeholder() {
        assert_eq!(metric('C', Some(12)), "C12");
        assert_eq!(metric('B', None), "B--");
    }

    #[test]
    fn metric_group_omits_missing_battery() {
        assert_eq!(
            metric_group(Some(1), Some(2), Some(3), Some(4), None),
            "C1 R2 T3 S4"
        );
        assert_eq!(
            metric_group(Some(1), None, Some(3), Some(4), Some(5)),
            "C1 R-- T3 S4 B5"
        );
    }
}
