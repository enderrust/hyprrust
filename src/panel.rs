//! Popup panel sizing, placement, content, and open/close transitions.
//!
//! The Bluetooth panel is the built-in popup named `bluetooth`. Any module can
//! name another popup, and the same surface renders whichever one is open.

use std::time::{Duration, Instant};

use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;

use crate::{
    actions,
    config::{
        BarAlign, Config, ModuleConfig, PanelConfig, PanelPosition, PopupSource, WallpaperConfig,
    },
    state::State,
    wayland::sync_bluetooth,
};

/// Pending Wi-Fi password entry in the Network popup: the access point
/// being joined and the (masked when drawn) password typed so far.
#[derive(Clone, Debug)]
pub(crate) struct NetworkPassword {
    /// Object path of the AP being joined (stable across re-sorts of
    /// the live AP snapshot, unlike a row index).
    pub(crate) path: String,
    pub(crate) ssid: String,
    pub(crate) ssid_bytes: Vec<u8>,
    pub(crate) text: String,
}

/// Rebuilds Network popup rows from the synced access-point snapshot:
/// row 0 is a header (password prompt while entry is pending, else the
/// network list title), access points follow in snapshot order.
pub(crate) fn sync_network_rows(state: &mut State) {
    let mut rows = Vec::with_capacity(state.network_aps.len() + 1);
    match &state.network_password {
        Some(pw) => rows.push(format!(
            "Password for {}: {}",
            pw.ssid,
            "•".repeat(pw.text.chars().count())
        )),
        None => rows.push("Wi-Fi networks".to_string()),
    }
    for ap in &state.network_aps {
        let lock = if ap.secured { " (secure)" } else { "" };
        rows.push(format!("{} {}%{lock}", ap.ssid, ap.strength));
    }
    state.network_rows = rows;
}

/// Activates the Network popup row. Row 0 is the header: while a
/// password entry is pending it submits the typed password
/// (`AddAndActivateConnection`); otherwise it does nothing. Access
/// point rows start password entry when secured, or activate directly
/// when open. Selecting another AP while typing retargets the entry.
pub(crate) fn network_activate(state: &mut State, row: usize) {
    if let Some(pw) = state.network_password.clone() {
        // Activating the header row or the pending AP itself submits
        // (Enter keeps an AP row selected, so it must submit too);
        // activating a different AP retargets the entry to it, or
        // joins it directly when it is open. AP identity is by object
        // path/SSID, never row index: live scans re-sort the rows.
        let clicked = row.checked_sub(1).and_then(|i| state.network_aps.get(i));
        let submit = row == 0
            || clicked.is_some_and(|ap| ap.path == pw.path || ap.ssid_bytes == pw.ssid_bytes);
        if submit {
            if pw.text.is_empty() {
                return;
            }
            let dispatched = state.dbus_monitor.as_mut().is_some_and(|monitor| {
                monitor.add_and_activate_network_ap(&pw.path, &pw.ssid, &pw.text)
            });
            if dispatched {
                state.network_password = None;
                sync_network_rows(state);
                close_panel(state);
            }
            return;
        }
        if let Some(ap) = clicked {
            if ap.secured {
                state.network_password = Some(NetworkPassword {
                    path: ap.path.clone(),
                    ssid: ap.ssid.clone(),
                    ssid_bytes: ap.ssid_bytes.clone(),
                    text: String::new(),
                });
                sync_network_rows(state);
                state.panel.panel_dirty = true;
                resize_panel(state);
            } else {
                let path = ap.path.clone();
                state.network_password = None;
                sync_network_rows(state);
                if let Some(monitor) = state.dbus_monitor.as_mut() {
                    monitor.activate_network_ap(&path);
                }
                close_panel(state);
            }
        }
        return;
    }
    let Some(ap) = row.checked_sub(1).and_then(|i| state.network_aps.get(i)) else {
        return;
    };
    if ap.secured {
        state.network_password = Some(NetworkPassword {
            path: ap.path.clone(),
            ssid: ap.ssid.clone(),
            ssid_bytes: ap.ssid_bytes.clone(),
            text: String::new(),
        });
        sync_network_rows(state);
        update_panel_keyboard_focus(state);
        state.panel.panel_dirty = true;
        resize_panel(state);
    } else {
        let path = ap.path.clone();
        if let Some(monitor) = state.dbus_monitor.as_mut() {
            monitor.activate_network_ap(&path);
        }
        close_panel(state);
    }
}

/// Directories for the wallpaper chooser popup: the popup's
/// `wallpaper_dirs` when configured, else the defaults.
fn wallpaper_choice_dirs(state: &State, name: &str) -> Vec<std::path::PathBuf> {
    if let Some(dirs) = state
        .config
        .popup_spec(name)
        .and_then(|spec| spec.wallpaper_dirs.as_ref())
    {
        return dirs
            .iter()
            .map(|d| {
                let path = std::path::PathBuf::from(crate::config::theme::expand_tilde(d.trim()));
                if path.is_absolute() {
                    path
                } else {
                    state.config.config_dir.join(path)
                }
            })
            .collect();
    }
    crate::wallpaper::default_wallpaper_dirs(&state.config)
}

/// Syncs the in-memory wallpaper config with a chooser write that
/// already launched its player directly. Animated/video picks are
/// synced so the reload this write triggers does not look like an
/// engine change (apply_config would stop + relaunch the engine
/// just started). A static pick is deliberately NOT synced: its
/// only direct action is stopping the engine, and the new frame
/// is created when the reload observes the changed `[wallpaper]`
/// section — syncing it would make `reload_from` compare equal
/// and skip the reconcile, leaving the old static image on screen.
fn sync_wallpaper_pick(
    wallpaper: &mut WallpaperConfig,
    engine_paused: &mut bool,
    kind: crate::wallpaper::WallKind,
    path: String,
) {
    match kind {
        crate::wallpaper::WallKind::Static => {}
        crate::wallpaper::WallKind::Animated | crate::wallpaper::WallKind::Video => {
            wallpaper.engine = path;
            *engine_paused = false;
        }
    }
}

/// Activates a wallpaper chooser row and makes the choice stick
/// immediately: a static pick persists `[wallpaper] path`, clears
/// the persisted animated engine, and stops rustwalld
/// (its layer would otherwise cover the new static image); an
/// animated pick persists `[wallpaper] engine` and (re)launches the
/// engine on that scene. The static path stays as the fallback
/// image shown while no engine runs. Returns true on success
/// (panel then closes).
pub(crate) fn wallpaper_activate(state: &mut State, row: usize) -> bool {
    let Some(entry) = state.wallpaper_menu.entry_at(row).cloned() else {
        return false;
    };
    let path = entry.path.display().to_string();
    let result = match entry.kind {
        crate::wallpaper::WallKind::Static => crate::wallpaper::set_wallpaper_keys(
            &state.config_path,
            &[("path", &path), ("engine", "")],
        )
        .map(|()| {
            // Cancel any in-flight switch first, so its thread
            // cannot resurrect the engine this stop kills.
            crate::wallpaper::cancel_engine_switches();
            crate::actions::spawn_shell(crate::wallpaper::ENGINE_STOP_COMMAND)
        }),
        crate::wallpaper::WallKind::Animated | crate::wallpaper::WallKind::Video => {
            { crate::wallpaper::set_wallpaper_keys(&state.config_path, &[("engine", &path)]) }.map(
                |()| {
                    let outputs: Vec<String> =
                        state.outputs.iter().map(|o| o.name.clone()).collect();
                    crate::wallpaper::spawn_engine(&entry.path, &outputs, true);
                },
            )
        }
    };
    match result {
        Ok(()) => {
            sync_wallpaper_pick(
                &mut state.config.wallpaper,
                &mut state.engine_paused,
                entry.kind,
                path,
            );
            state.config_mtime = None;
            true
        }
        Err(error) => {
            eprintln!("Hyprrust: wallpaper choice failed: {error}");
            false
        }
    }
}

/// Types one wallpaper-search character (`None` = backspace). The
/// filtered rows and the query-in-title resize with the panel.
pub(crate) fn wallpaper_type_char(state: &mut State, ch: Option<char>) {
    if state.wallpaper_menu.type_char(ch) {
        state.panel.selected_row = 0;
        state.panel.scroll_offset = 0;
        state.panel.scroll_accum = 0.0;
        state.panel.panel_dirty = true;
        resize_panel(state);
    }
}

/// Applies a color swatch filter from the chooser's filter bar.
pub(crate) fn wallpaper_set_filter(state: &mut State, filter: Option<&'static str>) {
    state.wallpaper_menu.set_color_filter(filter);
    state.panel.selected_row = 0;
    state.panel.scroll_offset = 0;
    state.panel.scroll_accum = 0.0;
    state.panel.panel_dirty = true;
    resize_panel(state);
}

