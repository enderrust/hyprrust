//! Static wallpaper: decode PNG (hand-rolled `png.rs`) or JPEG
//! (`zune-jpeg`, the one wallpaper-only dependency), fill-crop to the
//! output's logical size, and keep exactly one BGRA frame per output.
//! The decoded original is dropped as soon as the frame exists.

use std::{io::Read, path::Path};

/// Largest wallpaper file accepted (compressed bytes).
const MAX_FILE_BYTES: u64 = 32 << 20;
/// Largest decoded image accepted, in pixels (~12 MP covers 4K with
/// headroom while bounding the transient decode buffers).
const MAX_PIXELS: u64 = 12_000_000;
/// Inflated PNG bound derived from `MAX_PIXELS` (worst row shape).
const MAX_PNG_RAW: usize = 128 << 20;

/// One output's wallpaper frame at logical size, BGRA rows.
pub(crate) struct Frame {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bgra: Vec<u8>,
}

/// Loads `path` and fill-crops it to `target_w`×`target_h`. Decode and
/// crop happen here so callers never retain the full-size original.
pub(crate) fn load_frame(path: &Path, target_w: u32, target_h: u32) -> Option<Frame> {
    if target_w == 0 || target_h == 0 {
        return None;
    }
    let mut bytes = Vec::new();
    let mut file = std::fs::File::open(path).ok()?;
    file.by_ref()
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_FILE_BYTES as usize {
        return None;
    }
    let (width, height, rgba) = decode_image(&bytes)?;
    Some(Frame {
        width: target_w,
        height: target_h,
        bgra: fill_crop(&rgba, width, height, target_w, target_h),
    })
}

/// Decodes PNG by signature, JPEG by SOI marker; anything else fails.
fn decode_image(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if bytes.starts_with(&PNG_SIGNATURE) {
        return crate::png::decode_rgba_limited(bytes, 16384, MAX_FILE_BYTES as usize, MAX_PNG_RAW)
            .filter(|(w, h, _)| pixel_count_ok(*w, *h));
    }
    if bytes.starts_with(&[0xff, 0xd8]) {
        return decode_jpeg(bytes);
    }
    None
}

fn pixel_count_ok(width: u32, height: u32) -> bool {
    u64::from(width) * u64::from(height) <= MAX_PIXELS
}

fn decode_jpeg(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(bytes));
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    if width == 0 || height == 0 || !pixel_count_ok(width, height) {
        return None;
    }
    let raw = decoder.decode().ok()?;
    let pixels = (width * height) as usize;
    // Output shape follows the component count: gray, RGB, or CMYK
    // (converted naively; JPEG wallpapers are sRGB in practice).
    let rgba: Vec<u8> = match raw.len() {
        len if len == pixels => raw.iter().flat_map(|g| [*g, *g, *g, 255]).collect(),
        len if len == pixels * 3 => raw
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        len if len == pixels * 4 => raw
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| {
                let c = 255u16.saturating_sub(u16::from(p[0]));
                let m = 255u16.saturating_sub(u16::from(p[1]));
                let y = 255u16.saturating_sub(u16::from(p[2]));
                let k = 255u16.saturating_sub(u16::from(p[3]));
                [
                    (c * k / 255) as u8,
                    (m * k / 255) as u8,
                    (y * k / 255) as u8,
                    255,
                ]
            })
            .collect(),
        _ => return None,
    };
    Some((width, height, rgba))
}

