//! Popup panel sizing, placement, content, and open/close transitions.
//!
//! The Bluetooth panel is the built-in popup named `bluetooth`. Any module can
//! name another popup, and the same surface renders whichever one is open.

use std::time::{Duration, Instant};

use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;

use crate::{
    actions,
    config::{BarAlign, Config, ModuleConfig, PanelConfig, PanelPosition, PopupSource},
    state::State,
    wayland::sync_bluetooth,
};

/// Replaces row placeholders in a popup template.
pub(crate) fn fill_row(template: &str, row: &str, index: usize) -> String {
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
        Some(PopupSource::Control) => CONTROL_ROW_ACTIONS
            .get(row)
            .copied()
            .flatten()
            .map(str::to_string),
        _ => None,
    }
}

/// Fixed control-center row actions (index-aligned with `control_rows`).
const CONTROL_ROW_ACTIONS: [Option<&str>; 10] = [
    Some("audio:mute"),
    Some("audio:down"),
    Some("audio:up"),
    None,
    Some("brightness:down"),
    Some("brightness:up"),
    Some("wifi:toggle"),
    Some("bluetooth:toggle"),
    Some("idle:toggle"),
    Some("notifications:dnd"),
];

/// Builds the control-center rows from live state.
pub(crate) fn control_rows(state: &State) -> Vec<String> {
    let audio = state.audio.lock().map(|g| *g).unwrap_or_default();
    let volume = if audio.muted {
        "Volume muted".to_string()
    } else {
        format!("Volume {}%", audio.volume)
    };
    let brightness = match state.metrics.brightness {
        Some(v) => format!("Brightness {v}%"),
        None => "Brightness --".to_string(),
    };
    let wifi_on = state.network.state == "connected" && state.network.interface.starts_with("wl");
    let bluetooth = match state.bluetooth_on {
        Some(true) => "Bluetooth: On",
        Some(false) => "Bluetooth: Off",
        None => "Bluetooth: -",
    };
    let idle = if state.idle_inhibitor.is_some() {
        "Idle inhibitor: On"
    } else {
        "Idle inhibitor: Off"
    };
    let silent = state
        .dbus_monitor
        .as_ref()
        .map(|m| m.notifications_silent())
        .unwrap_or(false);
    vec![
        volume,
        "Volume -".to_string(),
        "Volume +".to_string(),
        brightness,
        "Brightness -".to_string(),
        "Brightness +".to_string(),
        format!("Wi-Fi: {}", if wifi_on { "On" } else { "Off" }),
        bluetooth.to_string(),
        idle.to_string(),
        format!("Notifications: {}", if silent { "Muted" } else { "On" }),
    ]
}

/// OSD rows: a label and a 20-cell block bar.
fn osd_rows(label: &str, percent: u8) -> Vec<String> {
    let filled = (usize::from(percent.min(100)) * 20 / 100).min(20);
    let bar: String = "█".repeat(filled) + &"░".repeat(20 - filled);
    vec![label.to_string(), bar]
}

pub(crate) fn volume_osd_rows(volume: u32, muted: bool) -> Vec<String> {
    let v = volume.min(100) as u8;
    if muted {
        osd_rows("Muted", v)
    } else {
        osd_rows(&format!("Volume {volume}%"), v)
    }
}

pub(crate) fn brightness_osd_rows(percent: u32) -> Vec<String> {
    osd_rows(
        &format!("Brightness {}%", percent.min(100)),
        percent.min(100) as u8,
    )
}