/// One color-filter swatch in the wallpaper chooser's filter bar:
/// an "all" reset circle (`color: None`) followed by one circle
/// per present category. Geometry is shared by drawing and hit
/// testing so clicks land on the painted circles.
pub(crate) struct Swatch {
    pub x: u32,
    pub y: u32,
    pub size: u32,
    pub color: Option<&'static str>,
}

pub(crate) fn wallpaper_swatches(
    panel: &PanelConfig,
    line_height: u32,
    gap: u32,
    categories: &[&'static str],
) -> Vec<Swatch> {
    let mut top = panel.shadow_size.saturating_add(panel.padding_y);
    if !panel.title.is_empty() {
        top = top
            .saturating_add(line_height)
            .saturating_add(panel.title_gap);
    }
    let size = line_height.max(1);
    let mut out = Vec::with_capacity(categories.len() + 1);
    let mut x = panel.shadow_size.saturating_add(panel.padding_x);
    out.push(Swatch {
        x,
        y: top,
        size,
        color: None,
    });
    x = x.saturating_add(size).saturating_add(gap);
    for category in categories {
        out.push(Swatch {
            x,
            y: top,
            size,
            color: Some(*category),
        });
        x = x.saturating_add(size).saturating_add(gap);
    }
    out
}

/// Swatch filter under a panel-local pointer position: outer
/// `None` = not a swatch, `Some(None)` = the "all" reset swatch,
/// `Some(Some(category))` = that category's swatch.
pub(crate) fn wallpaper_filter_at(state: &State, x: f64, y: f64) -> Option<Option<&'static str>> {
    if !matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(PopupSource::Wallpaper)
    ) {
        return None;
    }
    let panel = active_panel(state)?;
    let line_height = state.config.font.style(None).line_height.ceil() as u32;
    let categories = state.wallpaper_menu.present_colors();
    for swatch in wallpaper_swatches(panel, line_height, 8, &categories) {
        if x >= f64::from(swatch.x)
            && x < f64::from(swatch.x + swatch.size)
            && y >= f64::from(swatch.y)
            && y < f64::from(swatch.y + swatch.size)
        {
            return Some(swatch.color);
        }
    }
    None
}

/// Types one password character (`None` = backspace) capped at the
/// WPA passphrase maximum. Returns true when the entry changed.
pub(crate) fn network_type_char(state: &mut State, ch: Option<char>) -> bool {
    let Some(pw) = state.network_password.as_mut() else {
        return false;
    };
    match ch {
        Some(c) => {
            // WPA passphrases are 8–63 chars; a 64-char all-hex PSK is
            // also valid, so allow a 64th char only while all-hex.
            let count = pw.text.chars().count();
            let hex_ok = pw.text.chars().all(|c| c.is_ascii_hexdigit()) && c.is_ascii_hexdigit();
            if count >= 63 && !(count == 63 && hex_ok) {
                return false;
            }
            pw.text.push(c);
        }
        None => {
            if pw.text.pop().is_none() {
                return false;
            }
        }
    }
    sync_network_rows(state);
    state.panel.panel_dirty = true;
    resize_panel(state);
    true
}

/// Cancels a pending password entry without closing the popup.
/// Returns true when an entry was pending.
pub(crate) fn network_password_cancel(state: &mut State) -> bool {
    if state.network_password.take().is_none() {
        return false;
    }
    sync_network_rows(state);
    update_panel_keyboard_focus(state);
    state.panel.panel_dirty = true;
    resize_panel(state);
    true
}

/// Easing curves for panel/toast reveal animations. Unknown names
/// fall back to ease-out (config normalization also enforces this).
pub(crate) fn ease_progress(progress: f32, easing: &str) -> f32 {
    let p = progress.clamp(0.0, 1.0);
    match easing.trim() {
        "linear" => p,
        "ease-in" => p * p * p,
        "ease-in-out" => {
            if p < 0.5 {
                4.0 * p * p * p
            } else {
                1.0 - (-2.0 * p + 2.0).powi(3) / 2.0
            }
        }
        _ => 1.0 - (1.0 - p).powi(3),
    }
}

/// Replaces row placeholders in a popup template.
pub(crate) fn fill_row(template: &str, row: &str, index: usize) -> String {
    // Fast path for the common pass-through templates (one allocation
    // instead of three chained replaces).
    if template == "{name}" || template == "{line}" {
        return row.to_string();
    }
    template
        .replace("{name}", row)
        .replace("{line}", row)
        .replace("{index}", &(index + 1).to_string())
}

/// Returns the panel size needed for the configured title and rows.
///
/// Width follows the measured longest visible line; height follows the row
/// count. The comparator is injected so tests do not need system fonts.
pub(crate) fn panel_size<F>(
    panel: &PanelConfig,
    rows: &[String],
    line_height: u32,
    mut measure: F,
) -> (u32, u32)
where
    F: FnMut(&str) -> u32,
{
    let mut max_width = if panel.title.is_empty() {
        0
    } else {
        measure(&panel.title)
    };

    let rows = if rows.is_empty() {
        max_width = max_width.max(measure(&panel.empty));
        1
    } else {
        let count = rows.len().min(panel.max_rows);
        for (index, row) in rows.iter().take(count).enumerate() {
            max_width = max_width.max(measure(&fill_row(&panel.format, row, index)));
        }
        count
    };

    let width = max_width
        .saturating_add(2 * panel.padding_x)
        .clamp(panel.min_width, panel.max_width);

    let title_height = if panel.title.is_empty() {
        0
    } else {
        line_height.saturating_add(panel.title_gap)
    };
    let body_height = (rows as u32)
        .saturating_mul(line_height)
        .saturating_add((rows.saturating_sub(1) as u32).saturating_mul(panel.row_gap));
    let height = panel
        .padding_y
        .saturating_mul(2)
        .saturating_add(title_height)
        .saturating_add(body_height);

    // Transparent margin for the drop shadow.
    let margin = panel.shadow_size.saturating_mul(2);
    (width.saturating_add(margin), height.saturating_add(margin))
}

/// Anchor bits for the panel surface.
pub(crate) fn panel_anchor(panel: &PanelConfig) -> zwlr_layer_surface_v1::Anchor {
    let anchor = match panel.position {
        PanelPosition::Below => zwlr_layer_surface_v1::Anchor::Top,
        PanelPosition::Above => zwlr_layer_surface_v1::Anchor::Bottom,
    };
    anchor | zwlr_layer_surface_v1::Anchor::Left
}

/// Margins `(top, right, bottom, left)` that attach the panel to the bar.
pub(crate) fn panel_margins(
    config: &Config,
    panel: &PanelConfig,
    output_width: i32,
    output_height: i32,
    panel_width: u32,
    panel_height: u32,
    trigger_x: Option<u32>,
) -> (i32, i32, i32, i32) {
    // Vertical bars: the trigger position runs along the bar (becomes the
    // panel's top offset) and the panel sits beside the bar thickness.
    if matches!(
        config.bar.position,
        crate::config::BarPosition::Left | crate::config::BarPosition::Right
    ) {
        // Clamp so a trigger near the bottom (e.g. Bluetooth) keeps the
        // whole panel on screen instead of sliding it off the edge.
        let top = (trigger_x.map(|x| x as i32).unwrap_or(0) + panel.offset_y)
            .clamp(0, (output_height - panel_height as i32).max(0));
        let left = match config.bar.position {
            crate::config::BarPosition::Left => {
                config.bar.margin_x as i32 + config.bar.width as i32 + panel.offset_x
            }
            _ => {
                output_width
                    - config.bar.margin_x as i32
                    - config.bar.width as i32
                    - panel_width as i32
                    + panel.offset_x
            }
        };
        return (
            top,
            0,
            0,
            left.clamp(0, (output_width - panel_width as i32).max(0)),
        );
    }
    let vertical = match panel.position {
        PanelPosition::Below => (panel.offset_y, 0),
        PanelPosition::Above => (0, panel.offset_y),
    };

    let left = panel_left_margin(config, panel, output_width, panel_width, trigger_x);
    (vertical.0, 0, vertical.1, left)
}

