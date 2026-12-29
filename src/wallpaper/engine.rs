//! Animated wallpaper engine: player units, launch/stop, and
//! cover-driven pause. Spawns transient systemd units.

use std::path::Path;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Transient engine units, primary and alternate. Switching
/// launches on the inactive one so the old engine keeps painting
/// until the new surface maps (no static-layer flash).
pub(crate) const ENGINE_UNIT: &str = "hyprrust-wallpaperengine";
pub(super) const ENGINE_UNIT_NEXT: &str = "hyprrust-wallpaperengine-next";
pub(crate) const MPV_UNIT: &str = "hyprrust-mpvpaper";
pub(super) const MPV_UNIT_NEXT: &str = "hyprrust-mpvpaper-next";

/// Which external player renders a moving wallpaper target:
/// workshop directories go to rustwalld, media files
/// to mpvpaper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlayerKind {
    Scene,
    Video,
}

/// Smallest `<stem>.<height>p.<ext>` sibling of `p` if one exists
/// (panel-matched variants transcoded by rustwalld, or hand-made).
pub(super) fn downscaled_variant(p: &Path) -> Option<std::path::PathBuf> {
    let ext = p.extension()?;
    let stem_full = p.file_stem()?.to_string_lossy();
    // Strip an existing .<digits>p suffix so variants don't stack.
    let base = stem_full
        .rsplit_once('.')
        .filter(|(_, tail)| {
            tail.len() >= 2
                && tail.ends_with('p')
                && tail[..tail.len() - 1].chars().all(|c| c.is_ascii_digit())
        })
        .map(|(head, _)| head.to_string())
        .unwrap_or_else(|| stem_full.into_owned());
    let dir = p.parent()?;
    let mut best: Option<(u32, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix(&format!("{base}.")) else {
            continue;
        };
        let Some(num) = rest.strip_suffix(&format!(".{}", ext.to_string_lossy())) else {
            continue;
        };
        let Some(h) = num.strip_suffix('p') else {
            continue;
        };
        let Ok(h) = h.parse::<u32>() else { continue };
        if best.as_ref().is_none_or(|(bh, _)| h < *bh) {
            best = Some((h, path));
        }
    }
    best.map(|(_, path)| path)
}

fn player_for_path(target: &Path) -> PlayerKind {
    // Media extension → mpvpaper; anything else (workshop
    // directory) → rustwalld. Extension-based so it
    // also works for paths that do not exist (yet).
    let is_media = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "mp4" | "webm" | "mov" | "mkv" | "gif"
            )
        });
    if is_media {
        PlayerKind::Video
    } else {
        PlayerKind::Scene
    }
}

fn player_bin(kind: PlayerKind) -> &'static str {
    match kind {
        PlayerKind::Scene => "rustwalld",
        PlayerKind::Video => "mpvpaper",
    }
}

fn player_namespace(kind: PlayerKind) -> &'static str {
    match kind {
        PlayerKind::Scene => "rustwalld",
        PlayerKind::Video => "mpvpaper",
    }
}

fn player_units(kind: PlayerKind) -> [&'static str; 2] {
    match kind {
        PlayerKind::Scene => [ENGINE_UNIT, ENGINE_UNIT_NEXT],
        PlayerKind::Video => [MPV_UNIT, MPV_UNIT_NEXT],
    }
}

const ALL_ENGINE_UNITS: [&str; 4] = [ENGINE_UNIT, ENGINE_UNIT_NEXT, MPV_UNIT, MPV_UNIT_NEXT];

/// mpvpaper argv for `target`: one process covers every output
/// (`ALL`), or the single named output when there is exactly one.
pub(super) fn mpvpaper_argv(target: &Path, outputs: &[String]) -> Vec<String> {
    let output = if outputs.len() == 1 {
        outputs[0].clone()
    } else {
        "ALL".to_string()
    };
    vec![
        "-o".to_string(),
        // hwdec=vaapi + vo=gpu-next measured on UHD 730 with a 4K
        // wallpaper: 212 MB / ~3% CPU, vs 552 MB / ~130% with the
        // default VO (dmabuf feedback path). The remaining ~210 MB
        // is the irreducible 4K decode surface pool.
        "no-audio loop-file=inf hwdec=vaapi vo=gpu-next".to_string(),
        output,
        target.display().to_string(),
    ]
}

fn player_argv(kind: PlayerKind, target: &Path, outputs: &[String]) -> Vec<String> {
    match kind {
        PlayerKind::Scene => engine_argv(target, outputs),
        PlayerKind::Video => mpvpaper_argv(target, outputs),
    }
}

fn wayland_display() -> String {
    std::env::var("WAYLAND_DISPLAY").unwrap_or_default()
}

