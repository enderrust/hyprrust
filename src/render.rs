//! Software rendering into ARGB8888 buffers: shapes, bitmap font, bar and panel.

use crate::config::{
    BAR_RADIUS, BT_TEXT_X, NOTIFICATION_TEXT_X, PANEL_LIST_Y, PANEL_MAX_CHARS, PANEL_MAX_DEVICES,
    PANEL_ROW_HEIGHT, PANEL_TEXT_X, PANEL_TITLE_Y,
};

/// Uppercases text and replaces characters the bitmap font cannot draw.
///
/// The 5x7 font covers ASCII alphanumerics plus space, `.`, `-`, `_`, `:`,
/// `/`, and `+`. Other characters become spaces so words stay separated, and
/// the result is truncated to `max_chars`.
pub(crate) fn clean_label(text: &str, max_chars: usize) -> String {
    text.chars()
        .map(|character| {
            let character = character.to_ascii_uppercase();

            if character.is_ascii_alphanumeric() || " ._-:/+".contains(character) {
                character
            } else {
                ' '
            }
        })
        .take(max_chars)
        .collect()
}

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
    workspace: &str,
    clock: &str,
    metrics: &str,
    bluetooth: &str,
    notifications: u32,
) {
    pixels.fill(0);
    fill_pill(pixels, width, height, BAR_RADIUS, (27, 31, 37));

    let left_x = 12;
    let clock_x = width.saturating_sub((clock.len() as u32) * 12) / 2;
    let metrics_width = (metrics.len() as u32) * 12;
    let metrics_x = width.saturating_sub(metrics_width + 12);
    let separator_x = metrics_x.saturating_sub(12);

    let text_y = height.saturating_sub(14) / 2;

    fill_rect(pixels, width, height, 300, 8, 1, 16, (65, 72, 82));
    fill_rect(pixels, width, height, separator_x, 8, 1, 16, (65, 72, 82));

    draw_text(
        pixels,
        width,
        height,
        left_x,
        text_y,
        workspace,
        (190, 198, 208),
    );
    draw_text(
        pixels,
        width,
        height,
        clock_x,
        text_y,
        clock,
        (225, 229, 235),
    );
    draw_text(
        pixels,
        width,
        height,
        metrics_x,
        text_y,
        metrics,
        (150, 160, 172),
    );
    draw_text(
        pixels,
        width,
        height,
        BT_TEXT_X,
        text_y,
        bluetooth,
        (120, 200, 140),
    );

    let notif_label = format!("N {notifications}");
    draw_text(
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
    progress: f32,
    bluetooth_devices: &[String],
) {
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
        draw_text(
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
                if device_y + 14 > panel_height {
                    break;
                }
                let label: String = device.chars().take(PANEL_MAX_CHARS).collect();
                draw_text(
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
            draw_text(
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
pub(crate) fn fill_pill(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    radius: u32,
    color: (u8, u8, u8),
) {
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
pub(crate) fn fill_rect(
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

/// Draws a string with the 5x7 bitmap font, scaled 2x.
///
/// Each glyph occupies 10x14 pixels with a 12-pixel advance. Unsupported
/// characters render as blank space.
pub(crate) fn draw_text(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    text: &str,
    color: (u8, u8, u8),
) {
    const SCALE: u32 = 2;
    const ADVANCE: u32 = 12;

    for (index, character) in text.chars().enumerate() {
        let rows = glyph(character);
        let origin_x = x + index as u32 * ADVANCE;

        for (row_index, bits) in rows.iter().enumerate() {
            for column in 0..5 {
                if bits & (1 << (4 - column)) == 0 {
                    continue;
                }

                fill_rect(
                    pixels,
                    width,
                    height,
                    origin_x + column * SCALE,
                    y + row_index as u32 * SCALE,
                    SCALE,
                    SCALE,
                    color,
                );
            }
        }
    }
}

/// Returns the seven rows of a 5x7 bitmap glyph.
///
/// Bits are read from bit 4 (left) to bit 0 (right). Characters outside this
/// compact table render blank; the current UI only uses covered characters.
pub(crate) fn glyph(character: char) -> [u8; 7] {
    match character {
        '0' => [14, 17, 19, 21, 25, 17, 14],
        '1' => [4, 12, 4, 4, 4, 4, 14],
        '2' => [14, 17, 1, 2, 4, 8, 31],
        '3' => [30, 1, 1, 14, 1, 1, 30],
        '4' => [2, 6, 10, 18, 31, 2, 2],
        '5' => [31, 16, 16, 30, 1, 1, 30],
        '6' => [14, 16, 16, 30, 17, 17, 14],
        '7' => [31, 1, 2, 4, 8, 8, 8],
        '8' => [14, 17, 17, 14, 17, 17, 14],
        '9' => [14, 17, 17, 15, 1, 1, 14],
        'A' => [14, 17, 17, 31, 17, 17, 17],
        'B' => [30, 17, 17, 30, 17, 17, 30],
        'C' => [14, 17, 16, 16, 16, 17, 14],
        'D' => [30, 17, 17, 17, 17, 17, 30],
        'E' => [31, 16, 16, 30, 16, 16, 31],
        'F' => [31, 16, 16, 30, 16, 16, 16],
        'G' => [14, 17, 16, 23, 17, 17, 15],
        'H' => [17, 17, 17, 31, 17, 17, 17],
        'I' => [14, 4, 4, 4, 4, 4, 14],
        'J' => [7, 2, 2, 2, 2, 18, 12],
        'K' => [17, 18, 20, 24, 20, 18, 17],
        'L' => [16, 16, 16, 16, 16, 16, 31],
        'M' => [17, 27, 21, 21, 17, 17, 17],
        'N' => [17, 17, 25, 21, 19, 17, 17],
        'O' => [14, 17, 17, 17, 17, 17, 14],
        'P' => [30, 17, 17, 30, 16, 16, 16],
        'Q' => [14, 17, 17, 17, 21, 18, 13],
        'R' => [30, 17, 17, 30, 20, 18, 17],
        'S' => [15, 16, 16, 14, 1, 1, 30],
        'T' => [31, 4, 4, 4, 4, 4, 4],
        'U' => [17, 17, 17, 17, 17, 17, 14],
        'V' => [17, 17, 17, 17, 17, 10, 4],
        'W' => [17, 17, 17, 21, 21, 21, 10],
        'X' => [17, 17, 10, 4, 10, 17, 17],
        'Y' => [17, 17, 10, 4, 4, 4, 4],
        'Z' => [31, 1, 2, 4, 8, 16, 31],
        ':' => [0, 4, 4, 0, 4, 4, 0],
        '-' => [0, 0, 0, 31, 0, 0, 0],
        '.' => [0, 0, 0, 0, 0, 12, 12],
        '_' => [0, 0, 0, 0, 0, 0, 31],
        '/' => [1, 2, 2, 4, 8, 8, 16],
        '+' => [0, 4, 4, 31, 4, 4, 0],
        '%' => [17, 2, 4, 8, 17, 0, 0],
        ' ' => [0; 7],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_label_uppercases_and_replaces_unsupported() {
        assert_eq!(clean_label("Geometry Dash", 18), "GEOMETRY DASH");
        assert_eq!(clean_label("A😀B", 10), "A B");
        assert_eq!(clean_label("abcdef", 3), "ABC");
    }
}