/// Left margin that puts the panel under the triggering module.
pub(crate) fn panel_left_margin(
    config: &Config,
    panel: &PanelConfig,
    output_width: i32,
    panel_width: u32,
    trigger_x: Option<u32>,
) -> i32 {
    if output_width <= 0 {
        return 0;
    }

    // Untriggered popups (built-in OSDs) can center on the output.
    if trigger_x.is_none() && panel.osd_anchor == "center" {
        return ((output_width - panel_width as i32) / 2)
            .clamp(0, (output_width - panel_width as i32).max(0));
    }
    let bar = &config.bar;
    let bar_left = match bar.align {
        BarAlign::Left => bar.margin_x as i32,
        BarAlign::Center => (output_width - bar.width as i32) / 2,
        BarAlign::Right => output_width - bar.width as i32 - bar.margin_x as i32,
    };
    let desired =
        bar_left + trigger_x.unwrap_or(0) as i32 + panel.offset_x - panel.shadow_size as i32;

    desired
        .min((output_width - panel_width as i32).max(0))
        .max(0)
}

/// Popup layout and rows currently selected by the panel.
fn active_panel(state: &State) -> Option<&PanelConfig> {
    if state.panel.popup_name == "__tray_menu" {
        return Some(&state.config.panel);
    }
    state.config.popup_panel(&state.panel.popup_name)
}

/// Rows currently selected by the panel. The caller must keep the config alive.
fn active_rows(state: &State) -> &[String] {
    if state.panel.popup_name == "__tray_menu" {
        return &state.tray_menu_rows;
    }
    match state
        .config
        .popup(&state.panel.popup_name)
        .map(|(_, source)| source)
    {
        Some(PopupSource::Exec(_)) => &state.panel.popup_lines,
        Some(PopupSource::Static(lines)) => lines,
        Some(PopupSource::Notifications) => &state.notif_rows,
        Some(PopupSource::Media) => &state.media_rows,
        Some(PopupSource::Volume) => &state.volume_rows,
        Some(PopupSource::Brightness) => &state.brightness_rows,
        Some(PopupSource::Calendar) => &state.calendar_rows,
        Some(PopupSource::Control) => &state.control_rows,
        Some(PopupSource::Launcher) => &state.launcher.rows,
        Some(PopupSource::Clipboard) => &state.clipboard.rows,
        Some(PopupSource::Network) => &state.network_rows,
        Some(PopupSource::Dashboard) => &state.dashboard_rows,
        Some(PopupSource::Wallpaper) => &state.wallpaper_menu.rows,
        _ => &state.bluetooth_devices,
    }
}

/// Action for a clicked/activated row in interactive popups (media
/// controls, control center). Row layouts are fixed; see `control_rows`
/// and `session::media_popup_rows`.
pub(crate) fn popup_row_action(state: &State, row: usize) -> Option<String> {
    match state
        .config
        .popup(&state.panel.popup_name)
        .map(|(_, source)| source)
    {
        Some(PopupSource::Media) => match row {
            4 => Some("media:previous".to_string()),
            5 => Some("media:playpause".to_string()),
            6 => Some("media:next".to_string()),
            _ => None,
        },
        Some(PopupSource::Control) => control_row_keys(state)
            .get(row)
            .and_then(|key| control_action(key))
            .map(str::to_string),
        Some(PopupSource::Dashboard) => row
            .checked_sub(state.dashboard_control_start)
            .and_then(|i| crate::config::CONTROL_ROW_KEYS.get(i))
            .and_then(|key| control_action(key))
            .map(str::to_string),
        _ => None,
    }
}

/// Control-center row key -> click action (`None` = informational row).
/// Keys/order/labels are config-driven; defaults live in
/// `config::CONTROL_ROW_KEYS` and `control_value`.
fn control_action(key: &str) -> Option<&'static str> {
    Some(match key {
        "volume" => "audio:mute",
        "volume-down" => "audio:down",
        "volume-up" => "audio:up",
        "brightness-down" => "brightness:down",
        "brightness-up" => "brightness:up",
        "wifi" => "wifi:toggle",
        "bluetooth" => "bluetooth:toggle",
        "idle" => "idle:toggle",
        "notifications" => "notifications:dnd",
        "lock" => "power:lock",
        "suspend" => "power:suspend",
        "restart" => "power:restart",
        "shutdown" => "power:shutdown",
        "logoff" => "power:logoff",
        _ => return None,
    })
}

/// Display order for the active control popup: the popup's `rows` list
/// when defined, else the canonical order.
fn control_row_keys(state: &State) -> Vec<String> {
    state
        .config
        .popup_spec(&state.panel.popup_name)
        .and_then(|spec| spec.rows.clone())
        .unwrap_or_else(|| {
            crate::config::CONTROL_ROW_KEYS
                .iter()
                .map(|key| key.to_string())
                .collect()
        })
}

/// Default label and `{value}` for one control row key.
fn control_value(state: &State, key: &str) -> (String, String) {
    match key {
        "volume" => {
            let audio = state.audio.lock().map(|g| *g).unwrap_or_default();
            if audio.muted {
                ("Volume muted".to_string(), "muted".to_string())
            } else {
                (
                    format!("Volume {}%", audio.volume),
                    format!("{}%", audio.volume),
                )
            }
        }
        "volume-down" => ("Volume -".to_string(), String::new()),
        "volume-up" => ("Volume +".to_string(), String::new()),
        "brightness" => match state.metrics.brightness {
            Some(v) => (format!("Brightness {v}%"), format!("{v}%")),
            None => ("Brightness --".to_string(), "--".to_string()),
        },
        "brightness-down" => ("Brightness -".to_string(), String::new()),
        "brightness-up" => ("Brightness +".to_string(), String::new()),
        "wifi" => {
            let on =
                state.network.state == "connected" && state.network.interface.starts_with("wl");
            (
                format!("Wi-Fi: {}", if on { "On" } else { "Off" }),
                if on { "On" } else { "Off" }.to_string(),
            )
        }
        "bluetooth" => match state.bluetooth_on {
            Some(true) => ("Bluetooth: On".to_string(), "On".to_string()),
            Some(false) => ("Bluetooth: Off".to_string(), "Off".to_string()),
            None => ("Bluetooth: -".to_string(), "-".to_string()),
        },
        "idle" => {
            let on = state.idle_inhibitor.is_some();
            (
                format!("Idle inhibitor: {}", if on { "On" } else { "Off" }),
                if on { "On" } else { "Off" }.to_string(),
            )
        }
        "notifications" => {
            let silent = state
                .dbus_monitor
                .as_ref()
                .map(|m| m.notifications_silent())
                .unwrap_or(false);
            (
                format!("Notifications: {}", if silent { "Muted" } else { "On" }),
                if silent { "Muted" } else { "On" }.to_string(),
            )
        }
        "lock" => ("Lock".to_string(), String::new()),
        "suspend" => ("Suspend".to_string(), String::new()),
        "restart" => ("Restart".to_string(), String::new()),
        "shutdown" => ("Shut down".to_string(), String::new()),
        "logoff" => ("Log off".to_string(), String::new()),
        _ => (key.to_string(), String::new()),
    }
}

/// Builds the control-center rows from live state. The popup's `lines`
/// (aligned with displayed order) override labels via `{value}`.
pub(crate) fn control_rows(state: &State) -> Vec<String> {
    let templates = state
        .config
        .popup_spec(&state.panel.popup_name)
        .and_then(|spec| spec.lines.as_deref());
    control_row_keys(state)
        .iter()
        .enumerate()
        .map(|(index, key)| {
            let (label, value) = control_value(state, key);
            templates
                .and_then(|lines| lines.get(index))
                .map(|template| template.replace("{value}", &value))
                .unwrap_or(label)
        })
        .collect()
}

/// Panel config for an OSD name: the user's `[[popup]]` panel when
/// defined, else the legacy `[panel]` table.
pub(crate) fn osd_panel_config(state: &State, name: &str) -> PanelConfig {
    state
        .config
        .popup(name)
        .map(|(panel, _)| panel.clone())
        .unwrap_or_else(|| state.config.panel.clone())
}

/// OSD rows: a label and a bar built from the panel's glyphs/cells.
fn osd_rows(label: &str, percent: u8, panel: &PanelConfig) -> Vec<String> {
    let cells = panel.osd_bar_cells as usize;
    let filled = (usize::from(percent.min(100)) * cells / 100).min(cells);
    let mut glyphs = panel.osd_bar.chars();
    let filled_glyph = glyphs.next().unwrap_or('█');
    let empty_glyph = glyphs.next().unwrap_or('░');
    let bar =
        filled_glyph.to_string().repeat(filled) + &empty_glyph.to_string().repeat(cells - filled);
    vec![label.to_string(), bar]
}

fn opt_pct(value: Option<u32>) -> String {
    value.map_or_else(|| "--".to_string(), |v| format!("{v}%"))
}