/// Shows (or refreshes) a transient OSD popup (`volume`/`brightness`)
/// that closes itself after a short deadline.
pub(crate) fn show_osd(state: &mut State, name: &str, qh: &wayland_client::QueueHandle<State>) {
    let deadline = Instant::now() + Duration::from_millis(1400);
    if state.panel.panel_open && state.panel.popup_name == name {
        state.panel.panel_close_deadline = Some(deadline);
        state.panel.panel_dirty = true;
        resize_panel(state);
        return;
    }
    // Don't steal the surface from a click-opened popup.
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

/// Builds the calendar popup rows for the current month.
pub(crate) fn calendar_rows() -> Vec<String> {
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
    let first_wday = ((days % 7 + 7) % 7 + 3) % 7; // Mon=0 .. Sun=6; epoch Thu=3
    let month_len = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(year) => 29,
        _ => 28,
    };
    let mut rows = vec![
        format!("{} {year}", MONTHS[(month - 1) as usize]),
        "Mo Tu We Th Fr Sa Su".to_string(),
    ];
    let mut cells: Vec<String> = (0..first_wday).map(|_| "  ".to_string()).collect();
    for d in 1..=month_len {
        cells.push(if d == day {
            format!("[{d}]")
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
    let (top, right, bottom, left) = panel_margins(
        &state.config,
        panel,
        state.output_width(),
        state.output_height(),
        state.panel.panel_width,
        state.panel.panel_height,
        trigger,
    );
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
    let Some(panel) = active_panel(state).cloned() else {
        return;
    };
    let scale = state.panel_scale();
    let spx = |v: u32| (v as f32 * scale).round() as u32;
    let mut style = state.config.font.style(None);
    style.size *= scale;
    style.line_height *= scale;
    let trigger = trigger_x(state);

    let mut scaled = panel.clone();
    scaled.padding_x = spx(scaled.padding_x);
    scaled.padding_y = spx(scaled.padding_y);
    scaled.title_gap = spx(scaled.title_gap);
    scaled.row_gap = spx(scaled.row_gap);
    scaled.min_width = spx(scaled.min_width);
    scaled.max_width = spx(scaled.max_width);
    scaled.shadow_size = spx(scaled.shadow_size);

    let line_height = style.line_height.ceil() as u32;
    let rows = active_rows(state).to_vec();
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
        let (top, right, bottom, left) = panel_margins(
            &state.config,
            &panel,
            state.output_width(),
            state.output_height(),
            width,
            height,
            trigger,
        );
        layer_surface.set_size(width, height);
        layer_surface.set_margin(top, right, bottom, left);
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
    let Some(_) = state.config.popup(name) else {
        return;
    };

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
        if !osd && (name != "bluetooth" || !state.bars.iter().any(|b| b.layout.has_bluetooth())) {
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
    state.panel.animation_deadline = Some(Instant::now());
    state.panel.panel_close_deadline = None;
    state.panel.popup_next = Instant::now();
    state.dirty = true;

    if let Some((_, PopupSource::Bluetooth)) = state.config.popup(name) {
        sync_bluetooth(state);
    }
    if let Some((_, source)) = state.config.popup(name) {
        match source {
            PopupSource::Calendar => state.calendar_rows = calendar_rows(),
            PopupSource::Control => state.control_rows = control_rows(state),
            PopupSource::Launcher => {
                state.launcher.refresh(true);
                // Row 0 is the search header; start on the first entry.
                state.panel.selected_row = usize::from(state.launcher.rows.len() > 1);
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
    // The launcher takes exclusive keyboard focus while open so typing
    // works immediately; every other popup restores OnDemand.
    let exclusive = matches!(
        state.config.popup(name).map(|(_, s)| s),
        Some(PopupSource::Launcher)
    );
    set_panel_keyboard_exclusive(state, exclusive);
    resize_panel(state);
    refresh_popup(state, Instant::now(), true);
}

/// Switches the panel layer between exclusive (launcher typing) and
/// on-demand keyboard interactivity.
fn set_panel_keyboard_exclusive(state: &State, exclusive: bool) {
    let Some(layer) = state.panel.panel_layer.as_ref() else {
        return;
    };
    layer.set_keyboard_interactivity(if exclusive {
        zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive
    } else {
        zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand
    });
    if let Some(surface) = state.panel.panel_surface.as_ref() {
        surface.commit();
    }
}

/// Closes the current popup and starts the reveal animation.
pub(crate) fn close_panel(state: &mut State) {
    if !state.panel.panel_open {
        return;
    }
    set_panel_keyboard_exclusive(state, false);
    state.panel.panel_open = false;
    state.panel.selected_row = 0;
    state.panel.animation_deadline = Some(Instant::now());
    state.panel.panel_close_deadline = None;
    state.dirty = true;
}

/// Number of rows the active popup would draw.
pub(crate) fn panel_row_count(state: &State) -> usize {
    active_rows(state).len().min(
        active_panel(state)
            .map(|p| p.max_rows)
            .unwrap_or(usize::MAX),
    )
}

/// Row index under a panel-local pointer position, if any. Geometry mirrors
/// `draw_panel` in logical surface coordinates.
pub(crate) fn panel_row_at(state: &State, x: f64, y: f64) -> Option<usize> {
    let panel = active_panel(state)?;
    let style = state.config.font.style(None);
    let line_height = style.line_height.ceil() as u32;
    let margin = panel.shadow_size;
    let mut top = margin.saturating_add(panel.padding_y);
    if !panel.title.is_empty() {
        top = top
            .saturating_add(line_height)
            .saturating_add(panel.title_gap);
    }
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
    let right = (state
        .panel
        .panel_width
        .saturating_sub(margin + panel.padding_x)) as f64;
    if x < left || (state.panel.panel_width > 0 && x > right) {
        return None;
    }
    let row = (rel / stride) as usize;
    (row < active_rows(state).len()).then_some(row)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
