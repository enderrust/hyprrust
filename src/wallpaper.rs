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

/// Reads a file up to `MAX_FILE_BYTES`, `None` beyond that.
fn read_capped(path: &Path) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut file = std::fs::File::open(path).ok()?;
    file.by_ref()
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_FILE_BYTES as usize).then_some(bytes)
}

/// Decodes `path` downscaled to fit 96×54 as plain RGBA pixels for
/// the chooser's thumbnail column. (Plain owned data, not
/// `TrayIcon`: its `Rc` cannot cross from the decode worker thread;
/// the event loop wraps it after `drain`.)
pub(crate) fn make_thumbnail(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = read_capped(path)?;
    let (w, h, rgba) = decode_image(&bytes)?;
    let scale = (96.0 / w as f32).min(54.0 / h as f32).min(1.0);
    let dw = ((w as f32 * scale).round() as u32).max(1);
    let dh = ((h as f32 * scale).round() as u32).max(1);
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    for y in 0..dh {
        let sy = ((y as u64 * h as u64) / dh as u64) as u32;
        for x in 0..dw {
            let sx = ((x as u64 * w as u64) / dw as u64) as u32;
            let src = (sy as usize * w as usize + sx as usize) * 4;
            let dst = (y as usize * dw as usize + x as usize) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    Some((dw, dh, out))
}

/// Worker payload: decoded thumbnails as plain (w, h, rgba) triples.
type ThumbPixels = Vec<Option<(u32, u32, Vec<u8>)>>;

/// Wallpaper chooser state: scanned paths, display names, and
/// thumbnails decoded on a worker thread (first 32 entries).
pub(crate) struct WallpaperMenuState {
    pub(crate) rows: Vec<String>,
    pub(crate) paths: Vec<std::path::PathBuf>,
    pub(crate) thumbs: Vec<Option<crate::metrics::TrayIcon>>,
    pending: bool,
    results: std::sync::mpsc::Receiver<ThumbPixels>,
    sender: std::sync::mpsc::Sender<ThumbPixels>,
}

impl Default for WallpaperMenuState {
    fn default() -> Self {
        let (sender, results) = std::sync::mpsc::channel();
        Self {
            rows: Vec::new(),
            paths: Vec::new(),
            thumbs: Vec::new(),
            pending: false,
            results,
            sender,
        }
    }
}

impl WallpaperMenuState {
    /// Stores the scan result and starts thumbnail decode for the
    /// first 32 entries on a worker thread.
    pub(crate) fn refresh(&mut self, paths: Vec<std::path::PathBuf>) {
        self.rows = paths
            .iter()
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.display().to_string())
            })
            .collect();
        self.thumbs = vec![None; paths.len()];
        self.paths = paths;
        if self.pending {
            return;
        }
        self.pending = true;
        let sender = self.sender.clone();
        let todo: Vec<std::path::PathBuf> = self.paths.iter().take(32).cloned().collect();
        std::thread::spawn(move || {
            let thumbs = todo.iter().map(|p| make_thumbnail(p)).collect();
            let _ = sender.send(thumbs);
        });
    }

    /// Applies finished thumbnails. Returns true when a result landed.
    pub(crate) fn drain(&mut self) -> bool {
        let mut latest = None;
        while let Ok(thumbs) = self.results.try_recv() {
            self.pending = false;
            latest = Some(thumbs);
        }
        let Some(thumbs) = latest else {
            return false;
        };
        self.thumbs = vec![None; self.paths.len()];
        for (index, (slot, thumb)) in self.thumbs.iter_mut().zip(thumbs).enumerate() {
            *slot = thumb.map(|(width, height, rgba)| crate::metrics::TrayIcon {
                service: self.paths[index].display().to_string(),
                title: self.paths[index]
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                width,
                height,
                rgba: std::rc::Rc::new(rgba),
            });
        }
        true
    }
}

