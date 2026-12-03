//! Clock, system metrics, and Hyprland workspace label.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

/// Workspace name and focused window, refreshed off the UI thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceInfo {
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) class: String,
}

/// Samples the Hyprland label on a worker thread so IPC never blocks the UI.
pub(crate) struct WorkspaceMonitor {
    label: Arc<Mutex<WorkspaceInfo>>,
    _thread: JoinHandle<()>,
}

impl WorkspaceMonitor {
    pub(crate) fn start() -> Self {
        let label = Arc::new(Mutex::new(workspace_status()));
        let shared = Arc::clone(&label);

        let worker = thread::spawn(move || workspace_loop(shared));

        Self {
            label,
            _thread: worker,
        }
    }

    pub(crate) fn snapshot(&self) -> WorkspaceInfo {
        self.label
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// Follows Hyprland events and refreshes only when the label can change.
///
/// The event socket avoids two polled queries per second. When it is not
/// available, fall back to the previous once-per-second poll.
fn workspace_loop(shared: Arc<Mutex<WorkspaceInfo>>) {
    loop {
        if let Some(stream) =
            hypr_socket(".socket2.sock").and_then(|path| UnixStream::connect(path).ok())
        {
            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if relevant_event(&line) {
                    refresh_label(&shared);
                }
            }
        } else {
            thread::sleep(Duration::from_secs(1));
            refresh_label(&shared);
        }

        // A closed event socket reconnects without spinning.
        thread::sleep(Duration::from_millis(500));
    }
}

fn refresh_label(shared: &Mutex<WorkspaceInfo>) {
    let next = workspace_status();
    let mut current = shared.lock().unwrap_or_else(|error| error.into_inner());
    if *current != next {
        *current = next;
    }
}

/// Returns true for Hyprland events that change the workspace label.
fn relevant_event(line: &str) -> bool {
    line.starts_with("workspace>>")
        || line.starts_with("activewindow>>")
        || line.starts_with("windowtitle>>")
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

/// Samples every system metric. CPU needs the previous counter sample.
pub(crate) fn sample_metrics(cpu_prev: &mut Option<(u64, u64)>) -> SystemMetrics {
    let current = cpu_sample();
    let cpu = match (*cpu_prev, current) {
        (Some(previous), Some(current)) => cpu_percent(previous, current).map(u32::from),
        _ => None,
    };
    *cpu_prev = current;

    SystemMetrics {
        cpu,
        ram: memory_percent_now().map(u32::from),
        temp: temperature_celsius(),
        storage: storage_percent().map(u32::from),
        battery: battery_percent().map(u32::from),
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
fn temperature_celsius() -> Option<u32> {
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
fn battery_percent() -> Option<u8> {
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
    stream.read_to_string(&mut response).ok()?;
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

    let (title, class) = hypr_json("j/activewindow")
        .map(|json| {
            (
                json_string(&json, "title").unwrap_or_default(),
                json_string(&json, "class").unwrap_or_default(),
            )
        })
        .unwrap_or_default();

    let class = clean_label(&class, 48);
    let title = {
        let title = clean_label(&title, 64);
        if title.is_empty() {
            class.clone()
        } else {
            title
        }
    };

    WorkspaceInfo { name, title, class }
}

/// Uppercases text, removes control characters, and caps the character count.
///
/// Non-ASCII text is kept; the measured text renderer handles shaping and
/// width-based truncation.
pub(crate) fn clean_label(text: &str, max_chars: usize) -> String {
    text.to_uppercase()
        .chars()
        .filter(|character| !character.is_control())
        .take(max_chars)
        .collect()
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
    fn clean_label_uppercases_and_keeps_unicode() {
        assert_eq!(clean_label("Geometry Dash", 18), "GEOMETRY DASH");
        assert_eq!(clean_label("A😀B", 10), "A😀B");
        assert_eq!(clean_label("Grüße", 10), "GRÜSSE");
        assert_eq!(clean_label("abcdef", 3), "ABC");
        assert_eq!(clean_label("line\nbreak", 20), "LINEBREAK");
    }

    #[test]
    fn workspace_events_filter_irrelevant_lines() {
        assert!(relevant_event("workspace>>2"));
        assert!(relevant_event("activewindow>>foot,Terminal"));
        assert!(relevant_event("windowtitle>>Terminal"));
        assert!(!relevant_event("focusedmon>>DP-1,1"));
        assert!(!relevant_event(""));
    }

    #[test]
    fn clock_format_uses_strftime() {
        let value = format_clock("%H:%M:%S");
        assert_eq!(value.len(), 8);
        assert!(value.as_bytes()[2] == b':' && value.as_bytes()[5] == b':');
        assert_eq!(format_clock("%H:%M").len(), 5);
        assert_eq!(format_clock(""), "");
    }
}