/// Builds fullscreen-dashboard rows: date/time, calendar, recent
/// notifications, now-playing, system status, then the canonical
/// control rows (clickable via `popup_row_action`). Returns the rows
/// plus the index where the control section starts.
pub(crate) fn build_dashboard_rows(state: &State) -> (Vec<String>, usize) {
    let fallback = &state.config.font.clock_fallback;
    let date = crate::metrics::format_clock_with("%a %d %b %Y", fallback);
    let time = crate::metrics::format_clock_with("%H:%M", fallback);
    let mut rows = vec![format!("{date}  {time}"), String::new()];

    let spec = state.config.popup_spec("dashboard").cloned();
    let lines = spec.as_ref().and_then(|s| s.lines.clone());
    let sunday_start = spec
        .as_ref()
        .is_some_and(|s| matches!(s.week_start.as_deref(), Some("sunday" | "sun")));
    let today_format = spec
        .as_ref()
        .and_then(|s| s.today_format.as_deref())
        .unwrap_or("[{day}]");
    rows.extend(calendar_rows(lines.as_deref(), sunday_start, today_format));

    rows.push(String::new());
    rows.push("Notifications".to_string());
    if state.notif_rows.is_empty() {
        rows.push("  none".to_string());
    } else {
        rows.extend(
            state
                .notif_rows
                .iter()
                .take(3)
                .map(|row| format!("  {row}")),
        );
    }

    rows.push(String::new());
    rows.push("Now playing".to_string());
    if state.media_rows.is_empty() {
        rows.push("  --".to_string());
    } else {
        rows.extend(
            state
                .media_rows
                .iter()
                .take(3)
                .map(|row| format!("  {row}")),
        );
    }

    let m = &state.metrics;
    rows.push(String::new());
    rows.push("System".to_string());
    rows.push(format!(
        "  CPU {}  RAM {}  Temp {}  Disk {}",
        opt_pct(m.cpu),
        opt_pct(m.ram),
        m.temp.map_or_else(|| "--".to_string(), |v| format!("{v}C")),
        opt_pct(m.storage),
    ));
    let net = if state.network.ssid.is_empty() {
        state.network.state.clone()
    } else {
        format!("{} ({})", state.network.state, state.network.ssid)
    };
    let audio = state.audio.lock().map(|g| *g).unwrap_or_default();
    rows.push(format!(
        "  Battery {}  Brightness {}  {}  Volume {}%{}",
        opt_pct(m.battery),
        opt_pct(m.brightness),
        net,
        audio.volume,
        if audio.muted { " (muted)" } else { "" },
    ));

    rows.push(String::new());
    rows.push("Controls".to_string());
    let control_start = rows.len();
    for key in crate::config::CONTROL_ROW_KEYS {
        let (label, _) = control_value(state, key);
        rows.push(format!("  {label}"));
    }
    (rows, control_start)
}

pub(crate) fn volume_osd_rows(volume: u32, muted: bool, panel: &PanelConfig) -> Vec<String> {
    let v = volume.min(100) as u8;
    let label = if muted {
        panel
            .osd_muted_format
            .replace("{value}", &volume.to_string())
    } else {
        panel
            .osd_volume_format
            .replace("{value}", &volume.to_string())
    };
    osd_rows(&label, v, panel)
}

pub(crate) fn brightness_osd_rows(percent: u32, panel: &PanelConfig) -> Vec<String> {
    let label = panel
        .osd_brightness_format
        .replace("{value}", &percent.min(100).to_string());
    osd_rows(&label, percent.min(100) as u8, panel)
}

/// Rows for a notification toast: the formatted headline, then the
/// body lines (bounded) when the body adds information.
pub(crate) fn toast_rows(app: &str, summary: &str, body: &str) -> Vec<String> {
    let headline = match (app.is_empty(), summary.is_empty()) {
        (true, _) => summary.to_string(),
        (_, true) => app.to_string(),
        _ => format!("{app}: {summary}"),
    };
    let mut rows = vec![headline];
    if !body.is_empty() && body != summary {
        rows.extend(body.lines().take(4).map(str::to_string));
    }
    rows
}

/// Shows (or replaces) the transient surface: notification toasts and
/// volume/brightness OSDs live here, never on the popup panel, so they
/// neither steal it from an open popup nor are suppressed by one.
/// Returns false when no transient surface can be created yet (no
/// bar/output), letting callers fall back to the panel path.
fn show_transient(
    state: &mut State,
    title: &str,
    rows: Vec<String>,
    mut panel: PanelConfig,
    delay_ms: u64,
    qh: &wayland_client::QueueHandle<State>,
) -> bool {
    let Some(output_id) = state.bars.first().map(|b| b.id) else {
        return false;
    };
    crate::wayland::ensure_transient_surface(state, output_id, qh);
    if state.transient.surface.is_none() {
        return false;
    }
    panel.title = title.to_string();
    panel.format = "{name}".to_string();
    state.transient.title = panel.title.clone();
    state.transient.rows = rows;
    state.transient.panel = Some(panel);
    state.transient.deadline = Some(Instant::now() + Duration::from_millis(delay_ms));
    // A fresh show animates in; refreshing a showing transient (rapid
    // volume changes) keeps its entrance progress instead of restarting.
    if state.transient.shown_at.is_none() {
        state.transient.shown_at = Some(Instant::now());
    }
    resize_transient(state);
    state.transient.dirty = true;
    true
}

/// Shows a notification toast for a newly arrived notification.
pub(crate) fn show_notification_toast(
    state: &mut State,
    app: &str,
    summary: &str,
    body: &str,
    qh: &wayland_client::QueueHandle<State>,
) {
    let panel = state
        .config
        .popup_panel("notifications")
        .cloned()
        .unwrap_or_else(|| state.config.panel.clone());
    let delay_ms = panel.toast_ms;
    let title = if app.is_empty() {
        "Notification".to_string()
    } else {
        app.to_string()
    };
    let shown = show_transient(
        state,
        &title,
        toast_rows(app, summary, body),
        panel,
        delay_ms,
        qh,
    );
    if std::env::var_os("HYPRRUST_DEBUG_TOAST").is_some() {
        eprintln!("Hyprrust: toast shown={shown} app={app:?} summary={summary:?}");
    }
}

/// Destroys the transient surface and everything showing on it.
pub(crate) fn hide_transient(state: &mut State) {
    crate::wayland::destroy_layer_objects(
        &mut state.transient.buffer,
        &mut state.transient.layer,
        &mut state.transient.surface,
    );
    state.transient = crate::state::TransientState::default();
    state.input.pointer_on_transient = false;
}

/// Resting top margin of the transient surface (below a horizontal
/// bar, or a small inset beside a vertical one).
fn transient_top_margin(state: &State) -> i32 {
    let below_bar = !matches!(
        state.config.bar.position,
        crate::config::BarPosition::Left | crate::config::BarPosition::Right
    );
    if below_bar {
        (state.config.bar.height + state.config.bar.margin_y + 8) as i32
    } else {
        8
    }
}

/// Eased entrance progress (0..1) of the showing transient at `now`.
/// Instant (1.0) when animation is disabled or already finished.
pub(crate) fn transient_progress(state: &State, now: Instant) -> f32 {
    let (Some(shown_at), Some(panel)) = (state.transient.shown_at, state.transient.panel.as_ref())
    else {
        return 1.0;
    };
    if panel.animation_ms == 0 {
        return 1.0;
    }
    let elapsed = now.saturating_duration_since(shown_at).as_secs_f32() * 1000.0;
    ease_progress(elapsed / panel.animation_ms as f32, &panel.easing)
}

/// Next frame deadline while the transient entrance animation runs
/// (None when settled): the runtime wakes at this cadence to redraw.
pub(crate) fn transient_frame_deadline(state: &State, now: Instant) -> Option<Instant> {
    if transient_progress(state, now) >= 1.0 {
        return None;
    }
    let panel = state.transient.panel.as_ref()?;
    let end = state.transient.shown_at? + Duration::from_millis(panel.animation_ms);
    Some((now + Duration::from_millis(16)).min(end))
}

/// Slides the transient surface down into its resting margin as the
/// entrance animation progresses (compositor applies margin on commit).
fn update_transient_margin(state: &State, eased: f32) {
    let Some(layer) = state.transient.layer.as_ref() else {
        return;
    };
    let slide = ((1.0 - eased) * 24.0).round() as i32;
    layer.set_margin(transient_top_margin(state) - slide, 8, 0, 0);
    if let Some(surface) = state.transient.surface.as_ref() {
        surface.commit();
    }
}

/// Expires the transient surface when its deadline passes and steps
/// its slide-in animation while running (runtime tick).
pub(crate) fn tick_transient(state: &mut State, now: Instant) {
    if state.transient.deadline.is_some_and(|d| now >= d) {
        hide_transient(state);
        return;
    }
    let progress = transient_progress(state, now);
    if progress < 1.0 {
        update_transient_margin(state, progress);
        state.transient.dirty = true;
    }
}