/// Center-crops `rgba` to the target aspect and nearest-neighbor
/// scales it to exactly `target_w`×`target_h`, returning BGRA rows.
pub(crate) fn fill_crop(
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
) -> Vec<u8> {
    let (sw, sh) = (f64::from(src_w), f64::from(src_h));
    let scale = (f64::from(target_w) / sw).max(f64::from(target_h) / sh);
    let visible_w = f64::from(target_w) / scale;
    let visible_h = f64::from(target_h) / scale;
    let origin_x = ((sw - visible_w) / 2.0).max(0.0);
    let origin_y = ((sh - visible_h) / 2.0).max(0.0);
    let mut out = vec![0u8; (target_w * target_h * 4) as usize];
    for y in 0..target_h {
        let sy = (origin_y + (f64::from(y) + 0.5) / scale) as u32;
        let sy = sy.min(src_h.saturating_sub(1));
        for x in 0..target_w {
            let sx = (origin_x + (f64::from(x) + 0.5) / scale) as u32;
            let sx = sx.min(src_w.saturating_sub(1));
            let src = ((sy * src_w + sx) * 4) as usize;
            let dst = ((y * target_w + x) * 4) as usize;
            out[dst] = rgba[src + 2];
            out[dst + 1] = rgba[src + 1];
            out[dst + 2] = rgba[src];
            out[dst + 3] = 255;
        }
    }
    out
}

/// Copies `frame` into a buffer of `buf_w`×`buf_h` with
/// nearest-neighbor scaling (buffer is logical × output scale).
pub(crate) fn draw_frame(frame: &Frame, dst: &mut [u8], buf_w: u32, buf_h: u32) {
    if frame.width == 0 || frame.height == 0 {
        return;
    }
    for y in 0..buf_h {
        let sy = ((u64::from(y) * u64::from(frame.height)) / u64::from(buf_h.max(1))) as u32;
        let src_row = (sy * frame.width * 4) as usize;
        let dst_row = (y * buf_w * 4) as usize;
        for x in 0..buf_w {
            let sx = ((u64::from(x) * u64::from(frame.width)) / u64::from(buf_w.max(1))) as u32;
            let src = src_row + (sx * 4) as usize;
            let dst_px = dst_row + (x * 4) as usize;
            dst[dst_px..dst_px + 4].copy_from_slice(&frame.bgra[src..src + 4]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(rgba: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    }

    #[test]
    fn fill_crop_takes_center_columns() {
        // 4x2 source: columns are pure R, G, B, white. Target 2x2
        // keeps the center two columns (G, B).
        let mut rgba = Vec::new();
        for _ in 0..2 {
            for p in [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]] {
                rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        let out = fill_crop(&rgba, 4, 2, 2, 2);
        // BGRA: green column then blue column.
        assert_eq!(px(&out, 2, 0, 0), [0, 255, 0, 255]);
        assert_eq!(px(&out, 2, 1, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn fill_crop_upscales_and_swizzles() {
        // 1x1 red -> 3x3 BGRA red.
        let out = fill_crop(&[10, 20, 30, 255], 1, 1, 3, 3);
        assert_eq!(out.len(), 36);
        assert_eq!(px(&out, 3, 2, 2), [30, 20, 10, 255]);
    }

    #[test]
    fn decodes_tiny_jpeg_fixture() {
        let bytes = include_bytes!("../tests/fixtures/tiny-red-2x2.jpg");
        let (w, h, rgba) = decode_image(bytes).unwrap();
        assert_eq!((w, h), (2, 2));
        let [r, g, b, a] = px(&rgba, 2, 0, 0);
        assert!(r > 200 && g < 80 && b < 80, "got {r},{g},{b}");
        assert_eq!(a, 255);
    }

    #[test]
    fn rejects_unknown_and_oversized() {
        assert!(decode_image(b"not an image").is_none());
        assert!(decode_image(&[0xff, 0xd8, 0xff]).is_none());
        assert!(!pixel_count_ok(4000, 4000));
        assert!(pixel_count_ok(3840, 2160));
    }

    #[test]
    fn draw_frame_scales_to_buffer() {
        let frame = Frame {
            width: 2,
            height: 1,
            bgra: vec![0, 0, 255, 255, 255, 0, 0, 255],
        };
        let mut buf = vec![0u8; 4 * 2 * 4];
        draw_frame(&frame, &mut buf, 4, 2);
        // Left half red (BGRA 0,0,255), right half blue.
        assert_eq!(px(&buf, 4, 0, 0), [0, 0, 255, 255]);
        assert_eq!(px(&buf, 4, 3, 1), [255, 0, 0, 255]);
    }
}