/// Loads `path` and fill-crops it to `target_w`×`target_h`. Decode and
/// crop happen here so callers never retain the full-size original.
pub(crate) fn load_frame(path: &Path, target_w: u32, target_h: u32) -> Option<Frame> {
    if target_w == 0 || target_h == 0 {
        return None;
    }
    let bytes = read_capped(path)?;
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
        return crate::png::decode_rgba_limited(
            bytes,
            16384,
            MAX_FILE_BYTES as usize,
            MAX_PNG_RAW,
            MAX_PIXELS,
        );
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
    let orientation = info
        .exif_data
        .as_deref()
        .and_then(exif_orientation)
        .unwrap_or(1);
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
    Some(apply_orientation(rgba, width, height, orientation))
}

/// Reads EXIF orientation (tag 0x0112) from a TIFF block (with or
/// without the `Exif\0\0` APP1 prefix). Bounds-checked; `None` on
/// any inconsistency (caller defaults to 1 = as stored).
fn exif_orientation(data: &[u8]) -> Option<u16> {
    let tiff = data.strip_prefix(b"Exif\0\0").unwrap_or(data);
    let at = |off: usize, len: usize| tiff.get(off..off + len);
    let u16_at = |off: usize, le: bool| -> Option<u16> {
        let b = at(off, 2)?;
        Some(if le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let u32_at = |off: usize, le: bool| -> Option<u32> {
        let b = at(off, 4)?;
        Some(if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    let le = match at(0, 2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    if u16_at(2, le)? != 42 {
        return None;
    }
    let ifd = u32_at(4, le)? as usize;
    let count = u16_at(ifd, le)? as usize;
    for i in 0..count {
        let entry = ifd + 2 + i * 12;
        if u16_at(entry, le)? == 0x0112 {
            // SHORT, count 1: value sits in the first 2 bytes of the
            // 4-byte value field.
            return u16_at(entry + 8, le);
        }
    }
    None
}

/// Applies an EXIF orientation (1–8) to stored RGBA pixels, returning
/// the visual pixels and dimensions.
fn apply_orientation(rgba: Vec<u8>, w: u32, h: u32, orientation: u16) -> (u32, u32, Vec<u8>) {
    if !(2..=8).contains(&orientation) || w == 0 || h == 0 {
        return (w, h, rgba);
    }
    let (ow, oh) = if orientation >= 5 { (h, w) } else { (w, h) };
    let mut out = vec![0u8; rgba.len()];
    for y in 0..oh {
        for x in 0..ow {
            let (sx, sy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                _ => (w - 1 - y, x),
            };
            let src = (sy as usize * w as usize + sx as usize) * 4;
            let dst = (y as usize * ow as usize + x as usize) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    (ow, oh, out)
}

/// Cheap validity probe for config validation: PNG signature + IHDR
/// dimensions, or JPEG headers via zune — no full decode. Enforces
/// the same pixel cap as loading.
pub(crate) fn probe_image(path: &Path) -> Result<(), String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut head = vec![0u8; 256 * 1024];
    let n = file.read(&mut head).map_err(|e| e.to_string())?;
    head.truncate(n);
    const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if head.starts_with(&PNG_SIGNATURE) {
        let dim = |off: usize| -> Option<u32> {
            head.get(off..off + 4)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        };
        let (Some(w), Some(h)) = (dim(16), dim(20)) else {
            return Err("PNG header truncated".to_string());
        };
        if !pixel_count_ok(w, h) {
            return Err(format!("PNG dimensions {w}x{h} exceed pixel limit"));
        }
        return Ok(());
    }
    if head.starts_with(&[0xff, 0xd8]) {
        let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(&head[..]));
        decoder
            .decode_headers()
            .map_err(|e| format!("JPEG header error: {e:?}"))?;
        let Some(info) = decoder.info() else {
            return Err("JPEG header incomplete".to_string());
        };
        if !pixel_count_ok(u32::from(info.width), u32::from(info.height)) {
            return Err(format!(
                "JPEG dimensions {}x{} exceed pixel limit",
                info.width, info.height
            ));
        }
        return Ok(());
    }
    Err("unsupported wallpaper format (want PNG or JPEG)".to_string())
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
    let mut out = vec![0u8; target_w as usize * target_h as usize * 4];
    for y in 0..target_h {
        let sy = (origin_y + (f64::from(y) + 0.5) / scale) as u32;
        let sy = sy.min(src_h.saturating_sub(1));
        for x in 0..target_w {
            let sx = (origin_x + (f64::from(x) + 0.5) / scale) as u32;
            let sx = sx.min(src_w.saturating_sub(1));
            let src = (sy as usize * src_w as usize + sx as usize) * 4;
            let dst = (y as usize * target_w as usize + x as usize) * 4;
            out[dst] = rgba[src + 2];
            out[dst + 1] = rgba[src + 1];
            out[dst + 2] = rgba[src];
            out[dst + 3] = 255;
        }
    }
    out
}

/// Directories the wallpaper chooser scans by default: the current
/// wallpaper's directory, else `~/Pictures/Wallpapers`.
pub(crate) fn default_wallpaper_dirs(config: &crate::config::Config) -> Vec<std::path::PathBuf> {
    if let Some(raw) = config.wallpaper.path.as_deref().map(str::trim)
        && !raw.is_empty()
        && let Some(parent) = config.resolved_wallpaper(raw).parent()
    {
        return vec![parent.to_path_buf()];
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    vec![std::path::PathBuf::from(home).join("Pictures/Wallpapers")]
}

/// Scans `dirs` (non-recursive) for PNG/JPEG files, newest first
/// (name tiebreak), capped at 200 entries. Newest-first puts the
/// wallpapers the user just downloaded at the top of the chooser,
/// reachable within the panel's row cap.
pub(crate) fn scan_wallpapers(dirs: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let mut found: Vec<std::path::PathBuf> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_image = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                let e = e.to_ascii_lowercase();
                e == "png" || e == "jpg" || e == "jpeg"
            });
            if is_image && !found.contains(&path) {
                found.push(path);
            }
        }
    }
    let modified = |p: &std::path::Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    };
    found.sort_by(|a, b| {
        modified(b).cmp(&modified(a)).then_with(|| {
            a.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase()
                .cmp(
                    &b.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_lowercase(),
                )
        })
    });
    found.truncate(200);
    found
}

/// Persists `image` as `[wallpaper] path` in the config file at
/// `config_path`, preserving every other line. The new text is
/// validated by a full config load from a temp file before it
/// replaces the live config (temp+rename, or direct write through a
/// symlink), so a bad edit can never brick the running bar.
pub(crate) fn set_wallpaper_in_config(config_path: &Path, image: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|e| format!("cannot read {}: {e}", config_path.display()))?;
    let escaped = image
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let new_line = format!("path = \"{escaped}\"");
    let mut out: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut saw_section = false;
    let mut replaced = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_section && !replaced {
                out.push(new_line.clone());
                replaced = true;
            }
            in_section = trimmed == "[wallpaper]";
            saw_section |= in_section;
        }
        if in_section
            && !replaced
            && trimmed.starts_with("path")
            && trimmed[4..].trim_start().starts_with('=')
        {
            out.push(new_line.clone());
            replaced = true;
            continue;
        }
        out.push(line.to_string());
    }
    if in_section && !replaced {
        out.push(new_line.clone());
        replaced = true;
    }
    let _ = saw_section;
    let mut new_text = out.join("\n");
    new_text.push('\n');
    if !replaced {
        new_text.push_str(&format!("[wallpaper]\n{new_line}\n"));
    }

    let temp_path = config_path.with_extension("hyprrust-tmp.toml");
    std::fs::write(&temp_path, &new_text)
        .map_err(|e| format!("cannot write {}: {e}", temp_path.display()))?;
    if let Err(error) = crate::config::Config::load_from(&temp_path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!("new config rejected: {error}"));
    }
    let is_symlink = std::fs::symlink_metadata(config_path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if is_symlink {
        std::fs::write(config_path, &new_text)
            .map_err(|e| format!("cannot write {}: {e}", config_path.display()))?;
        let _ = std::fs::remove_file(&temp_path);
    } else {
        std::fs::rename(&temp_path, config_path)
            .map_err(|e| format!("cannot replace {}: {e}", config_path.display()))?;
    }
    Ok(())
}