/// Sizes the transient surface to its rows (measured like the panel,
/// anchored top-right below/away from the bar by `resize_transient`).
fn resize_transient(state: &mut State) {
    let Some(panel) = state.transient.panel.clone() else {
        return;
    };
    let scale = state.transient_scale();
    let spx = |v: u32| (v as f32 * scale).round() as u32;
    let mut scaled = panel.clone();
    scaled.padding_x = spx(scaled.padding_x);
    scaled.padding_y = spx(scaled.padding_y);
    scaled.title_gap = spx(scaled.title_gap);
    scaled.row_gap = spx(scaled.row_gap);
    scaled.min_width = spx(scaled.min_width);
    scaled.max_width = spx(scaled.max_width);
    scaled.shadow_size = spx(scaled.shadow_size);
    let mut style = state.config.font.style(None);
    let font_factor = panel.font_factor(state.config.font.size);
    style.size *= scale * font_factor;
    style.line_height *= scale * font_factor;
    let line_height = style.line_height.ceil() as u32;
    let rows = state.transient.rows.clone();
    let (pixel_w, pixel_h) = {
        let text = &mut state.text;
        panel_size(&scaled, &rows, line_height, |label| {
            text.measure(label, style, None)
        })
    };
    let (width, height) = (
        (pixel_w as f32 / scale).ceil() as u32,
        (pixel_h as f32 / scale).ceil() as u32,
    );
    if width == state.transient.width && height == state.transient.height {
        return;
    }
    state.transient.width = width;
    state.transient.height = height;
    state.transient.configured = false;
    if let Some(layer) = state.transient.layer.as_ref() {
        layer.set_size(width, height);
        layer.set_margin(transient_top_margin(state), 8, 0, 0);
    }
    if let Some(surface) = state.transient.surface.as_ref() {
        surface.commit();
    }
}

/// Shows (or refreshes) a transient OSD (`volume`/`brightness`) on the
/// transient surface; the popup panel is never touched. Falls back to
/// the legacy panel OSD only when no transient surface exists yet.
pub(crate) fn show_osd(state: &mut State, name: &str, qh: &wayland_client::QueueHandle<State>) {
    let panel = osd_panel_config(state, name);
    let user_defined = state.config.popup_spec(name).is_some();
    let (rows, title) = match name {
        "volume" => (
            state.volume_rows.clone(),
            if user_defined {
                panel.title.clone()
            } else {
                state.config.panel.volume_title.clone()
            },
        ),
        "brightness" => (
            state.brightness_rows.clone(),
            if user_defined {
                panel.title.clone()
            } else {
                state.config.panel.brightness_title.clone()
            },
        ),
        _ => return,
    };
    if rows.is_empty() {
        return;
    }
    let delay_ms = panel.osd_ms;
    if show_transient(state, &title, rows, panel, delay_ms, qh) {
        return;
    }
    // Fallback: the old panel path (no surface/output available yet).
    let deadline = Instant::now() + Duration::from_millis(delay_ms);
    if state.panel.panel_open && state.panel.popup_name == name {
        state.panel.panel_close_deadline = Some(deadline);
        state.panel.panel_dirty = true;
        resize_panel(state);
        return;
    }
    if state.panel.panel_open {
        return;
    }
    open_popup(state, name, None, qh);
    state.panel.panel_close_deadline = Some(deadline);
}

/// (year, month, day, weekday0Mon) for today in local time.
fn today_ymd() -> Option<(i32, u32, u32, usize)> {
    let mut timestamp: libc::time_t = 0;
    unsafe {
        libc::time(&mut timestamp);
        let mut local: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&timestamp, &mut local).is_null() {
            return None;
        }
        let wday_sun0 = ((local.tm_wday % 7) + 7) % 7;
        Some((
            local.tm_year + 1900,
            (local.tm_mon + 1) as u32,
            local.tm_mday as u32,
            (wday_sun0 as usize + 6) % 7,
        ))
    }
}

fn is_leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Builds the calendar popup rows for the current month. `lines`
/// (the popup's `lines` list) may supply 12 month names plus an
/// optional 13th weekday-header line; English defaults otherwise.
pub(crate) fn calendar_rows(
    lines: Option<&[String]>,
    sunday_start: bool,
    today_format: &str,
) -> Vec<String> {
    let Some((year, month, day, _)) = today_ymd() else {
        return vec!["No date".to_string()];
    };
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    // Days-from-civil (Howard Hinnant's algorithm); 1970-01-01 was Thursday.
    let days = {
        let y = if month <= 2 { year - 1 } else { year };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = (month + 9) % 12;
        let doy = (153 * mp + 2) / 5 + day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy as i32;
        era * 146097 + doe - 719468
    };
    let monday_first = ((days % 7 + 7) % 7 + 3) % 7; // Mon=0 .. Sun=6; epoch Thu=3
    let first_wday = if sunday_start {
        (monday_first + 1) % 7
    } else {
        monday_first
    };
    let month_len = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(year) => 29,
        _ => 28,
    };
    let month_name = lines
        .filter(|lines| lines.len() >= 12)
        .map(|lines| lines[(month - 1) as usize].as_str())
        .unwrap_or(MONTHS[(month - 1) as usize]);
    let weekday_header = lines
        .and_then(|lines| lines.get(12))
        .map(String::as_str)
        .unwrap_or(if sunday_start {
            "Su Mo Tu We Th Fr Sa"
        } else {
            "Mo Tu We Th Fr Sa Su"
        });
    let mut rows = vec![format!("{month_name} {year}"), weekday_header.to_string()];
    let mut cells: Vec<String> = (0..first_wday).map(|_| "  ".to_string()).collect();
    for d in 1..=month_len {
        cells.push(if d == day {
            today_format.replace("{day}", &d.to_string())
        } else {
            format!("{d:2}")
        });
    }
    while !cells.is_empty() {
        let take = cells.len().min(7);
        rows.push(cells.drain(..take).collect::<Vec<_>>().join(" "));
        if cells.is_empty() {
            break;
        }
    }
    rows
}

/// Applies the current trigger position without resizing the panel.
pub(crate) fn update_panel_margin(state: &mut State) {
    let Some(layer_surface) = state.panel.panel_layer.as_ref() else {
        return;
    };
    let Some(panel) = active_panel(state) else {
        return;
    };

    let trigger = trigger_x(state);
    let fullscreen = panel.fullscreen
        || matches!(
            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
            Some(PopupSource::Dashboard)
        );
    let (top, right, bottom, left) = if fullscreen {
        (0, 0, 0, 0)
    } else {
        panel_margins(
            &state.config,
            panel,
            state.output_width(),
            state.output_height(),
            state.panel.panel_width,
            state.panel.panel_height,
            trigger,
        )
    };
    layer_surface.set_margin(top, right, bottom, left);

    if let Some(surface) = state.panel.panel_surface.as_ref() {
        surface.commit();
    }
}

/// X position of the module anchoring the open popup.
fn module_rendered(state: &State, index: usize) -> bool {
    state
        .bars
        .iter()
        .any(|b| b.layout.module_left(Some(index)).is_some())
}

fn trigger_x(state: &State) -> Option<u32> {
    crate::render::trigger_x(state)
}

