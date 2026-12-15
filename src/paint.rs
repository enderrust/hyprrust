//! Pixel primitives: rounded rectangles and pill backgrounds.

use crate::{config::Color, draw::Run};

/// Paints one optional pill background and border.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_pill(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    run: &Run,
    pill_width: u32,
    background: Color,
    border_color: Color,
    border_width: u32,
    radius: u32,
) {
    let pill_height = run
        .height
        .max(run.style.line_height.ceil() as u32 + 2 * run.padding_y);
    let y = height.saturating_sub(pill_height) / 2;

    draw_pill_rect(
        pixels,
        width,
        height,
        x,
        y,
        pill_width,
        pill_height,
        background,
        border_color,
        border_width,
        radius,
    );
}

/// Fills one already-positioned rounded rectangle with border.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_pill_rect(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    pill_width: u32,
    pill_height: u32,
    background: Color,
    border_color: Color,
    border_width: u32,
    radius: u32,
) {
    if border_width > 0 && border_color.a > 0 {
        fill_round_rect(
            pixels,
            width,
            height,
            x,
            y,
            pill_width,
            pill_height,
            radius,
            border_color,
        );
        let inset = border_width;
        if background.a > 0 {
            fill_round_rect(
                pixels,
                width,
                height,
                x.saturating_add(inset),
                y.saturating_add(inset),
                pill_width.saturating_sub(2 * inset),
                pill_height.saturating_sub(2 * inset),
                radius.saturating_sub(inset),
                background,
            );
        }
    } else if background.a > 0 {
        fill_round_rect(
            pixels,
            width,
            height,
            x,
            y,
            pill_width,
            pill_height,
            radius,
            background,
        );
    }
}

/// Fills a rounded rectangle with a color, clipping to the buffer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_round_rect(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    radius: u32,
    color: Color,
) {
    let radius = radius.min(width / 2).min(height / 2);
    if radius == 0 {
        fill_rect(
            pixels,
            buffer_width,
            buffer_height,
            x,
            y,
            width,
            height,
            color,
        );
        return;
    }

    let max_y = y.saturating_add(height).min(buffer_height);
    let max_x = x.saturating_add(width).min(buffer_width);

    for py in y.min(buffer_height)..max_y {
        for px in x.min(buffer_width)..max_x {
            let dx = if px < x + radius {
                x + radius - px
            } else if px >= x + width - radius {
                px - (x + width - radius - 1)
            } else {
                0
            };

            let dy = if py < y + radius {
                y + radius - py
            } else if py >= y + height - radius {
                py - (y + height - radius - 1)
            } else {
                0
            };

            if dx * dx + dy * dy > radius * radius {
                continue;
            }

            blend_pixel(
                pixels,
                buffer_width,
                buffer_height,
                px as i32,
                py as i32,
                color,
            );
        }
    }
}

/// Fills a rectangle with a color, clipping to the buffer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_rect(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    color: Color,
) {
    let x0 = x.min(buffer_width);
    let max_x = x.saturating_add(width).min(buffer_width);
    let max_y = y.saturating_add(height).min(buffer_height);

    for py in y.min(buffer_height)..max_y {
        let start = ((py * buffer_width + x0) as usize) * 4;
        let end = ((py * buffer_width + max_x) as usize) * 4;

        if color.a == 255 {
            let pixel = [color.b, color.g, color.r, 255];
            for destination in pixels[start..end].as_chunks_mut::<4>().0 {
                destination.copy_from_slice(&pixel);
            }
        } else {
            for px in x0..max_x {
                blend_pixel(
                    pixels,
                    buffer_width,
                    buffer_height,
                    px as i32,
                    py as i32,
                    color,
                );
            }
        }
    }
}

/// Source-over blends one non-premultiplied RGBA color into a BGRA slice.
///
/// Fully transparent pixels are skipped so a transparent fill leaves the
/// destination untouched instead of painting black. Out-of-bounds pixels are
/// clipped, which lets text glyphs overhang the buffer safely.
pub(crate) fn blend_pixel(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: i32,
    y: i32,
    color: Color,
) {
    if color.a == 0 || x < 0 || y < 0 || x >= buffer_width as i32 || y >= buffer_height as i32 {
        return;
    }

    let offset = ((y as u32 * buffer_width + x as u32) * 4) as usize;
    let alpha = color.a as u32;

    if alpha == 255 {
        pixels[offset..offset + 4].copy_from_slice(&[color.b, color.g, color.r, 255]);
        return;
    }

    let inverse = 255 - alpha;
    for (index, source) in [color.b, color.g, color.r].into_iter().enumerate() {
        let destination = pixels[offset + index] as u32;
        pixels[offset + index] =
            ((source as u32 * alpha + destination * inverse + 127) / 255) as u8;
    }
    pixels[offset + 3] = (alpha + (pixels[offset + 3] as u32 * inverse + 127) / 255).min(255) as u8;
}

/// Blits a monochrome alpha mask tinted with `color` (source-over,
/// clipped like `blend_pixel`). The mask is the icon equivalent of a
/// glyph's coverage: recoloring is free at draw time.
pub(crate) fn draw_alpha_mask(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: i32,
    y: i32,
    mask: &crate::icon::IconMask,
    color: Color,
) {
    for my in 0..mask.height as i32 {
        for mx in 0..mask.width as i32 {
            let coverage = mask.alpha[(my as usize * mask.width as usize) + mx as usize];
            if coverage == 0 {
                continue;
            }
            let alpha = (color.a as u16 * coverage as u16 / 255) as u8;
            blend_pixel(
                pixels,
                buffer_width,
                buffer_height,
                x + mx,
                y + my,
                Color::new(color.r, color.g, color.b, alpha),
            );
        }
    }
}

/// Draws a circular progress ring: a faint full track plus a filled arc
/// starting at 12 o'clock sweeping clockwise by `fraction` of the circle.
/// Like quickshell's circular resource indicators (icon sits in the middle).
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_arc_ring(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    cx: i32,
    cy: i32,
    radius: i32,
    thickness: i32,
    fraction: f32,
    color: Color,
) {
    if radius <= 0 || thickness <= 0 {
        return;
    }
    let frac = fraction.clamp(0.0, 1.0);
    let track = Color::new(color.r, color.g, color.b, 76);
    for dy in -radius..=radius {
        for dx in -radius..=radius {
            let dist = ((dx * dx + dy * dy) as f32).sqrt();
            if dist > radius as f32 || dist < (radius - thickness) as f32 {
                continue;
            }
            // Angle clockwise from 12 o'clock, in [0, 2pi).
            let mut angle = (dy as f32).atan2(dx as f32) + std::f32::consts::FRAC_PI_2;
            if angle < 0.0 {
                angle += std::f32::consts::TAU;
            }
            let on = angle <= frac * std::f32::consts::TAU;
            blend_pixel(
                pixels,
                buffer_width,
                buffer_height,
                cx + dx,
                cy + dy,
                if on { color } else { track },
            );
        }
    }
}
