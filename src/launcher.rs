//! Application launcher: scans XDG `.desktop` files, filters by query,
//! and spawns the selected entry directly (no shell).

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

use crate::{config::PopupConfig, state::State};

const DEFAULT_MAX_ENTRIES: usize = 512;
const DEFAULT_MAX_QUERY_CHARS: usize = 64;
const DEFAULT_RESCAN_SECS: u64 = 30;

#[derive(Clone, Debug, Default)]
pub(crate) struct AppEntry {
    pub(crate) name: String,
    /// `.desktop` `Icon=` value (themed name or absolute path).
    pub(crate) icon: String,
    /// Lowercased search fields, computed once at scan time so
    /// per-keystroke filtering does not re-lowercase every entry.
    name_lc: String,
    generic_lc: String,
    keywords_lc: String,
    argv: Vec<String>,
    terminal: bool,
}

/// Launcher state kept on `State`: the scanned catalogue, the typed
/// query, the currently displayed (filtered) row labels, and the
/// resolved popup settings (all config-driven, defaults applied).
#[derive(Clone, Debug)]
pub(crate) struct LauncherState {
    pub(crate) all: Vec<AppEntry>,
    pub(crate) query: String,
    pub(crate) rows: Vec<String>,
    terminal: Option<String>,
    terminal_template: Option<String>,
    prompt: String,
    placeholder: String,
    max_entries: usize,
    rescan_secs: u64,
    max_query_chars: usize,
    rows_cap: usize,
    scanned_at: Option<Instant>,
    dir_mtimes: Vec<(PathBuf, Option<SystemTime>)>,
    /// IME composition text shown after the query (not part of it).
    preedit: String,
}

impl Default for LauncherState {
    fn default() -> Self {
        Self {
            all: Vec::new(),
            query: String::new(),
            rows: Vec::new(),
            terminal: None,
            terminal_template: None,
            prompt: "> ".to_string(),
            placeholder: "type to search".to_string(),
            max_entries: DEFAULT_MAX_ENTRIES,
            rescan_secs: DEFAULT_RESCAN_SECS,
            max_query_chars: DEFAULT_MAX_QUERY_CHARS,
            rows_cap: usize::MAX,
            scanned_at: None,
            dir_mtimes: Vec::new(),
            preedit: String::new(),
        }
    }
}

impl LauncherState {
    /// Applies popup settings (`None` spec = built-in defaults).
    pub(crate) fn configure(&mut self, spec: Option<&PopupConfig>, fallback_max_rows: usize) {
        // Stored rows (header + entries) never exceed the drawn cap.
        self.rows_cap = spec.map_or(fallback_max_rows, |s| s.panel.max_rows) + 1;
        self.terminal = spec
            .and_then(|s| s.terminal.clone())
            .filter(|t| !t.trim().is_empty());
        self.terminal_template = spec
            .and_then(|s| s.terminal_template.clone())
            .filter(|t| !t.trim().is_empty());
        self.prompt = spec
            .and_then(|s| s.search_prompt.clone())
            .unwrap_or_else(|| "> ".to_string());
        self.placeholder = spec
            .and_then(|s| s.search_placeholder.clone())
            .unwrap_or_else(|| "type to search".to_string());
        self.max_entries = spec.and_then(|s| s.max_apps).unwrap_or(DEFAULT_MAX_ENTRIES);
        self.rescan_secs = spec
            .and_then(|s| s.rescan_secs)
            .unwrap_or(DEFAULT_RESCAN_SECS);
        self.max_query_chars = spec
            .and_then(|s| s.max_query_chars)
            .unwrap_or(DEFAULT_MAX_QUERY_CHARS);
    }

    /// Rescans when any applications directory changed mtime (or the
    /// catalogue was never scanned). `rescan_secs` only forces a rescan
    /// when directory mtimes are unavailable, so merely reopening the
    /// launcher after a quiet period does not re-read every file.
    pub(crate) fn refresh(&mut self, clear_query: bool) {
        let dirs = app_dirs();
        let mtime_unknown = self.dir_mtimes.iter().any(|(_, mtime)| mtime.is_none());
        let stale = mtime_unknown
            && self
                .scanned_at
                .is_some_and(|t| t.elapsed().as_secs() >= self.rescan_secs);
        let changed = dirs.iter().any(|dir| {
            let now = dir_mtime(dir);
            !self
                .dir_mtimes
                .iter()
                .any(|(path, mtime)| path == dir && *mtime == now)
        });
        if stale || changed || self.scanned_at.is_none() {
            self.all = scan_apps(&dirs, self.max_entries);
            self.dir_mtimes = dirs.iter().map(|d| (d.clone(), dir_mtime(d))).collect();
            self.scanned_at = Some(Instant::now());
        }
        if clear_query {
            self.query.clear();
            self.preedit.clear();
        }
        self.rebuild_rows();
    }

