//! Transient toast/OSD surface: content rows, timing, and geometry.

use std::time::{Duration, Instant};

use crate::{
    config::PanelConfig,
    panel::{ease_progress, open_popup, panel_size, resize_panel},
    state::State,
};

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

pub(super) fn opt_pct(value: Option<u32>) -> String {
    value.map_or_else(|| "--".to_string(), |v| format!("{v}%"))
}

/// Builds fullscreen-dashboard rows: date/time, calendar, recent
/// notifications, now-playing, system status, then the canonical
/// control rows (clickable via `popup_row_action`). Returns the rows
/// plus the index where the control section starts.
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