/// True when every output's active workspace holds a fullscreen or
/// maximized window, i.e. the animated wallpaper is fully covered
/// and can be SIGSTOP-paused at zero visible cost.
pub(crate) fn outputs_covered(
    outputs: &[String],
    active: &std::collections::HashMap<String, String>,
    fullscreen: &std::collections::HashMap<String, std::collections::HashSet<String>>,
    maximized: &std::collections::HashMap<String, std::collections::HashSet<String>>,
) -> bool {
    !outputs.is_empty()
        && outputs.iter().all(|name| {
            let Some(active) = active.get(name) else {
                return false;
            };
            fullscreen.get(name).is_some_and(|set| set.contains(active))
                || maximized.get(name).is_some_and(|set| set.contains(active))
        })
}

/// Cost-trimming engine flags applied on every launch: no audio
/// (muted + no analysis), no particle systems, no parallax/mouse
/// tracking. Scenes designed around those features degrade to
/// their static base layer instead of simulating per frame.
const ENGINE_TRIM_FLAGS: [&str; 6] = [
    "--silent",
    "--disable-particles",
    "--disable-parallax",
    "--disable-mouse",
    // Compositor-GPU viewport scaling: rustwalld uploads source-sized
    // frames and Hyprland's texture scaler upscales them, keeping CPU
    // near-idle on animated picks (slightly softer than the CPU
    // nearest-neighbour path; accepted for the always-on pick flow).
    "--gpu-scale",
    // hyprrust is the only pauser (its covered check is per active
    // workspace); the engine's own global fullscreen detector would
    // freeze the wallpaper for fullscreen windows on other
    // workspaces where it is perfectly visible.
    "--no-fullscreen-pause",
];