    /// Shows IME composition text after the query (display only).
    pub(crate) fn set_preedit(&mut self, text: &str) {
        if self.preedit == text {
            return;
        }
        self.preedit = text.to_string();
        self.rebuild_rows();
    }

    fn rebuild_rows(&mut self) {
        // Row 0 is the search header showing the live query; real
        // entries start at row 1.
        let shown = if self.query.is_empty() && self.preedit.is_empty() {
            self.placeholder.clone()
        } else {
            format!("{}{}", self.query, self.preedit)
        };
        let header = format!("{}{}", self.prompt, shown);
        self.rows = std::iter::once(header)
            .chain(
                filter_apps(&self.all, &self.query)
                    .iter()
                    .map(|entry| entry.name.clone()),
            )
            .take(self.rows_cap)
            .collect();
    }
}

/// Pushes one typed character (or applies backspace on `None` via
/// `pop`) into the query and rebuilds rows. Returns true when the
/// query changed.
pub(crate) fn type_char(state: &mut State, ch: Option<char>) -> bool {
    let launcher = &mut state.launcher;
    match ch {
        Some(c) => {
            if launcher.query.chars().count() >= launcher.max_query_chars {
                return false;
            }
            launcher.query.push(c);
        }
        None => {
            if launcher.query.pop().is_none() {
                return false;
            }
        }
    }
    launcher.rebuild_rows();
    state.panel.selected_row = usize::from(launcher.rows.len() > 1);
    state.panel.panel_dirty = true;
    crate::panel::resize_panel(state);
    true
}

/// Launches the entry shown at `row` in the current filter, if any.
/// Row 0 is the search header and never launches.
pub(crate) fn activate(state: &State, row: usize) -> bool {
    let Some(entry) = row.checked_sub(1).and_then(|index| {
        filter_apps(&state.launcher.all, &state.launcher.query)
            .get(index)
            .copied()
    }) else {
        return false;
    };
    launch(
        entry,
        &state.launcher.terminal,
        state.launcher.terminal_template.as_deref(),
    );
    true
}

/// Thumbnail icons aligned with launcher rows (row 0 is the search
/// header and never has one): each visible entry's `Icon=` resolved
/// to a tinted mask pixmap for the panel thumbnail column. Bounded
/// by the same rows cap the labels use.
pub(crate) fn row_thumbs(
    state: &mut State,
    pixel_size: u32,
    tint: crate::config::Color,
) -> Vec<Option<crate::metrics::TrayIcon>> {
    let cap = state.launcher.rows_cap;
    let entries = filter_apps(&state.launcher.all, &state.launcher.query);
    let mut out = vec![None];
    for entry in entries.iter().take(cap.saturating_sub(1)) {
        let thumb = if entry.icon.is_empty() {
            None
        } else {
            state
                .text
                .icon_image(&entry.icon, pixel_size)
                .map(|image| crate::metrics::TrayIcon {
                    service: String::new(),
                    title: entry.name.clone(),
                    width: image.width,
                    height: image.height,
                    // Symbolic/line-art icons follow the panel tint;
                    // full-color app icons keep their own palette.
                    rgba: std::rc::Rc::new(if image.tintable {
                        crate::icon::tinted_image(&image, tint)
                    } else {
                        image.rgba.clone()
                    }),
                })
        };
        out.push(thumb);
    }
    out
}

/// Shell-joins argv with single-quote escaping for template commands.
fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@%_+=:,./-".contains(&b))
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Terminal program for `Terminal=true` entries, in priority order:
/// popup `terminal` config, `$TERMINAL` (first word is the program,
/// rest are prefix args), else the first `-e`-capable terminal on PATH.
fn terminal_program(configured: Option<&str>) -> (String, Vec<String>) {
    let words = configured
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("TERMINAL")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });
    if let Some(words) = words {
        let mut words = words.split_whitespace();
        let program = words.next().unwrap_or("xterm").to_string();
        return (program, words.map(str::to_string).collect());
    }
    for candidate in ["xterm", "alacritty", "kitty"] {
        if try_exec_resolves(candidate) {
            return (candidate.to_string(), Vec::new());
        }
    }
    ("xterm".to_string(), Vec::new())
}

