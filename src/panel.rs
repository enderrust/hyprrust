//! Bluetooth panel sizing and open/close state transitions.

use std::time::Instant;

use crate::{layout::*, state::State, text::LINE_HEIGHT, wayland::sync_bluetooth};

/// Returns the panel size needed for the current title and device list.
///
/// Width follows the measured longest visible line; height follows the row
/// count. The comparator is injected so tests do not need system fonts.
pub(crate) fn panel_size<F>(devices: &[String], mut measure: F) -> (u32, u32)
where
    F: FnMut(&str) -> u32,
{
    let mut max_width = measure("BLUETOOTH DEVICES");
    let mut rows = 0;

    if devices.is_empty() {
        max_width = max_width.max(measure("NO DEVICES"));
    } else {
        for device in devices.iter().take(PANEL_MAX_DEVICES) {
            max_width = max_width.max(measure(device).min(PANEL_MAX_TEXT_WIDTH));
            rows += 1;
        }
    }

    let width = (max_width + PANEL_PAD_X).max(PANEL_MIN_WIDTH);
    let height = if rows == 0 {
        PANEL_LIST_Y + LINE_HEIGHT as u32 + PANEL_PAD_Y
    } else {
        PANEL_LIST_Y + (rows as u32 - 1) * PANEL_ROW_HEIGHT + LINE_HEIGHT as u32 + PANEL_PAD_Y
    };

    (width, height)
}

/// Left margin that puts the panel under the Bluetooth label on a centered bar.
pub(crate) fn panel_left_margin(output_width: i32, panel_width: u32) -> i32 {
    if output_width <= 0 {
        return 0;
    }

    let bar_left = (output_width - BAR_WIDTH as i32) / 2;
    let desired = bar_left + BT_TEXT_X as i32;
    desired
        .min((output_width - panel_width as i32).max(0))
        .max(0)
}

/// Applies a new panel surface size when the text content no longer fits.
pub(crate) fn resize_panel(state: &mut State) {
    let devices = state.bluetooth_devices.clone();
    let (width, height) = panel_size(&devices, |label| state.text.measure(label));
    if width == state.panel_width && height == state.panel_height {
        return;
    }

    state.panel_width = width;
    state.panel_height = height;

    // A size request invalidates the old configure. Do not attach the old
    // buffer until the compositor acknowledges the new size.
    state.panel_configured = false;

    if let Some(layer_surface) = state.panel_layer.as_ref() {
        layer_surface.set_size(width, height);
        layer_surface.set_margin(0, 0, 0, panel_left_margin(state.output_width, width));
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

    state.panel_open = open;
    state.animation_deadline = Some(Instant::now());
    state.panel_close_deadline = None;
    state.dirty = true;

    if open {
        sync_bluetooth(state);
        resize_panel(state);
    }
}

/// Returns true when bar-local `(x, y)` is inside the Bluetooth hit area.
pub(crate) fn over_bluetooth(x: f64, y: f64) -> bool {
    y < BAR_HEIGHT as f64 && x >= BT_HIT_LEFT as f64 && x <= BT_HIT_RIGHT as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_left_margin_follows_centered_bar() {
        assert_eq!(panel_left_margin(1920, 229), 1020);
        assert_eq!(panel_left_margin(1920, 800), 1020);
        assert_eq!(panel_left_margin(0, 229), 0);
    }

    #[test]
    fn bluetooth_hover_hit_test_checks_bounds() {
        assert!(over_bluetooth(BT_HIT_LEFT as f64, 10.0));
        assert!(over_bluetooth(BT_HIT_RIGHT as f64, 10.0));
        assert!(!over_bluetooth(BT_HIT_LEFT as f64 - 1.0, 10.0));
        assert!(!over_bluetooth(BT_HIT_RIGHT as f64 + 1.0, 10.0));
        assert!(!over_bluetooth(600.0, BAR_HEIGHT as f64));
    }

    #[test]
    fn panel_size_follows_content() {
        let measure = |text: &str| text.chars().count() as u32 * 12;

        assert_eq!(panel_size(&[], measure), (228, 66));
        assert_eq!(panel_size(&["X".to_string()], measure), (228, 66));

        let devices: Vec<String> = (0..5).map(|_| "A".repeat(30)).collect();
        assert_eq!(panel_size(&devices, measure), (360, 144));
    }
}