/// Applies a new panel surface size when the content or config changes.
///
/// Sizes are measured in buffer pixels (style and panel geometry scaled);
/// the layer surface is sized logically (pixels / scale) and the buffer
/// is allocated at pixel size by the configure handler.
pub(crate) fn resize_panel(state: &mut State) {
    // Rows may have shrunk (exec refresh, dismissals): keep the
    // selection inside the drawn range.
    let count = panel_row_count(state);
    if count > 0 {
        state.panel.selected_row = state.panel.selected_row.min(count - 1);
    }
    ensure_panel_visible(state);
    let Some(panel) = active_panel(state).cloned() else {
        return;
    };
    let scale = state.panel_scale();
    let spx = |v: u32| (v as f32 * scale).round() as u32;
    let mut style = state.config.font.style(None);
    let font_factor = panel.font_factor(state.config.font.size);
    style.size *= scale * font_factor;
    style.line_height *= scale * font_factor;
    let trigger = trigger_x(state);

    let mut scaled = panel.clone();
    scaled.padding_x = spx(scaled.padding_x);
    scaled.padding_y = spx(scaled.padding_y);
    scaled.title_gap = spx(scaled.title_gap);
    scaled.row_gap = spx(scaled.row_gap);
    scaled.min_width = spx(scaled.min_width);
    scaled.max_width = spx(scaled.max_width);
    scaled.shadow_size = spx(scaled.shadow_size);
    // The wallpaper chooser shows its search query in the title.
    if matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(PopupSource::Wallpaper)
    ) && !state.wallpaper_menu.query.is_empty()
    {
        if scaled.title.is_empty() {
            scaled.title = state.wallpaper_menu.query.clone();
        } else {
            scaled.title = format!("{}: {}", scaled.title, state.wallpaper_menu.query);
        }
    }

    let line_height = style.line_height.ceil() as u32;
    let rows = active_rows(state).to_vec();
    let (mut pixel_w, mut pixel_h) = {
        let text = &mut state.text;
        panel_size(&scaled, &rows, line_height, |label| {
            text.measure(label, style, None)
        })
    };
    // Wallpaper rows carry a thumbnail column (2×line_height + gap).
    if matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(PopupSource::Wallpaper)
    ) {
        pixel_w = pixel_w
            .saturating_add(2 * line_height + spx(8))
            .min(scaled.max_width + 2 * scaled.shadow_size);
        // Plus the color-filter swatch bar above the rows.
        pixel_h = pixel_h.saturating_add(line_height + scaled.row_gap);
    } else if matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(PopupSource::Launcher)
    ) {
        // Launcher rows carry an app-icon thumbnail column.
        pixel_w = pixel_w
            .saturating_add(2 * line_height + spx(8))
            .min(scaled.max_width + 2 * scaled.shadow_size);
    }
    let (mut width, mut height) = (
        (pixel_w as f32 / scale).ceil() as u32,
        (pixel_h as f32 / scale).ceil() as u32,
    );
    // Fullscreen popups (the dashboard, or `fullscreen = true`) take
    // the whole output regardless of their measured content size.
    let fullscreen = panel.fullscreen
        || matches!(
            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
            Some(PopupSource::Dashboard)
        );
    if fullscreen {
        let (ow, oh) = (state.output_width(), state.output_height());
        if ow > 0 && oh > 0 {
            width = ow as u32;
            height = oh as u32;
        }
    }

    if width == state.panel.panel_width
        && height == state.panel.panel_height
        && trigger == state.panel.panel_trigger_x
    {
        return;
    }

    state.panel.panel_width = width;
    state.panel.panel_height = height;
    state.panel.panel_trigger_x = trigger;

    // A size request invalidates the old configure. Do not attach the old
    // buffer until the compositor acknowledges the new size.
    state.panel.panel_configured = false;

    if let Some(layer_surface) = state.panel.panel_layer.as_ref() {
        if fullscreen {
            // Anchor all four edges with a zero size so the compositor
            // stretches the surface over the output (a Top|Left anchor
            // with output size would be pushed aside by the bar's
            // exclusive zone and spill off the opposite edge).
            layer_surface.set_anchor(
                zwlr_layer_surface_v1::Anchor::Top
                    | zwlr_layer_surface_v1::Anchor::Bottom
                    | zwlr_layer_surface_v1::Anchor::Left
                    | zwlr_layer_surface_v1::Anchor::Right,
            );
            layer_surface.set_size(0, 0);
            layer_surface.set_margin(0, 0, 0, 0);
        } else {
            let (top, right, bottom, left) = panel_margins(
                &state.config,
                &panel,
                state.output_width(),
                state.output_height(),
                width,
                height,
                trigger,
            );
            layer_surface.set_anchor(panel_anchor(&panel));
            layer_surface.set_size(width, height);
            layer_surface.set_margin(top, right, bottom, left);
        }
    }

    // Commit with no new buffer so the compositor applies the size and sends
    // a `Configure`; the buffer is reallocated in that handler.
    if let Some(surface) = state.panel.panel_surface.as_ref() {
        surface.commit();
    }
}

/// Refreshes `exec:` rows while a popup is open.
///
/// The command runs on a worker thread (like `custom` modules); results are
/// applied here on the event-loop thread, so a slow command can no longer
/// freeze the bar or the click that opened the popup.
pub(crate) fn refresh_popup(state: &mut State, now: Instant, force: bool) {
    // Apply any completed worker result first. Results that arrive while the
    // popup is closed are dropped rather than shown under a different popup.
    let mut latest = None;
    while let Ok(lines) = state.panel.popup_results.try_recv() {
        state.panel.popup_running = false;
        latest = Some(lines);
    }

    if !state.panel.panel_open {
        return;
    }

    // Clipboard rows are populated by a worker on open (no polling);
    // drain its result here like the exec channel above.
    if matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(PopupSource::Clipboard)
    ) && state.clipboard.drain()
    {
        state.dirty = true;
        resize_panel(state);
    }

    // Wallpaper chooser thumbnails decode on a worker after open.
    if matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(PopupSource::Wallpaper)
    ) && state.wallpaper_menu.drain()
    {
        state.panel.panel_dirty = true;
        resize_panel(state);
    }

    if let Some(lines) = latest
        && lines != state.panel.popup_lines
    {
        state.panel.popup_lines = lines;
        state.dirty = true;
        resize_panel(state);
    }

    let (command, interval) = match state.config.popup(&state.panel.popup_name) {
        Some((_, PopupSource::Exec(command))) => {
            let interval = state
                .config
                .popups
                .iter()
                .find(|popup| popup.name == state.panel.popup_name)
                .and_then(|popup| popup.interval)
                .unwrap_or(30);
            (command.to_string(), interval)
        }
        _ => return,
    };

    if state.panel.popup_running {
        return;
    }
    if !force && now < state.panel.popup_next {
        return;
    }
    state.panel.popup_next = now + Duration::from_secs(interval);

    state.panel.popup_running = true;
    let sender = state.panel.popup_sender.clone();
    std::thread::spawn(move || {
        let lines = actions::capture_lines(&command).unwrap_or_default();
        let _ = sender.send(lines);
    });
}

/// Opens a named popup, anchored at `module` when the caller knows the trigger.
pub(crate) fn open_popup(
    state: &mut State,
    name: &str,
    module: Option<usize>,
    qh: &wayland_client::QueueHandle<crate::state::State>,
) {
    let hover_open = std::mem::take(&mut state.panel.opened_by_hover);
    let Some(_) = state.config.popup(name) else {
        return;
    };
    // IPC/keybind opens pass no module; bar clicks and hover pass
    // one. Keyboard-opened panels ignore pointer-leave auto-close.
    let keyboard_open = module.is_none();

    let module = module
        .filter(|index| {
            state
                .config
                .runtime_modules
                .get(*index)
                .and_then(ModuleConfig::popup_name)
                == Some(name)
                && module_rendered(state, *index)
        })
        .or_else(|| {
            state
                .config
                .runtime_modules
                .iter()
                .enumerate()
                .find_map(|(index, module)| {
                    (module.popup_name() == Some(name) && module_rendered(state, index))
                        .then_some(index)
                })
        });

    if module.is_none() {
        // The built-in Bluetooth popup keeps working even if its module hit
        // box was not recorded for some reason. OSD popups (volume,
        // brightness) have no trigger module by design.
        let osd = matches!(name, "volume" | "brightness");
        // Keybind-only popups (clipboard history, Wi-Fi networks,
        // wallpaper chooser) have no trigger module by design; they
        // anchor at the bar edge like OSDs.
        let keybound_only = matches!(
            state.config.popup(name).map(|(_, s)| s),
            Some(
                PopupSource::Clipboard
                    | PopupSource::Network
                    | PopupSource::Wallpaper
                    | PopupSource::Dashboard
            )
        );
        if !osd
            && !keybound_only
            && (name != "bluetooth" || !state.bars.iter().any(|b| b.layout.has_bluetooth()))
        {
            return;
        }
    }

    if state.panel.panel_open
        && state.panel.popup_name == name
        && state.panel.popup_module == module
    {
        return;
    }

    state.panel.selected_row = 0;
    state.panel.popup_name = name.to_string();
    state.panel.popup_module = module;
    state.panel.panel_open = true;
    state.panel.popup_keyboard = keyboard_open;
    state.panel.animation_deadline = Some(Instant::now());
    state.panel.panel_close_deadline = None;
    state.panel.hover_pending = None;
    state.panel.popup_next = Instant::now();
    state.dirty = true;

    if let Some((_, PopupSource::Bluetooth)) = state.config.popup(name) {
        sync_bluetooth(state);
    }
    if let Some((_, source)) = state.config.popup(name) {
        match source {
            PopupSource::Calendar => {
                let spec = state.config.popup_spec(name).cloned();
                let lines = spec.as_ref().and_then(|s| s.lines.clone());
                let sunday_start = spec
                    .as_ref()
                    .is_some_and(|s| matches!(s.week_start.as_deref(), Some("sunday" | "sun")));
                let today_format = spec
                    .as_ref()
                    .and_then(|s| s.today_format.as_deref())
                    .unwrap_or("[{day}]");
                state.calendar_rows = calendar_rows(lines.as_deref(), sunday_start, today_format);
            }
            PopupSource::Control => state.control_rows = control_rows(state),
            PopupSource::Dashboard => {
                let (rows, start) = build_dashboard_rows(state);
                state.dashboard_rows = rows;
                state.dashboard_control_start = start;
            }
            PopupSource::Launcher => {
                let spec = state.config.popup_spec(name).cloned();
                state
                    .launcher
                    .configure(spec.as_ref(), state.config.panel.max_rows);
                state.launcher.refresh(true);
                // Row 0 is the search header; start on the first entry.
                state.panel.selected_row = usize::from(state.launcher.rows.len() > 1);
            }
            PopupSource::Clipboard => {
                let spec = state.config.popup_spec(name).cloned();
                state.clipboard.configure(spec.as_ref());
                state.clipboard.request_refresh();
            }
            PopupSource::Network => {
                state.network_password = None;
                sync_network_rows(state);
                if let Some(monitor) = state.dbus_monitor.as_mut() {
                    monitor.request_ap_scan();
                }
                // Row 0 is the header; start on the first access point.
                state.panel.selected_row = usize::from(state.network_rows.len() > 1);
            }
            PopupSource::Wallpaper => {
                let dirs = wallpaper_choice_dirs(state, name);
                let entries = crate::wallpaper::scan_entries(&dirs);
                state.wallpaper_menu.refresh(entries);
            }
            _ => {}
        }
    }
    // Bind the panel surface to the trigger module's output.
    if let Some(bar) = state.bars.iter().find(|b| {
        b.layout.module_left(module).is_some() || (name == "bluetooth" && b.layout.has_bluetooth())
    }) {
        let output_id = bar.id;
        crate::wayland::ensure_panel_output(state, output_id, qh);
    }
    update_panel_keyboard_focus_inner(state, hover_open);
    resize_panel(state);
    refresh_popup(state, Instant::now(), true);
}

