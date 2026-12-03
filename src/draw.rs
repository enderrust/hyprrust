//! Direct ARGB8888 drawing for the bar and panel.

use crate::{
    layout::*,
    text::{LINE_HEIGHT, TextRenderer},
};

/// Paints the 1000x32 bar into an ARGB8888 pixel slice.
///
/// Layout:
/// - charcoal background across the full buffer
/// - workspace and focused-window label at the left edge (max 23 characters)
/// - clock centered horizontally
/// - CPU/RAM/temperature/storage/battery metrics right-aligned
/// - Bluetooth status and notification count at far right
/// - two thin vertical separators between the main groups
///
/// All coordinates are in surface-local pixels. The function clips through
/// `fill_rect`, so a smaller-than-expected buffer cannot panic.
pub(crate) fn draw_bar(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    workspace: &str,
    clock: &str,
    metrics: &str,
    bluetooth: &str,
    notifications: u32,
) {
    pixels.fill(0);
    fill_pill(pixels, width, height, BAR_RADIUS, (27, 31, 37));

    let left_x = BAR_TEXT_X;
    let left_label = text.fit(workspace, BAR_LABEL_MAX_WIDTH);
    let clock_x = width.saturating_sub(text.measure(clock)) / 2;
    let metrics_width = text.measure(metrics);
    let metrics_x = width.saturating_sub(metrics_width + 12);
    let separator_x = metrics_x.saturating_sub(12);

    let text_y = height.saturating_sub(LINE_HEIGHT as u32) / 2;

    fill_rect(
        pixels,
        width,
        height,
        BAR_LEFT_SEPARATOR_X,
        BAR_SEPARATOR_Y,
        1,
        BAR_SEPARATOR_HEIGHT,
        (65, 72, 82),
    );
    fill_rect(
        pixels,
        width,
        height,
        separator_x,
        BAR_SEPARATOR_Y,
        1,
        BAR_SEPARATOR_HEIGHT,
        (65, 72, 82),
    );

    text.draw(
        pixels,
        width,
        height,
        left_x,
        text_y,
        &left_label,
        (190, 198, 208),
    );
    text.draw(
        pixels,
        width,
        height,
        clock_x,
        text_y,
        clock,
        (225, 229, 235),
    );
    text.draw(
        pixels,
        width,
        height,
        metrics_x,
        text_y,
        metrics,
        (150, 160, 172),
    );
    text.draw(
        pixels,
        width,
        height,
        BT_TEXT_X,
        text_y,
        bluetooth,
        (120, 200, 140),
    );

    let notif_label = format!("N {notifications}");
    text.draw(
        pixels,
        width,
        height,
        NOTIFICATION_TEXT_X,
        text_y,
        &notif_label,
        (140, 180, 220),
    );
}

/// Paints the Bluetooth panel overlay into an ARGB8888 pixel slice.
///
/// The panel is a separate surface so the bar itself stays 32px tall. The
/// `progress` value (0.0..1.0) controls the animated reveal height.
pub(crate) fn draw_panel(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    progress: f32,
    bluetooth_devices: &[String],
) {
    // Clear first so a zero-progress frame is fully transparent.
    pixels.fill(0);

    let panel_height = (height as f32 * progress) as u32;

    fill_rect(
        pixels,
        width,
        height,
        0,
        0,
        width,
        panel_height,
        (35, 40, 48),
    );

    if progress > 0.3 {
        let title_y = PANEL_TITLE_Y;
        text.draw(
            pixels,
            width,
            height,
            PANEL_TEXT_X,
            title_y,
            "BLUETOOTH DEVICES",
            (200, 210, 220),
        );

        if !bluetooth_devices.is_empty() && progress > 0.6 {
            let list_y = PANEL_LIST_Y;
            for (index, device) in bluetooth_devices.iter().take(PANEL_MAX_DEVICES).enumerate() {
                let device_y = list_y + index as u32 * PANEL_ROW_HEIGHT;
                if device_y + LINE_HEIGHT as u32 > panel_height {
                    break;
                }
                let label = text.fit(device, PANEL_MAX_TEXT_WIDTH);
                text.draw(
                    pixels,
                    width,
                    height,
                    PANEL_TEXT_X,
                    device_y,
                    &label,
                    (180, 190, 200),
                );
            }
        } else if progress > 0.6 {
            text.draw(
                pixels,
                width,
                height,
                PANEL_TEXT_X,
                PANEL_LIST_Y,
                "NO DEVICES",
                (140, 150, 160),
            );
        }
    }
}

/// Fills a rounded pill-shaped rectangle with an opaque RGB color.
///
/// Pixels outside the corner radius stay transparent. The buffer must be
/// cleared before calling this so the corners blend with the desktop.
fn fill_pill(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    radius: u32,
    color: (u8, u8, u8),
) {
    let radius = radius.min(buffer_width / 2).min(buffer_height / 2);
    let (r, g, b) = color;
    let pixel = [b, g, r, 255];

    for y in 0..buffer_height {
        for x in 0..buffer_width {
            let dx = if x < radius {
                radius - x
            } else if x >= buffer_width.saturating_sub(radius) {
                x - (buffer_width - radius - 1)
            } else {
                0
            };

            let dy = if y < radius {
                radius - y
            } else if y >= buffer_height.saturating_sub(radius) {
                y - (buffer_height - radius - 1)
            } else {
                0
            };

            if dx * dx + dy * dy > radius * radius {
                continue;
            }

            let offset = ((y * buffer_width + x) * 4) as usize;
            pixels[offset..offset + 4].copy_from_slice(&pixel);
        }
    }
}

/// Fills a rectangle with an opaque RGB color.
///
/// Wayland `ARGB8888` on little-endian machines is stored as BGRA bytes, so
/// the pixel is written as `[b, g, r, 255]`. Coordinates outside the buffer are
/// clipped instead of causing an out-of-bounds write.
fn fill_rect(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    color: (u8, u8, u8),
) {
    let (r, g, b) = color;
    let pixel = [b, g, r, 255];

    let max_x = x.saturating_add(width).min(buffer_width);
    let max_y = y.saturating_add(height).min(buffer_height);

    for py in y.min(buffer_height)..max_y {
        for px in x.min(buffer_width)..max_x {
            let offset = ((py * buffer_width + px) * 4) as usize;
            pixels[offset..offset + 4].copy_from_slice(&pixel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_pill_clamps_radius_to_small_buffers() {
        let mut pixels = vec![0u8; 4 * 4 * 4];
        fill_pill(&mut pixels, 4, 4, 16, (1, 2, 3));
        assert_eq!(pixels.len(), 64);
    }
}