fn launch(entry: &AppEntry, terminal_config: &Option<String>, template: Option<&str>) {
    // A terminal template (`wezterm start {cmd}`) replaces the `-e`
    // convention entirely; the command line runs through the shell.
    if entry.terminal
        && let Some(template) = template.filter(|t| t.contains("{cmd}"))
    {
        let cmdline = template.replace("{cmd}", &shell_join(&entry.argv));
        crate::actions::spawn_shell(&cmdline);
        return;
    }
    let Some((program, args)) = entry.argv.split_first() else {
        return;
    };
    let mut command = if entry.terminal {
        let (terminal, prefix) = terminal_program(terminal_config.as_deref());
        let mut cmd = std::process::Command::new(terminal);
        cmd.args(prefix).arg("-e").arg(program).args(args);
        cmd
    } else {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args);
        cmd
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::actions::spawn_detached(command);
}

/// Maps a raw evdev keycode (what wl_keyboard delivers) to a
/// lowercase ASCII char for launcher typing, or `None` when the key
/// is not printable here.
pub(crate) fn key_char(key: u32) -> Option<char> {
    Some(match key {
        16 => 'q',
        17 => 'w',
        18 => 'e',
        19 => 'r',
        20 => 't',
        21 => 'y',
        22 => 'u',
        23 => 'i',
        24 => 'o',
        25 => 'p',
        30 => 'a',
        31 => 's',
        32 => 'd',
        33 => 'f',
        34 => 'g',
        35 => 'h',
        36 => 'j',
        37 => 'k',
        38 => 'l',
        44 => 'z',
        45 => 'x',
        46 => 'c',
        47 => 'v',
        48 => 'b',
        49 => 'n',
        50 => 'm',
        2..=11 => (b'0' + ((key - 1) % 10) as u8) as char, // 1..9 then 0
        12 => '-',
        13 => '=',
        26 => '[',
        27 => ']',
        39 => ';',
        40 => '\'',
        41 => '`',
        43 => '\\',
        51 => ',',
        52 => '.',
        53 => '/',
        57 => ' ',
        _ => return None,
    })
}

fn app_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push = |path: PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    if let Some(home) = data_home {
        push(home.join("applications"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for dir in data_dirs.split(':') {
        if !dir.is_empty() {
            push(PathBuf::from(dir).join("applications"));
        }
    }
    dirs
}

fn dir_mtime(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

fn scan_apps(dirs: &[PathBuf], max_entries: usize) -> Vec<AppEntry> {
    let mut seen_files: HashSet<String> = HashSet::new();
    let mut entries = Vec::new();
    for dir in dirs {
        let Ok(read) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = read
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "desktop"))
            .collect();
        paths.sort();
        for path in paths {
            if entries.len() >= max_entries {
                break;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if seen_files.contains(file_name) {
                continue; // an earlier directory already provided this file
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            // Only mark seen after a successful parse: a NoDisplay or
            // broken file in an early directory must not shadow a
            // valid same-name file in a later directory.
            if let Some(entry) = parse_desktop(&text) {
                seen_files.insert(file_name.to_string());
                entries.push(entry);
            }
        }
        if entries.len() >= max_entries {
            break;
        }
    }
    entries.sort_by_key(|e| e.name.to_lowercase());
    entries
}

/// Parses one `.desktop` file. Returns `None` for entries the launcher
/// must not show (hidden, NoDisplay, missing Name/Exec, TryExec absent).
fn parse_desktop(text: &str) -> Option<AppEntry> {
    let mut name: Option<String> = None;
    let mut localized_name: Option<String> = None;
    let mut generic = String::new();
    let mut keywords = String::new();
    let mut exec: Option<String> = None;
    let mut try_exec: Option<String> = None;
    let mut icon = String::new();
    let mut terminal = false;
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Name" => name = Some(value.to_string()),
            // Localized fallback (Name[en_US]=...): first one wins when
            // no plain Name exists.
            k if k.starts_with("Name[") => {
                localized_name.get_or_insert_with(|| value.to_string());
            }
            "GenericName" => generic = value.to_string(),
            "Keywords" => keywords = value.replace(';', " "),
            "Exec" => exec = Some(value.to_string()),
            "Icon" => icon = value.to_string(),
            "TryExec" => try_exec = Some(value.to_string()),
            "Terminal" => terminal = value.eq_ignore_ascii_case("true"),
            "NoDisplay" | "Hidden" if value.eq_ignore_ascii_case("true") => return None,
            _ => {}
        }
    }
    let name = name
        .filter(|n| !n.is_empty())
        .or_else(|| localized_name.filter(|n| !n.is_empty()))?;
    let exec = exec.filter(|e| !e.trim().is_empty())?;
    if let Some(try_exec) = try_exec
        && !try_exec.is_empty()
        && !try_exec_resolves(&try_exec)
    {
        return None;
    }
    let argv = tokenize_exec(&exec);
    if argv.is_empty() {
        return None;
    }
    Some(AppEntry {
        name_lc: name.to_lowercase(),
        keywords_lc: keywords.to_lowercase(),
        generic_lc: generic.to_lowercase(),
        name,
        icon,
        argv,
        terminal,
    })
}

fn try_exec_resolves(try_exec: &str) -> bool {
    if try_exec.contains('/') {
        return Path::new(try_exec).exists();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(try_exec).exists()))
        .unwrap_or(false)
}