/// Focus rule for the panel: closed takes no keyboard; text fields and
/// key/IPC-opened popups take exclusive focus (they must receive keys
/// immediately); pointer-opened non-text popups stay on demand (a click
/// focuses them). Also keeps IME text-input in sync with the field.
pub(crate) fn update_panel_keyboard_focus(state: &mut State) {
    update_panel_keyboard_focus_inner(state, false);
}

fn update_panel_keyboard_focus_inner(state: &mut State, hover_open: bool) {
    let exclusive = state.panel.panel_open
        && (!hover_open
            || state.network_password.is_some()
            || matches!(
                state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                Some(
                    PopupSource::Launcher
                        | PopupSource::Wallpaper
                        | PopupSource::Dashboard
                        | PopupSource::Clipboard
                )
            ));
    let mode = if !state.panel.panel_open {
        zwlr_layer_surface_v1::KeyboardInteractivity::None
    } else if exclusive {
        zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive
    } else {
        zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand
    };
    if let Some(layer) = state.panel.panel_layer.as_ref() {
        layer.set_keyboard_interactivity(mode);
        if let Some(surface) = state.panel.panel_surface.as_ref() {
            surface.commit();
        }
    }
    crate::wayland::sync_text_input(state);
}

/// Closes the current popup and starts the reveal animation.
pub(crate) fn close_panel(state: &mut State) {
    if !state.panel.panel_open {
        return;
    }
    state.network_password = None;
    state.input.repeat.clear();
    state.panel.popup_keyboard = false;
    state.panel.panel_open = false;
    update_panel_keyboard_focus(state);
    state.panel.selected_row = 0;
    state.panel.animation_deadline = Some(Instant::now());
    state.panel.panel_close_deadline = None;
    state.panel.hover_pending = None;
    state.dirty = true;
}

/// Total rows in the active popup. Selection can reach every row;
/// drawing shows a `max_rows` window starting at `scroll_offset`.
pub(crate) fn panel_row_count(state: &State) -> usize {
    active_rows(state).len()
}

/// Keeps the selection inside the drawn window: scrolls just
/// enough that `selected_row` is visible, then clamps the offset
/// to the last full window.
pub(crate) fn ensure_panel_visible(state: &mut State) {
    let count = panel_row_count(state);
    // The dashboard draws every row (fullscreen); never scroll it.
    let is_dashboard = matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(PopupSource::Dashboard)
    );
    let max_rows = if is_dashboard {
        count.max(1)
    } else {
        active_panel(state).map(|p| p.max_rows).unwrap_or(1).max(1)
    };
    let selected = state.panel.selected_row;
    if selected < state.panel.scroll_offset {
        state.panel.scroll_offset = selected;
    } else if selected >= state.panel.scroll_offset + max_rows {
        state.panel.scroll_offset = selected + 1 - max_rows;
    }
    let max_offset = count.saturating_sub(max_rows);
    if state.panel.scroll_offset > max_offset {
        state.panel.scroll_offset = max_offset;
    }
}

/// Row index under a panel-local pointer position, if any. Geometry mirrors
/// `draw_panel` in logical surface coordinates.
pub(crate) fn panel_row_at(state: &State, x: f64, y: f64) -> Option<usize> {
    // The dashboard draws all rows; the legacy panel's max_rows must
    // not cap hit-testing below the visible fullscreen content.
    let mut dashboard_panel;
    let panel = if matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(PopupSource::Dashboard)
    ) {
        dashboard_panel = active_panel(state)?.clone();
        dashboard_panel.max_rows = active_rows(state).len().max(1);
        &dashboard_panel
    } else {
        active_panel(state)?
    };
    let style = state.config.font.style(None);
    let line_height = style.line_height.ceil() as u32;
    // The wallpaper chooser draws a color-filter bar above its rows.
    let top_extra = if matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(PopupSource::Wallpaper)
    ) {
        line_height.saturating_add(panel.row_gap)
    } else {
        0
    };
    row_at(
        panel,
        line_height,
        state.panel.panel_width,
        active_rows(state).len(),
        x,
        y,
        top_extra,
        state.panel.scroll_offset,
    )
}