/// Engine argv (after the binary name) for `target` on `outputs`.
pub(super) fn engine_argv(target: &Path, outputs: &[String]) -> Vec<String> {
    let target = target.display().to_string();
    let mut argv: Vec<String> = ENGINE_TRIM_FLAGS.iter().map(|s| s.to_string()).collect();
    if outputs.is_empty() {
        argv.push(target);
        return argv;
    }
    for name in outputs {
        argv.extend(
            [
                "--screen-root",
                name,
                "--bg",
                &target,
                "--scaling",
                "fill",
                "--clamp",
                "border",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
    }
    argv
}

/// Which unit the next switch launches on: the alternate when only
/// the primary is active, otherwise the primary.
pub(super) fn pick_target_unit(
    primary_active: bool,
    next_active: bool,
    primary: &'static str,
    next: &'static str,
) -> &'static str {
    if primary_active && !next_active {
        next
    } else {
        primary
    }
}

/// systemd-run argv prefix carrying the session env the engine
/// needs (a transient unit gets neither var by default).
fn systemd_run_env_args() -> Vec<String> {
    let mut args = vec!["--setenv=XDG_SESSION_TYPE=wayland".to_string()];
    let display = wayland_display();
    if !display.is_empty() {
        args.push(format!("--setenv=WAYLAND_DISPLAY={display}"));
    }
    args
}

fn run_quiet(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn unit_active(unit: &str) -> bool {
    run_quiet("systemctl", &["--user", "is-active", "--quiet", unit])
}

fn unit_main_pid(unit: &str) -> Option<u32> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "show", unit, "-p", "MainPID", "--value"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Sends SIGCONT to every running engine process, synchronously.
/// Used at bar startup to clear a pause left by a previous bar
/// instance (whose in-memory pause flag died with it); synchronous
/// so the first covered-evaluation afterwards ordering is exact.
pub(crate) fn cont_engine() {
    signal_engine("-CONT");
}

/// Sends `signal` (e.g. "-STOP") to every running wallpaper player
/// process synchronously; true when at least one was signaled.
/// Synchronous so callers only record state that actually applied
/// (a fire-and-forget shell kill racing a launch would desync).
pub(crate) fn signal_engine(signal: &str) -> bool {
    let Ok(out) = std::process::Command::new("pidof")
        .args(["rustwalld", "linux-wallpaperengine", "mpvpaper"])
        .output()
    else {
        return false;
    };
    let mut signaled = false;
    for token in String::from_utf8_lossy(&out.stdout).split_whitespace() {
        if token.parse::<u32>().is_ok() {
            let ok = std::process::Command::new("kill")
                .args([signal, token])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            signaled |= ok;
        }
    }
    signaled
}

/// True when `hyprctl layers` output lists an engine surface owned
/// by `pid` (the new scene is actually on screen).
/// MinRustWM `query layers` reply lines:
/// `layer ns={} output={} layer={:?} geo={x},{y},{w},{h} pid={}`.
pub(super) fn layers_query_contain(text: &str, pid: u32, namespace: &str) -> bool {
    let ns = format!("ns={namespace} ");
    let pid_suffix = format!("pid={pid}");
    text.lines()
        .any(|line| line.contains(&ns) && line.ends_with(&pid_suffix))
}

/// Whether the new player's surface is mapped: polls MinRustWM's
/// layers query when that backend is active, else `hyprctl layers`.
/// `None` when neither can be polled (caller swaps blind).
fn poll_layer_mapped(kind: PlayerKind, pid: u32) -> Option<bool> {
    if crate::hypr::minrust_active() {
        return crate::hypr::query_minrust("layers")
            .map(|text| layers_query_contain(&text, pid, player_namespace(kind)));
    }
    let out = std::process::Command::new("hyprctl")
        .arg("layers")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(layers_contain_pid(
        &String::from_utf8_lossy(&out.stdout),
        pid,
        player_namespace(kind),
    ))
}

pub(super) fn layers_contain_pid(layers: &str, pid: u32, namespace: &str) -> bool {
    let needle = format!("namespace: {namespace}, pid: {pid}");
    // The char after the pid must not be another digit (pid 424
    // must not match the line for pid 4242).
    let mut from = 0;
    while let Some(at) = layers[from..].find(&needle) {
        let after = from + at + needle.len();
        if !layers[after..].starts_with(|c: char| c.is_ascii_digit()) {
            return true;
        }
        from = after;
    }
    false
}

/// Generation of the latest engine switch request. A switch thread
/// captures its generation at spawn; a newer switch, or clearing the
/// engine for a static pick, bumps it. A thread whose generation is
/// stale must tear down only its own launch and never stop other
/// units or respawn its target (that would resurrect an animated
/// wallpaper over a static pick made while it was still polling).
static ENGINE_SWITCH_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(super) fn next_engine_switch_generation() -> u64 {
    ENGINE_SWITCH_GENERATION
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1)
}

/// Invalidates any in-flight engine switch (see the generation note).
pub(crate) fn cancel_engine_switches() {
    let _ = next_engine_switch_generation();
}

pub(super) fn engine_switch_stale(generation: u64) -> bool {
    generation != ENGINE_SWITCH_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

/// CONT before TERM so a SIGSTOP-paused process can die.
fn kill_process_cont_term(pid: u32) {
    for signal in ["-CONT", "-TERM"] {
        let _ = std::process::Command::new("kill")
            .args([signal, &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Starts the animated wallpaper at `target`. With `replace`
/// (chooser/config picks) the new engine launches on the alternate
/// transient unit and the old one is stopped only after the new
/// surface maps, so the static fallback never flashes through.
/// Without `replace` (bar startup) an already-running engine is
/// left alone.
pub(crate) fn spawn_engine(target: &Path, outputs: &[String], replace: bool) {
    if !replace {
        crate::actions::spawn_shell(&engine_launch_command(target, outputs));
        return;
    }
    let target = target.to_path_buf();
    let outputs = outputs.to_vec();
    let generation = next_engine_switch_generation();
    std::thread::spawn(move || engine_switch(&target, &outputs, generation));
}

fn engine_switch(target: &Path, outputs: &[String], generation: u64) {
    let kind = player_for_path(target);
    let [primary, next] = player_units(kind);
    let unit = pick_target_unit(unit_active(primary), unit_active(next), primary, next);
    run_quiet("systemctl", &["--user", "stop", unit]);
    run_quiet("systemctl", &["--user", "reset-failed", unit]);

    let mut args: Vec<String> = vec![
        "--user".into(),
        "--collect".into(),
        format!("--unit={unit}"),
    ];
    args.extend(systemd_run_env_args());
    args.push(player_bin(kind).into());
    args.extend(player_argv(kind, target, outputs));
    let started = std::process::Command::new("systemd-run")
        .args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let new_pid = started.then(|| unit_main_pid(unit)).flatten();
    let Some(new_pid) = new_pid.filter(|&pid| pid > 0) else {
        // Launch failed outright: fall back to the plain shell path
        // against the primary unit (stops everything, starts fresh).
        // A stale switch (superseded while launching) must not: its
        // fallback would kill and relaunch over the newer choice.
        if !engine_switch_stale(generation) {
            crate::actions::spawn_shell(&format!(
                "kill -CONT $(pidof rustwalld linux-wallpaperengine mpvpaper) 2>/dev/null; \
                 kill $(pidof rustwalld linux-wallpaperengine mpvpaper) 2>/dev/null; true; {}",
                engine_launch_command(target, outputs)
            ));
        }
        return;
    };

    // Wait until the new surface is mapped (or the pid dies / a
    // generous timeout passes), keeping the old engine painting.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if engine_switch_stale(generation) || !pid_alive(new_pid) {
            break;
        }
        match poll_layer_mapped(kind, new_pid) {
            Some(true) => break,
            Some(false) => {}
            None => {
                // Nothing to poll (no hyprctl / no MinRust socket):
                // give the engine a moment, then swap anyway.
                std::thread::sleep(std::time::Duration::from_secs(2));
                break;
            }
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    if engine_switch_stale(generation) {
        // Superseded while polling (a static pick cleared the
        // engine, or a newer switch replaced this target): tear
        // down only our own launch. Stopping the other units or
        // respawning below would kill/resurrect over the new choice.
        run_quiet("systemctl", &["--user", "stop", unit]);
        kill_process_cont_term(new_pid);
        return;
    }

    // A covered-paused old engine cannot die on SIGTERM until
    // continued (systemctl stop would block on it); CONT everyone
    // first (the new engine is running, so CONT is a no-op for it).
    cont_engine();
    for other in ALL_ENGINE_UNITS {
        if other != unit {
            run_quiet("systemctl", &["--user", "stop", other]);
        }
    }
    if let Ok(out) = std::process::Command::new("pidof")
        .args(["rustwalld", "linux-wallpaperengine", "mpvpaper"])
        .output()
    {
        for token in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            if let Ok(pid) = token.parse::<u32>()
                && pid != new_pid
            {
                // CONT before TERM so a paused engine can die.
                kill_process_cont_term(pid);
            }
        }
    }
    // Dead-pid fallback resurrects a crashed launch - but never a
    // launch the stop phase just killed on purpose at the user's
    // newer static pick (stale check again: the stop phase above
    // can take seconds, long enough for the choice to change).
    if !pid_alive(new_pid) && !engine_switch_stale(generation) {
        crate::actions::spawn_shell(&engine_launch_command(target, outputs));
    }
}

/// Shell command that runs the animated wallpaper at `target` (a
/// workshop directory) under `rustwalld`, managed as the
/// transient user unit `hyprrust-wallpaperengine` so it survives bar
/// restarts (a plain child would die with the service cgroup). An
/// already-running engine is left alone. Used at bar startup and as
/// the fallback when the overlap switch cannot launch.
pub(crate) fn engine_launch_command(target: &Path, outputs: &[String]) -> String {
    let kind = player_for_path(target);
    let bin = player_bin(kind);
    let unit = player_units(kind)[0];
    // Without a screen specification the WE build creates no layer
    // surface at all (verified live): scene argv carries an
    // explicit `--screen-root ... --bg ...` per output. mpvpaper argv
    // names one output or ALL.
    let engine_args = player_argv(kind, target, outputs)
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    // The engine refuses to start without XDG_SESSION_TYPE (it
    // cannot detect the window server otherwise) and needs
    // WAYLAND_DISPLAY. Neither is in a transient unit's environment
    // by default, so pass both explicitly on every launch path.
    // The systemd-run command is built from the same argv parts as
    // the overlap switch (systemd_run_env_args + player_argv) so
    // the two paths cannot drift apart again.
    let wayland_display = wayland_display();
    let env_prefix = if wayland_display.is_empty() {
        "XDG_SESSION_TYPE=wayland ".to_string()
    } else {
        format!(
            "XDG_SESSION_TYPE=wayland WAYLAND_DISPLAY={} ",
            shell_quote(&wayland_display)
        )
    };
    let mut run_args: Vec<String> = vec![
        "--user".to_string(),
        "--collect".to_string(),
        format!("--unit={unit}"),
    ];
    run_args.extend(systemd_run_env_args());
    run_args.push(bin.to_string());
    run_args.extend(player_argv(kind, target, outputs));
    let run_cmd = run_args
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let launch = format!(
        "systemd-run {run_cmd} \
         || {env_prefix}setsid systemd-cat -t {unit} \
            {bin} {engine_args} >/dev/null 2>&1 &"
    );
    format!("pidof {bin} >/dev/null || {launch}")
}

/// Shell command that stops the animated engine however it was
/// started. CONT first: a SIGSTOP-paused engine cannot act on a
/// pending SIGTERM until it is continued, so TERM alone would
/// leave it frozen (and its stale frame on screen) forever.
pub(crate) const ENGINE_STOP_COMMAND: &str = "kill -CONT $(pidof rustwalld linux-wallpaperengine mpvpaper) 2>/dev/null; \
     kill $(pidof rustwalld linux-wallpaperengine mpvpaper) 2>/dev/null; true";