/// Splits an `Exec` value respecting double quotes, dropping desktop
/// field codes (`%f`, `%U`, `%i`, ...) and unescaping `%%` to `%`.
pub(crate) fn tokenize_exec(exec: &str) -> Vec<String> {
    const FIELD_CODES: [&str; 13] = [
        "%f", "%F", "%u", "%U", "%d", "%D", "%n", "%N", "%i", "%c", "%k", "%v", "%m",
    ];
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = exec.chars().peekable();
    let mut has_token = false;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                has_token = true;
            }
            '\\' if quoted && chars.peek().is_some() => {
                current.push(chars.next().unwrap());
                has_token = true;
            }
            c if c.is_whitespace() && !quoted => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            _ => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        tokens.push(current);
    }
    tokens
        .into_iter()
        .filter(|t| !FIELD_CODES.contains(&t.as_str()))
        .map(|t| t.replace("%%", "%"))
        .filter(|t| !t.is_empty())
        .collect()
}

/// Fuzzy subsequence score: every query char must appear in order in
/// `text` (both already lowercased). Match = 1pt, plus 3pt when the
/// match is consecutive with the previous one or starts a word
/// (first char or after a non-alphanumeric). `None` when not a
/// subsequence. Deterministic; higher is better.
fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    let mut score = 0;
    let mut needed = query.chars();
    let mut current = needed.next()?;
    let mut prev_matched = false;
    let mut prev_boundary = true;
    for ch in text.chars() {
        if ch == current {
            score += 1;
            if prev_boundary {
                score += 3;
            }
            if prev_matched {
                score += 3;
            }
            prev_matched = true;
            match needed.next() {
                Some(next) => current = next,
                None => return Some(score),
            }
        } else {
            prev_matched = false;
        }
        prev_boundary = !ch.is_alphanumeric();
    }
    None
}