/// Pure hit-test core of `panel_row_at`: the visible window is
/// capped by `panel.max_rows` below `top_extra`, exactly like
/// drawing, so clicks can never resolve to a row that is not
/// drawn. Returns the absolute row index (`scroll` + visible).
#[allow(clippy::too_many_arguments)]
fn row_at(
    panel: &PanelConfig,
    line_height: u32,
    panel_width: u32,
    total_rows: usize,
    x: f64,
    y: f64,
    top_extra: u32,
    scroll: usize,
) -> Option<usize> {
    let margin = panel.shadow_size;
    let mut top = margin.saturating_add(panel.padding_y);
    if !panel.title.is_empty() {
        top = top
            .saturating_add(line_height)
            .saturating_add(panel.title_gap);
    }
    top = top.saturating_add(top_extra);
    let stride = line_height.saturating_add(panel.row_gap).max(1);
    let y = y as i32;
    if y < top as i32 {
        return None;
    }
    let rel = (y - top as i32) as u32;
    if rel % stride >= line_height {
        return None;
    }
    let left = margin.saturating_add(panel.padding_x) as f64;
    let right = (panel_width.saturating_sub(margin + panel.padding_x)) as f64;
    if x < left || (panel_width > 0 && x > right) {
        return None;
    }
    let visible = (rel / stride) as usize;
    if visible >= panel.max_rows {
        return None;
    }
    let row = scroll + visible;
    (row < total_rows).then_some(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ease_progress_curves() {
        // Endpoints hold for every curve; linear is identity.
        for curve in ["linear", "ease-out", "ease-in", "ease-in-out", "bogus"] {
            assert_eq!(ease_progress(0.0, curve), 0.0, "{curve} at 0");
            assert_eq!(ease_progress(1.0, curve), 1.0, "{curve} at 1");
        }
        assert_eq!(ease_progress(0.3, "linear"), 0.3);
        // ease-out starts fast: past halfway by progress 0.3.
        assert!(ease_progress(0.3, "ease-out") > 0.6);
        assert!(ease_progress(0.3, "ease-out") > ease_progress(0.3, "linear"));
        // ease-in starts slow; ease-in-out is symmetric around 0.5.
        assert!(ease_progress(0.3, "ease-in") < 0.1);
        assert!((ease_progress(0.5, "ease-in-out") - 0.5).abs() < 1e-6);
        assert!(
            (ease_progress(0.25, "ease-in-out") + ease_progress(0.75, "ease-in-out") - 1.0).abs()
                < 1e-6
        );
        // Unknown curves fall back to ease-out; inputs clamp.
        assert_eq!(ease_progress(0.3, "bogus"), ease_progress(0.3, "ease-out"));
        assert_eq!(ease_progress(-1.0, "ease-out"), 0.0);
        assert_eq!(ease_progress(2.0, "ease-out"), 1.0);
        // Monotonic non-decreasing across the range.
        let mut prev = 0.0;
        for i in 0..=20 {
            let v = ease_progress(i as f32 / 20.0, "ease-in-out");
            assert!(v >= prev, "monotonic at {i}");
            prev = v;
        }
    }

    #[test]
    fn toast_rows_headline_and_body_rules() {
        // App + summary headline, body appended once.
        assert_eq!(
            toast_rows("Mail", "Hello", "Body text"),
            vec!["Mail: Hello".to_string(), "Body text".to_string()]
        );
        // Empty app falls back to the summary; a body equal to the
        // summary is not duplicated.
        assert_eq!(toast_rows("", "Hello", "Hello"), vec!["Hello".to_string()]);
        // Empty summary falls back to the app; multiline bodies are
        // bounded to four lines.
        assert_eq!(
            toast_rows("Mail", "", "a\nb\nc\nd\ne"),
            vec![
                "Mail".to_string(),
                "a".to_string(),
                "b".to_string(),
                "c".to_string(),
                "d".to_string()
            ]
        );
        // Nothing to say still yields one (empty) headline row.
        assert_eq!(toast_rows("", "", ""), vec![String::new()]);
    }

    #[test]
    fn row_at_caps_by_max_rows_and_skips_gaps() {
        let panel = PanelConfig {
            title: String::new(),
            max_rows: 2,
            ..Default::default()
        };
        // padding_y=8, no title: row0 = y8..26, gap 26..28, row1 = 28..46.
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 10.0, 0, 0), Some(0));
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 27.0, 0, 0), None);
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 30.0, 0, 0), Some(1));
        // Row 2 exists in the data but is past max_rows: not clickable.
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 50.0, 0, 0), None);
        assert_eq!(row_at(&panel, 18, 200, 5, 500.0, 10.0, 0, 0), None);
        assert_eq!(row_at(&panel, 18, 200, 5, 5.0, 10.0, 0, 0), None);
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 4.0, 0, 0), None);

        // With a title, rows start below title + gap (28 in this config).
        let titled = PanelConfig {
            title: "T".to_string(),
            ..Default::default()
        };
        assert_eq!(row_at(&titled, 18, 200, 5, 50.0, 10.0, 0, 0), None);
        assert_eq!(row_at(&titled, 18, 200, 5, 50.0, 30.0, 0, 0), Some(0));

        // Scroll offset shifts the visible window; top_extra (the
        // wallpaper filter bar) pushes rows down by one stride.
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 10.0, 0, 3), Some(3));
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 30.0, 0, 3), Some(4));
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 30.0, 0, 4), None);
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 10.0, 26, 0), None);
        assert_eq!(row_at(&panel, 18, 200, 5, 50.0, 36.0, 26, 0), Some(0));
    }

    #[test]
    fn panel_left_margin_follows_centered_bar() {
        let config = Config::default();
        let panel = PanelConfig::default();
        assert_eq!(
            panel_left_margin(&config, &panel, 1920, 229, Some(560)),
            1020
        );
        assert_eq!(
            panel_left_margin(&config, &panel, 1920, 800, Some(560)),
            1020
        );
        assert_eq!(panel_left_margin(&config, &panel, 0, 229, Some(560)), 0);
    }

    #[test]
    fn vertical_panel_top_clamped_to_screen() {
        let mut config = Config::default();
        config.bar.position = crate::config::BarPosition::Left;
        config.bar.width = 48;
        let panel = PanelConfig {
            offset_x: 0,
            offset_y: 0,
            ..Default::default()
        };
        // Trigger near the bottom (e.g. Bluetooth): a 300px panel on a
        // 1080px screen must start at 780, not slide off the edge.
        let (top, _, _, left) = panel_margins(&config, &panel, 1920, 1080, 200, 300, Some(950));
        assert_eq!(top, 780);
        assert_eq!(left, 48);
        // Trigger near the top stays put; oversized panels pin to 0.
        let (top, _, _, _) = panel_margins(&config, &panel, 1920, 1080, 200, 300, Some(40));
        assert_eq!(top, 40);
        let (top, _, _, _) = panel_margins(&config, &panel, 1920, 1080, 200, 2000, Some(950));
        assert_eq!(top, 0);
    }

    #[test]
    fn osd_rows_use_configured_bar_and_labels() {
        let mut panel = PanelConfig {
            osd_bar: "#-".to_string(),
            osd_bar_cells: 10,
            ..Default::default()
        };
        let rows = volume_osd_rows(50, false, &panel);
        assert_eq!(
            rows,
            vec!["Volume 50%".to_string(), "#####-----".to_string()]
        );
        let rows = brightness_osd_rows(25, &panel);
        assert_eq!(rows[0], "Brightness 25%");
        assert_eq!(rows[1], "##--------");

        panel.osd_volume_format = "Vol {value}".to_string();
        panel.osd_muted_format = "Silent".to_string();
        assert_eq!(volume_osd_rows(40, false, &panel)[0], "Vol 40");
        assert_eq!(volume_osd_rows(40, true, &panel)[0], "Silent");
    }

    #[test]
    fn panel_size_follows_content() {
        let config = Config::default();
        let measure = |text: &str| text.chars().count() as u32 * 12;

        assert_eq!(panel_size(&config.panel, &[], 24, measure), (228, 66));
        assert_eq!(
            panel_size(&config.panel, &["X".to_string()], 24, measure),
            (228, 66)
        );

        let devices: Vec<String> = (0..5).map(|_| "A".repeat(30)).collect();
        assert_eq!(panel_size(&config.panel, &devices, 24, measure), (384, 144));
    }

    #[test]
    fn panel_size_respects_configured_rows_and_title() {
        let mut config = Config::default();
        config.panel.title = String::new();
        config.panel.max_rows = 2;
        config.panel.min_width = 100;
        let measure = |text: &str| text.chars().count() as u32 * 12;

        let devices: Vec<String> = (0..5).map(|_| "A".repeat(5)).collect();
        assert_eq!(panel_size(&config.panel, &devices, 24, measure), (100, 66));
    }

    #[test]
    fn static_pick_stays_visible_to_the_next_reload() {
        // Regression: syncing a static pick into the in-memory
        // config made the triggered reload compare equal, so the
        // new frame was never reconciled and the old image stayed
        // on screen. Animated picks must stay synced (no double
        // engine start on reload).
        let dir = std::env::temp_dir().join(format!("hyprrust-static-pick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        let old_img = dir.join("old.jpg");
        let new_img = dir.join("new.jpg");
        for img in [&old_img, &new_img] {
            std::fs::write(img, include_bytes!("../tests/fixtures/tiny-red-2x2.jpg")).unwrap();
        }
        let old_path = old_img.display().to_string();
        let new_path = new_img.display().to_string();
        std::fs::write(
            &cfg,
            format!("[wallpaper]\npath = \"{old_path}\"\nengine = \"\"\n"),
        )
        .unwrap();
        let current = Config::load_from(&cfg).unwrap();

        // Static pick: file rewritten, pick synced the way
        // wallpaper_activate does — the reload must still see a
        // change so apply_config reconciles the new frame.
        crate::wallpaper::set_wallpaper_keys(&cfg, &[("path", &new_path), ("engine", "")]).unwrap();
        let mut synced = current.clone();
        let mut paused = true;
        sync_wallpaper_pick(
            &mut synced.wallpaper,
            &mut paused,
            crate::wallpaper::WallKind::Static,
            new_path.clone(),
        );
        let next = Config::reload_from(&cfg, &synced)
            .unwrap()
            .expect("static pick must be visible to the next reload");
        assert_eq!(next.wallpaper.path.as_deref(), Some(new_path.as_str()));
        assert_eq!(next.wallpaper.engine, "");

        // Animated pick: synced, so the reload is a no-op and the
        // engine just launched is not relaunched.
        let engine_dir = dir.display().to_string();
        crate::wallpaper::set_wallpaper_keys(&cfg, &[("engine", &engine_dir)]).unwrap();
        let mut synced = next;
        let mut paused = true;
        sync_wallpaper_pick(
            &mut synced.wallpaper,
            &mut paused,
            crate::wallpaper::WallKind::Animated,
            engine_dir,
        );
        assert!(!paused);
        assert_eq!(Config::reload_from(&cfg, &synced).unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