/// Copies `frame` into a buffer of `buf_w`×`buf_h` with
/// nearest-neighbor scaling (buffer is logical × output scale).
pub(crate) fn draw_frame(frame: &Frame, dst: &mut [u8], buf_w: u32, buf_h: u32) {
    if frame.width == 0 || frame.height == 0 {
        return;
    }
    for y in 0..buf_h {
        let sy = ((u64::from(y) * u64::from(frame.height)) / u64::from(buf_h.max(1))) as u32;
        let src_row = sy as usize * frame.width as usize * 4;
        let dst_row = y as usize * buf_w as usize * 4;
        for x in 0..buf_w {
            let sx = ((u64::from(x) * u64::from(frame.width)) / u64::from(buf_w.max(1))) as u32;
            let src = src_row + sx as usize * 4;
            let dst_px = dst_row + x as usize * 4;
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
    fn exif_orientation_parses_and_applies() {
        // Little-endian TIFF: header + IFD with one SHORT entry (0x0112 = 6).
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"Exif\0\0II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&6u16.to_le_bytes());
        tiff.extend_from_slice(&[0, 0]);
        assert_eq!(exif_orientation(&tiff), Some(6));
        assert_eq!(exif_orientation(b"garbage"), None);
        // Stored 2x1 [red, green]; orientation 6 (rotate 90 CW for
        // display) -> 1x2 [red; green].
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 255];
        let (w, h, out) = apply_orientation(rgba, 2, 1, 6);
        assert_eq!((w, h), (1, 2));
        assert_eq!(px(&out, 1, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&out, 1, 0, 1), [0, 255, 0, 255]);
    }

    #[test]
    fn scan_filters_and_sorts_images() {
        let dir = std::env::temp_dir().join(format!("hyprrust-scan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["b.jpg", "A.PNG", "c.txt", "d.JPEG"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        // Force mtimes: d.JPEG newest, then b.jpg, then A.PNG.
        let base =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for (name, secs) in [("A.PNG", 0u64), ("b.jpg", 10), ("d.JPEG", 20)] {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(dir.join(name))
                .unwrap();
            f.set_modified(base + std::time::Duration::from_secs(secs))
                .unwrap();
        }
        let found = scan_wallpapers(std::slice::from_ref(&dir));
        let names: Vec<String> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["d.JPEG", "b.jpg", "A.PNG"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_wallpaper_rewrites_path_and_preserves_rest() {
        let dir = std::env::temp_dir().join(format!("hyprrust-setwp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        let img = dir.join("new wall.jpg");
        // A real (tiny) JPEG so the validation probe accepts it.
        std::fs::write(&img, include_bytes!("../tests/fixtures/tiny-red-2x2.jpg")).unwrap();
        std::fs::write(
            &cfg,
            "[bar]\nwidth = 48\n\n[wallpaper]\npath = \"/old/pic.png\"\n\n[font]\nsize = 13\n",
        )
        .unwrap();
        set_wallpaper_in_config(&cfg, &img).unwrap();
        let loaded = crate::config::Config::load_from(&cfg).unwrap();
        assert_eq!(
            loaded.wallpaper.path.as_deref(),
            Some(img.to_str().unwrap())
        );
        assert_eq!(loaded.bar.width, 48);
        // No [wallpaper] section yet: one is appended.
        let cfg2 = dir.join("config2.toml");
        std::fs::write(&cfg2, "[bar]\nwidth = 48\n").unwrap();
        set_wallpaper_in_config(&cfg2, &img).unwrap();
        let loaded2 = crate::config::Config::load_from(&cfg2).unwrap();
        assert_eq!(
            loaded2.wallpaper.path.as_deref(),
            Some(img.to_str().unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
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
