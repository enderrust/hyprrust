//! Bluetooth panel sizing, placement, and open/close state transitions.

use std::time::Instant;

use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;

use crate::{
    config::{BarAlign, Config, ModuleKind, PanelPosition},
    state::State,
    wayland::sync_bluetooth,
};

/// Returns the panel size needed for the configured title and device list.
///
/// Width follows the measured longest visible line; height follows the row
/// count. The comparator is injected so tests do not need system fonts.
pub(crate) fn panel_size<F>(config: &Config, devices: &[String], mut measure: F) -> (u32, u32)
where
    F: FnMut(&str) -> u32,
{
    let panel = &config.panel;
    let style = config.font.style(None);
    let line_height = style.line_height.ceil() as u32;

    let mut max_width = if panel.title.is_empty() {
        0
    } else {
        measure(&panel.title)
    };

    let rows = if devices.is_empty() {
        max_width = max_width.max(measure(&panel.empty));
        1
    } else {
        let rows = devices.len().min(panel.max_rows);
        for device in devices.iter().take(rows) {
            let row = panel.format.replace("{name}", device);
            max_width = max_width.max(measure(&row));
        }
        rows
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
pub(crate) fn panel_anchor(config: &Config) -> zwlr_layer_surface_v1::Anchor {
    let anchor = match config.panel.position {
        PanelPosition::Below => zwlr_layer_surface_v1::Anchor::Top,
        PanelPosition::Above => zwlr_layer_surface_v1::Anchor::Bottom,
    };
    anchor | zwlr_layer_surface_v1::Anchor::Left
}

/// Margins `(top, right, bottom, left)` that attach the panel to the bar.
pub(crate) fn panel_margins(
    config: &Config,
    output_width: i32,
    panel_width: u32,
    trigger_x: Option<u32>,
) -> (i32, i32, i32, i32) {
    let panel = &config.panel;
    let vertical = match panel.position {
        PanelPosition::Below => (panel.offset_y, 0),
        PanelPosition::Above => (0, panel.offset_y),
    };

    let left = panel_left_margin(config, output_width, panel_width, trigger_x);
    (vertical.0, 0, vertical.1, left)
}

/// Left margin that puts the panel under the Bluetooth module.
pub(crate) fn panel_left_margin(
    config: &Config,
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
    let desired = bar_left + trigger_x.unwrap_or(0) as i32 + config.panel.offset_x
        - config.panel.shadow_size as i32;

    desired
        .min((output_width - panel_width as i32).max(0))
        .max(0)
}

/// Applies the current trigger position without resizing the panel.
pub(crate) fn update_panel_margin(state: &mut State) {
    let Some(layer_surface) = state.panel_layer.as_ref() else {
        return;
    };

    let (top, right, bottom, left) = panel_margins(
        &state.config,
        state.output_width,
        state.panel_width,
        state.panel_trigger_x,
    );
    layer_surface.set_margin(top, right, bottom, left);

    if let Some(surface) = state.panel_surface.as_ref() {
        surface.commit();
    }
}

/// Applies a new panel surface size when the content or config changes.
pub(crate) fn resize_panel(state: &mut State) {
    let devices = state.bluetooth_devices.clone();
    let style = state.config.font.style(None);
    let trigger = state.bar_layout.bluetooth_trigger();

    let (width, height) = {
        let config = &state.config;
        let text = &mut state.text;
        panel_size(config, &devices, |label| text.measure(label, style, None))
    };

    if width == state.panel_width
        && height == state.panel_height
        && trigger == state.panel_trigger_x
    {
        return;
    }

    state.panel_width = width;
    state.panel_height = height;
    state.panel_trigger_x = trigger;

    // A size request invalidates the old configure. Do not attach the old
    // buffer until the compositor acknowledges the new size.
    state.panel_configured = false;

    if let Some(layer_surface) = state.panel_layer.as_ref() {
        let (top, right, bottom, left) =
            panel_margins(&state.config, state.output_width, width, trigger);
        layer_surface.set_size(width, height);
        layer_surface.set_margin(top, right, bottom, left);
    }

    // Commit with no new buffer so the compositor applies the size and sends
    // a `Configure`; the buffer is reallocated in that handler.
    if let Some(surface) = state.panel_surface.as_ref() {
        surface.commit();
    }
}

/// Opens or closes the panel and starts the reveal animation.
pub(crate) fn set_panel_open(state: &mut State, open: bool) {
    if state.panel_open == open {
        return;
    }

    // Without a configured and rendered Bluetooth module there is nothing to
    // anchor to. Checking both also rejects a stale layout after a reload.
    if open
        && (!state.bar_layout.has_bluetooth()
            || !state
                .config
                .modules
                .iter()
                .any(|module| module.kind == ModuleKind::Bluetooth))
    {
        return;
    }

    state.panel_open = open;
    state.animation_deadline = Some(Instant::now());
    state.panel_close_deadline = None;
    state.dirty = true;

    if open {
        sync_bluetooth(state);
        resize_panel(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_left_margin_follows_centered_bar() {
        let config = Config::default();
        assert_eq!(panel_left_margin(&config, 1920, 229, Some(560)), 1020);
        assert_eq!(panel_left_margin(&config, 1920, 800, Some(560)), 1020);
        assert_eq!(panel_left_margin(&config, 0, 229, Some(560)), 0);
    }

    #[test]
    fn panel_size_follows_content() {
        let config = Config::default();
        let measure = |text: &str| text.chars().count() as u32 * 12;

        assert_eq!(panel_size(&config, &[], measure), (228, 66));
        assert_eq!(panel_size(&config, &["X".to_string()], measure), (228, 66));

        let devices: Vec<String> = (0..5).map(|_| "A".repeat(30)).collect();
        assert_eq!(panel_size(&config, &devices, measure), (384, 144));
    }

    #[test]
    fn panel_size_respects_configured_rows_and_title() {
        let mut config = Config::default();
        config.panel.title = String::new();
        config.panel.max_rows = 2;
        config.panel.min_width = 100;
        let measure = |text: &str| text.chars().count() as u32 * 12;

        let devices: Vec<String> = (0..5).map(|_| "A".repeat(5)).collect();
        assert_eq!(panel_size(&config, &devices, measure), (100, 66));
    }
}