/// Filtered entries for `query`, ranked: name prefix, word prefix,
/// name substring, generic/keywords substring, then fuzzy
/// subsequence on the name, then fuzzy on generic/keywords. Input
/// order (name-sorted at scan time) breaks rank ties; fuzzy score
/// breaks ties within the fuzzy ranks.
pub(crate) fn filter_apps<'a>(apps: &'a [AppEntry], query: &str) -> Vec<&'a AppEntry> {
    let query = query.to_lowercase();
    if query.is_empty() {
        return apps.iter().collect();
    }
    let rank = |entry: &AppEntry| -> Option<(u8, i32)> {
        let name = &entry.name_lc;
        if name.starts_with(&query) {
            return Some((0, 0));
        }
        if name.split_whitespace().any(|w| w.starts_with(&query)) {
            return Some((1, 0));
        }
        if name.contains(&query) {
            return Some((2, 0));
        }
        if entry.generic_lc.contains(&query) || entry.keywords_lc.contains(&query) {
            return Some((3, 0));
        }
        if let Some(score) = fuzzy_score(&query, name) {
            return Some((4, score));
        }
        let score = fuzzy_score(&query, &entry.generic_lc)
            .max(fuzzy_score(&query, &entry.keywords_lc))
            .unwrap_or(i32::MIN);
        (score != i32::MIN).then_some((5, score))
    };
    let mut ranked: Vec<(u8, i32, &AppEntry)> = apps
        .iter()
        .filter_map(|e| rank(e).map(|(r, score)| (r, score, e)))
        .collect();
    ranked.sort_by_key(|(r, score, _)| (*r, -score));
    ranked.into_iter().map(|(_, _, e)| e).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, generic: &str, keywords: &str) -> AppEntry {
        AppEntry {
            name_lc: name.to_lowercase(),
            generic_lc: generic.to_lowercase(),
            keywords_lc: keywords.to_lowercase(),
            name: name.to_string(),
            icon: String::new(),
            argv: vec![name.to_string()],
            terminal: false,
        }
    }

    #[test]
    fn preedit_shows_after_the_query_without_filtering() {
        let mut launcher = LauncherState::default();
        launcher.configure(None, 12);
        launcher.query = "fi".to_string();
        launcher.set_preedit("あ");
        assert_eq!(launcher.rows[0], "> fiあ");
        launcher.set_preedit("");
        assert_eq!(launcher.rows[0], "> fi");
        // With an empty query the preedit replaces the placeholder.
        launcher.query.clear();
        launcher.set_preedit("あ");
        assert_eq!(launcher.rows[0], "> あ");
    }

    #[test]
    fn parses_desktop_entry_and_skips_nodisplay() {
        let text = "\
[Desktop Entry]\nType=Application\nName=Firefox\nGenericName=Web Browser\nKeywords=web;internet;\nExec=firefox %u\nIcon=firefox\nTerminal=false\n";
        let parsed = parse_desktop(text).unwrap();
        assert_eq!(parsed.name, "Firefox");
        assert_eq!(parsed.icon, "firefox");
        assert_eq!(parsed.generic_lc, "web browser");
        assert_eq!(parsed.argv, vec!["firefox"]);

        let hidden = text.replace("Terminal=false", "NoDisplay=true");
        assert!(parse_desktop(&hidden).is_none());
        let hidden = text.replace("Terminal=false", "Hidden=true");
        assert!(parse_desktop(&hidden).is_none());
        assert!(parse_desktop("[Desktop Entry]\nExec=x\n").is_none());
    }

    #[test]
    #[ignore = "benchmark: run with cargo test --release -- --ignored"]
    fn bench_scan_and_filter_512() {
        let base = std::env::temp_dir().join(format!("hyprrust-bench-scan-{}", std::process::id()));
        let dir = base.join("apps");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..512 {
            std::fs::write(
                dir.join(format!("app{i}.desktop")),
                format!("[Desktop Entry]\nName=Application Number {i}\nGenericName=Tool {i}\nExec=app{i}\n"),
            )
            .unwrap();
        }
        let start = std::time::Instant::now();
        let apps = scan_apps(&[dir], 512);
        let scan_ms = start.elapsed().as_secs_f64() * 1e3;
        let start = std::time::Instant::now();
        for q in ["fi", "app", "number 4", "xyz"] {
            let _ = filter_apps(&apps, q);
        }
        let filter_ms = start.elapsed().as_secs_f64() * 1e3;
        eprintln!(
            "bench scan512: scan={scan_ms:.2}ms filter4={filter_ms:.2}ms entries={}",
            apps.len()
        );
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(apps.len(), 512);
    }

    #[test]
    fn scan_dedupes_after_successful_parse() {
        let base = std::env::temp_dir().join(format!("hyprrust-scan-test-{}", std::process::id()));
        let dir1 = base.join("one");
        let dir2 = base.join("two");
        std::fs::create_dir_all(&dir1).unwrap();
        std::fs::create_dir_all(&dir2).unwrap();
        // dir1's copy is hidden: dir2's valid copy must still appear.
        std::fs::write(
            dir1.join("app.desktop"),
            "[Desktop Entry]\nName=Hidden\nExec=x\nNoDisplay=true\n",
        )
        .unwrap();
        std::fs::write(
            dir2.join("app.desktop"),
            "[Desktop Entry]\nName=Visible\nExec=x\n",
        )
        .unwrap();
        std::fs::write(
            dir2.join("other.desktop"),
            "[Desktop Entry]\nName[en_US]=Localized\nExec=x\n",
        )
        .unwrap();
        let entries = scan_apps(&[dir1, dir2], 512);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Localized", "Visible"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tokenize_strips_field_codes_and_handles_quotes() {
        assert_eq!(
            tokenize_exec("foo --flag \"%u\" %F %%done"),
            vec!["foo", "--flag", "%done"]
        );
        assert_eq!(tokenize_exec("env A=1 bar %i"), vec!["env", "A=1", "bar"]);
        assert_eq!(tokenize_exec("%U"), Vec::<String>::new());
    }

    #[test]
    fn filter_ranks_prefix_above_generic_match() {
        let apps = vec![
            entry("Zebra Mail", "", ""),
            entry("Mail Client", "", ""),
            entry("Other", "mail reader", ""),
        ];
        let names: Vec<&str> = filter_apps(&apps, "mail")
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, vec!["Mail Client", "Zebra Mail", "Other"]);
        assert_eq!(filter_apps(&apps, "").len(), 3);
        assert!(filter_apps(&apps, "nope").is_empty());
    }

    #[test]
    fn fuzzy_fallback_ranks_below_substring() {
        assert_eq!(fuzzy_score("kty", "kitty"), Some(6));
        assert_eq!(fuzzy_score("xyz", "kitty"), None);
        assert_eq!(fuzzy_score("fb", "firefox browser"), Some(8));

        let apps = vec![
            entry("Kitty", "", ""),
            entry("Kettle", "", ""),
            entry("Other", "kitty clone", ""),
        ];
        // "kty" is no substring anywhere: fuzzy name match wins,
        // generic fuzzy ranks below it.
        let names: Vec<&str> = filter_apps(&apps, "kty")
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, vec!["Kitty", "Other"]);

        // A real substring match still outranks every fuzzy match.
        let names: Vec<&str> = filter_apps(&apps, "kit")
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names[0], "Kitty");

        // Better fuzzy score (word-initial) beats scan order.
        let apps = vec![entry("Keyboard", "", ""), entry("Key Bindings", "", "")];
        let names: Vec<&str> = filter_apps(&apps, "kb")
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, vec!["Key Bindings", "Keyboard"]);
    }

    #[test]
    fn rows_start_with_search_header() {
        let mut state = LauncherState {
            all: vec![entry("kitty", "", ""), entry("Other", "", "")],
            query: String::new(),
            ..Default::default()
        };
        state.rebuild_rows();
        assert_eq!(state.rows[0], "> type to search");
        assert_eq!(state.rows[1], "kitty");
        state.query = "ki".to_string();
        state.rebuild_rows();
        assert_eq!(state.rows, vec!["> ki", "kitty"]);
    }

    #[test]
    fn configure_applies_popup_settings() {
        let spec: PopupConfig = toml::from_str(
            "name = \"launcher\"\nsearch_prompt = \"find: \"\nsearch_placeholder = \"apps\"\nmax_apps = 5\nmax_query_chars = 3\n",
        )
        .unwrap();
        let mut state = LauncherState::default();
        state.configure(Some(&spec), 4);
        assert_eq!(state.prompt, "find: ");
        state.all = vec![entry("kitty", "", "")];
        state.rebuild_rows();
        assert_eq!(state.rows[0], "find: apps");
        assert_eq!(state.max_query_chars, 3);
        // No spec restores the defaults.
        state.configure(None, 4);
        state.rebuild_rows();
        assert_eq!(state.rows[0], "> type to search");
    }

    #[test]
    fn key_char_maps_typing_rows() {
        // Raw evdev codes (wl_keyboard delivers evdev, not evdev+8):
        // physical a/s/d must stay a/s/d (regression: +8 table gave u/i/o).
        assert_eq!(key_char(30), Some('a'));
        assert_eq!(key_char(31), Some('s'));
        assert_eq!(key_char(32), Some('d'));
        assert_eq!(key_char(16), Some('q'));
        assert_eq!(key_char(25), Some('p'));
        assert_eq!(key_char(38), Some('l'));
        assert_eq!(key_char(44), Some('z'));
        assert_eq!(key_char(50), Some('m'));
        assert_eq!(key_char(2), Some('1'));
        assert_eq!(key_char(11), Some('0'));
        assert_eq!(key_char(57), Some(' '));
        assert_eq!(key_char(14), None); // backspace handled separately
        assert_eq!(key_char(28), None); // Enter handled separately
    }
}
