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

/// Whether a chooser entry is a static image or an animated scene
/// (a Wallpaper Engine workshop item run by rustwalld).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WallKind {
    Static,
    Animated,
    /// A video workshop item: `path` is the media file itself,
    /// played by mpvpaper (hardware decode, occlusion-aware
    /// pausing) instead of rustwalld.
    Video,
}

/// One chooser entry. For animated entries `path` is the workshop
/// directory and `preview` its preview image (often .gif, which the
/// thumbnail decoder cannot read — those show a placeholder).
#[derive(Clone, Debug)]
pub(crate) struct WallpaperEntry {
    pub(crate) path: std::path::PathBuf,
    pub(crate) kind: WallKind,
    pub(crate) label: String,
    pub(crate) preview: Option<std::path::PathBuf>,
}

impl WallpaperEntry {
    fn decode_source(&self) -> &Path {
        self.preview.as_deref().unwrap_or(&self.path)
    }

    fn display_label(&self) -> String {
        match self.kind {
            WallKind::Animated => format!("[live] {}", self.label),
            WallKind::Video => format!("[video] {}", self.label),
            WallKind::Static => self.label.clone(),
        }
    }

    fn matches(&self, color: Option<&'static str>, query_lc: &str) -> bool {
        query_lc.is_empty()
            || self.label.to_lowercase().contains(query_lc)
            || color.is_some_and(|c| c.contains(query_lc))
            || match self.kind {
                WallKind::Animated => "animated live moving".contains(query_lc),
                WallKind::Video => "video movie film mp4 webm animated".contains(query_lc),
                WallKind::Static => "static image".contains(query_lc),
            }
    }
}

/// Color categories in swatch order (matches `color_category`).
pub(crate) const COLOR_CATEGORIES: [&str; 12] = [
    "red", "orange", "yellow", "green", "cyan", "blue", "purple", "pink", "brown", "grey", "white",
    "black",
];

/// Swatch RGB for a category (UI display colors, not measurements).
pub(crate) fn color_rgb(category: &str) -> (u8, u8, u8) {
    match category {
        "red" => (220, 60, 60),
        "orange" => (240, 140, 0),
        "yellow" => (240, 220, 60),
        "green" => (60, 200, 80),
        "cyan" => (60, 200, 220),
        "blue" => (70, 110, 240),
        "purple" => (160, 80, 230),
        "pink" => (245, 130, 190),
        "brown" => (150, 100, 60),
        "grey" => (150, 150, 150),
        "white" => (245, 245, 245),
        _ => (40, 40, 40),
    }
}

/// Entries decoded ahead of the rest of the library (visible rows
/// first); retained thumbnail pixels are capped at
/// MAX_RETAINED_THUMBS outside the current view.
const THUMB_PRIORITY: usize = 48;
const MAX_RETAINED_THUMBS: usize = 96;

/// Worker message: one decoded entry as plain pixels (the loop wraps
/// them into `TrayIcon`s).
struct ThumbMsg {
    index: usize,
    thumb: Option<(u32, u32, Vec<u8>)>,
    color: Option<&'static str>,
}

/// Wallpaper chooser state: scanned entries, thumbnails and
/// average-color categories decoded incrementally on a worker thread
/// (cached across opens by path), the typed search query, and the
/// filtered view the panel draws.
pub(crate) struct WallpaperMenuState {
    entries: Vec<WallpaperEntry>,
    thumbs: Vec<Option<crate::metrics::TrayIcon>>,
    colors: Vec<Option<&'static str>>,
    decoded: Vec<bool>,
    view: Vec<usize>,
    pub(crate) rows: Vec<String>,
    pub(crate) query: String,
    /// Active color swatch filter (chooser buttons), if any.
    pub(crate) color_filter: Option<&'static str>,
    pending: bool,
    results: std::sync::mpsc::Receiver<ThumbMsg>,
}

impl Default for WallpaperMenuState {
    fn default() -> Self {
        let (_sender, results) = std::sync::mpsc::channel();
        Self {
            entries: Vec::new(),
            thumbs: Vec::new(),
            colors: Vec::new(),
            decoded: Vec::new(),
            view: Vec::new(),
            rows: Vec::new(),
            query: String::new(),
            color_filter: None,
            pending: false,
            results,
        }
    }
}

impl WallpaperMenuState {
    /// Stores a fresh scan, carries over already-decoded
    /// thumbnails/colors for paths seen before, clears the search
    /// query, and starts decoding the missing entries on a worker.
    pub(crate) fn refresh(&mut self, entries: Vec<WallpaperEntry>) {
        let mut thumbs: Vec<Option<crate::metrics::TrayIcon>> = Vec::with_capacity(entries.len());
        let mut colors: Vec<Option<&'static str>> = Vec::with_capacity(entries.len());
        let mut decoded: Vec<bool> = Vec::with_capacity(entries.len());
        for entry in &entries {
            let carried = self
                .entries
                .iter()
                .position(|old| old.path == entry.path)
                .filter(|&i| self.decoded.get(i).copied().unwrap_or(false));
            match carried {
                Some(i) => {
                    thumbs.push(self.thumbs[i].clone());
                    colors.push(self.colors[i]);
                    decoded.push(true);
                }
                None => {
                    thumbs.push(None);
                    colors.push(None);
                    decoded.push(false);
                }
            }
        }
        self.thumbs = thumbs;
        self.colors = colors;
        self.decoded = decoded;
        self.entries = entries;
        self.query.clear();
        self.color_filter = None;
        self.rebuild_view();

        // Prioritize the first entries (the panel draws from the
        // top of the list): the worker still decodes everything for
        // color search, but visible thumbnails land first instead
        // of after the whole library.
        let mut todo: Vec<(usize, std::path::PathBuf)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.decoded[*i])
            .map(|(i, e)| (i, e.decode_source().to_path_buf()))
            .collect();
        todo.sort_by_key(|(i, _)| (*i >= THUMB_PRIORITY, *i));
        if todo.is_empty() {
            self.pending = false;
            return;
        }
        // Fresh channel per refresh: results from a previous worker go
        // to a dropped receiver and the worker stops at its next send.
        let (sender, results) = std::sync::mpsc::channel();
        self.results = results;
        self.pending = true;
        std::thread::spawn(move || {
            // Background-priority: decoding up to 200 full-size
            // images must never compete with the foreground session
            // (it otherwise reads as a solid-core CPU spike in
            // system monitors for several seconds on first open).
            unsafe {
                let param = libc::sched_param { sched_priority: 0 };
                libc::sched_setscheduler(0, libc::SCHED_IDLE, &param);
            }
            for (index, path) in todo {
                let (thumb, color) = decode_thumb_color(&path);
                if sender
                    .send(ThumbMsg {
                        index,
                        thumb,
                        color,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    /// Applies finished thumbnails/colors. Returns true when any landed.
    pub(crate) fn drain(&mut self) -> bool {
        let mut applied = false;
        loop {
            match self.results.try_recv() {
                Ok(msg) => {
                    let Some(entry) = self.entries.get(msg.index) else {
                        continue;
                    };
                    self.decoded[msg.index] = true;
                    self.colors[msg.index] = msg.color;
                    self.thumbs[msg.index] =
                        msg.thumb
                            .map(|(width, height, rgba)| crate::metrics::TrayIcon {
                                service: entry.path.display().to_string(),
                                title: entry.label.clone(),
                                width,
                                height,
                                rgba: std::rc::Rc::new(rgba),
                            });
                    applied = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending = false;
                    break;
                }
            }
        }
        if applied && !self.query.is_empty() {
            // Fresh colors can change which entries match the query.
            self.rebuild_view();
        }
        if applied {
            self.evict_thumbs();
        }
        applied
    }

    /// Bounds retained thumbnail pixels: decoded colors (for search)
    /// are kept for every entry, but pixel thumbs beyond
    /// MAX_RETAINED_THUMBS outside the current view are dropped
    /// (they re-decode on a later open if they re-enter the view).
    fn evict_thumbs(&mut self) {
        let mut retained = self.thumbs.iter().filter(|t| t.is_some()).count();
        if retained <= MAX_RETAINED_THUMBS {
            return;
        }
        for idx in (0..self.thumbs.len()).rev() {
            if retained <= MAX_RETAINED_THUMBS {
                break;
            }
            if self.thumbs[idx].is_some() && !self.view.contains(&idx) {
                self.thumbs[idx] = None;
                retained -= 1;
            }
        }
    }

    /// Types one search character (`None` = backspace), capped at 64
    /// chars. Returns true when the query changed.
    pub(crate) fn type_char(&mut self, ch: Option<char>) -> bool {
        let changed = match ch {
            Some(c) => {
                if self.query.chars().count() >= 64 {
                    return false;
                }
                self.query.push(c);
                true
            }
            None => self.query.pop().is_some(),
        };
        if changed {
            self.rebuild_view();
        }
        changed
    }

    /// Applies a color swatch filter (or clears it with `None`)
    /// and rebuilds the visible rows.
    pub(crate) fn set_color_filter(&mut self, filter: Option<&'static str>) {
        self.color_filter = filter;
        self.rebuild_view();
    }

    /// Categories actually present among decoded entries, in
    /// canonical swatch order (for the filter button row).
    pub(crate) fn present_colors(&self) -> Vec<&'static str> {
        COLOR_CATEGORIES
            .iter()
            .copied()
            .filter(|c| self.colors.contains(&Some(*c)))
            .collect()
    }

    fn rebuild_view(&mut self) {
        let query_lc = self.query.to_lowercase();
        let filter = self.color_filter;
        self.view = self
            .entries
            .iter()
            .enumerate()
            .filter(|(i, e)| {
                let color = self.colors.get(*i).copied().flatten();
                e.matches(color, &query_lc) && filter.is_none_or(|f| color == Some(f))
            })
            .map(|(i, _)| i)
            .collect();
        self.rows = self
            .view
            .iter()
            .map(|&i| self.entries[i].display_label())
            .collect();
    }

    /// Entry shown at a panel row (through the search filter).
    pub(crate) fn entry_at(&self, row: usize) -> Option<&WallpaperEntry> {
        self.view.get(row).map(|&i| &self.entries[i])
    }

    /// Thumbnails aligned with the filtered rows, for the renderer.
    pub(crate) fn view_thumbs(&self) -> Vec<Option<crate::metrics::TrayIcon>> {
        self.view
            .iter()
            .map(|&i| self.thumbs.get(i).cloned().flatten())
            .collect()
    }
}

/// One decoded thumbnail: plain (width, height, RGBA) pixels.
type ThumbData = (u32, u32, Vec<u8>);

/// Decodes one thumbnail plus its average-color category.
fn decode_thumb_color(path: &Path) -> (Option<ThumbData>, Option<&'static str>) {
    match make_thumbnail(path) {
        Some((w, h, rgba)) => {
            let color = avg_color_category(&rgba);
            (Some((w, h, rgba)), color)
        }
        None => (None, None),
    }
}

/// Average-color category of RGBA pixels (alpha < 128 skipped):
/// black/white/grey by value+saturation, else by hue (brown is a
/// dark orange).
pub(crate) fn avg_color_category(rgba: &[u8]) -> Option<&'static str> {
    let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
    for px in rgba.as_chunks::<4>().0 {
        if px[3] < 128 {
            continue;
        }
        r += u64::from(px[0]);
        g += u64::from(px[1]);
        b += u64::from(px[2]);
        n += 1;
    }
    if n == 0 {
        return None;
    }
    Some(color_category((r / n) as u8, (g / n) as u8, (b / n) as u8))
}

pub(crate) fn color_category(r: u8, g: u8, b: u8) -> &'static str {
    let (r, g, b) = (
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    if max < 0.16 {
        return "black";
    }
    let sat = if max > 0.0 { delta / max } else { 0.0 };
    if sat < 0.14 {
        return if max > 0.82 { "white" } else { "grey" };
    }
    let hue = if delta == 0.0 {
        0.0
    } else if max == r {
        (60.0 * ((g - b) / delta) + 360.0) % 360.0
    } else if max == g {
        60.0 * ((b - r) / delta) + 120.0
    } else {
        60.0 * ((r - g) / delta) + 240.0
    };
    if (15.0..=45.0).contains(&hue) && max < 0.5 && sat > 0.3 {
        return "brown";
    }
    match hue {
        h if h < 15.0 || h >= 345.0 => "red",
        h if h < 45.0 => "orange",
        h if h < 75.0 => "yellow",
        h if h < 165.0 => "green",
        h if h < 200.0 => "cyan",
        h if h < 260.0 => "blue",
        h if h < 320.0 => "purple",
        _ => "pink",
    }
}

/// Loads `path` and fill-crops it to `target_w`×`target_h`. Decode and
/// crop happen here so callers never retain the full-size original.
pub(crate) fn load_frame(path: &Path, target_w: u32, target_h: u32) -> Option<Frame> {
    if target_w == 0 || target_h == 0 {
        return None;
    }
    let bytes = read_capped(path)?;
    // PNGs cover-crop during decode (no full-image intermediates);
    // JPEG has no scaled-decode API in zune-jpeg, so it still goes
    // through the full decode + fill_crop path below.
    const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if bytes.starts_with(&PNG_SIGNATURE) {
        return crate::png::decode_bgra_cover(
            &bytes,
            16384,
            MAX_FILE_BYTES as usize,
            MAX_PNG_RAW,
            MAX_PIXELS,
            target_w,
            target_h,
        )
        .map(|bgra| Frame {
            width: target_w,
            height: target_h,
            bgra,
        });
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

/// Steam workshop root for Wallpaper Engine (app 431960) items,
/// relative to `$HOME` so nothing is machine-specific.
pub(crate) fn workshop_root() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    std::path::PathBuf::from(home).join(".local/share/Steam/steamapps/workshop/content/431960")
}

/// Animated-workshop fields read from a `project.json`.
#[derive(Debug, PartialEq)]
pub(crate) struct ProjectInfo {
    pub(crate) title: Option<String>,
    pub(crate) animated: bool,
    pub(crate) video: bool,
    pub(crate) preview: Option<String>,
    pub(crate) file: Option<String>,
}

/// Extracts one top-level (brace depth 1) string field from
/// `project.json`-style JSON. Real files nest decoys (`"type" :
/// "color"` inside `general.properties`), so a flat search misreads
/// them; this tracks depth and string state. Escapes are kept
/// simple: the char after a backslash is taken literally. Any
/// inconsistency yields `None`.
fn json_string_field(text: &str, key: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    // Captures the string starting at `start` (which must be at the
    // opening quote); returns (value, index past the closing quote).
    let capture = |start: usize| -> Option<(String, usize)> {
        let mut out = String::new();
        let mut j = start + 1;
        while j < chars.len() {
            match chars[j] {
                '\\' if j + 1 < chars.len() => {
                    out.push(chars[j + 1]);
                    j += 2;
                }
                '"' => return Some((out, j + 1)),
                c => {
                    out.push(c);
                    j += 1;
                }
            }
        }
        None
    };
    let mut depth = 0i32;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '{' => {
                depth += 1;
                i += 1;
            }
            '}' => {
                depth -= 1;
                i += 1;
            }
            '"' => {
                let (token, next) = capture(i)?;
                if depth == 1 && token == key {
                    let mut k = next;
                    while k < chars.len() && chars[k].is_whitespace() {
                        k += 1;
                    }
                    if k < chars.len() && chars[k] == ':' {
                        k += 1;
                        while k < chars.len() && chars[k].is_whitespace() {
                            k += 1;
                        }
                        if k < chars.len() && chars[k] == '"' {
                            return capture(k).map(|(value, _)| value);
                        }
                    }
                }
                i = next;
            }
            _ => i += 1,
        }
    }
    None
}

pub(crate) fn parse_project_json(text: &str) -> Option<ProjectInfo> {
    let ty = json_string_field(text, "type")?.to_ascii_lowercase();
    Some(ProjectInfo {
        title: json_string_field(text, "title"),
        animated: matches!(ty.as_str(), "scene" | "video" | "web"),
        video: ty == "video",
        preview: json_string_field(text, "preview"),
        file: json_string_field(text, "file"),
    })
}

/// First media file (mp4/webm/mov/mkv) in `dir`, name-sorted.
fn find_media_file(dir: &Path) -> Option<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "mp4" | "webm" | "mov" | "mkv"
                )
            })
        })
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

/// Scans a workshop root for animated items (directories whose
/// `project.json` declares a scene/video/web type), title-sorted.
/// Video items become `[video]` entries pointing at their media
/// file; scene/web items become `[live]` entries pointing at the
/// workshop directory.
pub(crate) fn scan_animated_workshop(root: &Path) -> Vec<WallpaperEntry> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<WallpaperEntry> = Vec::new();
    for entry in entries.flatten() {
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if !is_dir {
            continue;
        }
        let dir = entry.path();
        let Ok(text) = std::fs::read_to_string(dir.join("project.json")) else {
            continue;
        };
        let Some(info) = parse_project_json(&text) else {
            continue;
        };
        if !info.animated {
            continue;
        }
        let label = info
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| {
                dir.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| dir.display().to_string())
            });
        let preview = info.preview.as_ref().map(|p| dir.join(p));
        if info.video {
            // Video items ship the media file directly (named by
            // the top-level "file" field); play that with mpvpaper.
            let media = info
                .file
                .as_ref()
                .map(|f| dir.join(f))
                .filter(|p| p.is_file())
                .or_else(|| find_media_file(&dir));
            if let Some(media) = media {
                // Prefer a `<stem>.1080p.<ext>` sibling when present:
                // on a 1080p-class display it decodes with a much
                // smaller surface pool for identical presented pixels.
                let media = downscaled_variant(&media).unwrap_or(media);
                found.push(WallpaperEntry {
                    path: media,
                    kind: WallKind::Video,
                    label,
                    preview,
                });
            }
            continue;
        }
        found.push(WallpaperEntry {
            path: dir,
            kind: WallKind::Animated,
            label,
            preview,
        });
    }
    found.sort_by_key(|e| e.label.to_lowercase());
    found
}

/// All chooser entries: animated workshop scenes first (recovered
/// on every scan, independent of `wallpaper_dirs`), then static
/// images from `dirs` newest-first; capped at 200 total.
pub(crate) fn scan_entries(dirs: &[std::path::PathBuf]) -> Vec<WallpaperEntry> {
    let mut out = scan_animated_workshop(&workshop_root());
    for path in scan_wallpapers(dirs) {
        let label = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        out.push(WallpaperEntry {
            path,
            kind: WallKind::Static,
            label,
            preview: None,
        });
    }
    out.truncate(200);
    out
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Transient engine units, primary and alternate. Switching
/// launches on the inactive one so the old engine keeps painting
/// until the new surface maps (no static-layer flash).
pub(crate) const ENGINE_UNIT: &str = "hyprrust-wallpaperengine";
const ENGINE_UNIT_NEXT: &str = "hyprrust-wallpaperengine-next";
pub(crate) const MPV_UNIT: &str = "hyprrust-mpvpaper";
const MPV_UNIT_NEXT: &str = "hyprrust-mpvpaper-next";

/// Which external player renders a moving wallpaper target:
/// workshop directories go to rustwalld, media files
/// to mpvpaper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlayerKind {
    Scene,
    Video,
}

/// Smallest `<stem>.<height>p.<ext>` sibling of `p` if one exists
/// (panel-matched variants transcoded by rustwalld, or hand-made).
fn downscaled_variant(p: &Path) -> Option<std::path::PathBuf> {
    let ext = p.extension()?;
    let stem_full = p.file_stem()?.to_string_lossy();
    // Strip an existing .<digits>p suffix so variants don't stack.
    let base = stem_full
        .rsplit_once('.')
        .filter(|(_, tail)| {
            tail.len() >= 2
                && tail.ends_with('p')
                && tail[..tail.len() - 1].chars().all(|c| c.is_ascii_digit())
        })
        .map(|(head, _)| head.to_string())
        .unwrap_or_else(|| stem_full.into_owned());
    let dir = p.parent()?;
    let mut best: Option<(u32, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix(&format!("{base}.")) else {
            continue;
        };
        let Some(num) = rest.strip_suffix(&format!(".{}", ext.to_string_lossy())) else {
            continue;
        };
        let Some(h) = num.strip_suffix('p') else { continue };
        let Ok(h) = h.parse::<u32>() else { continue };
        if best.as_ref().is_none_or(|(bh, _)| h < *bh) {
            best = Some((h, path));
        }
    }
    best.map(|(_, path)| path)
}

fn player_for_path(target: &Path) -> PlayerKind {
    // Media extension → mpvpaper; anything else (workshop
    // directory) → rustwalld. Extension-based so it
    // also works for paths that do not exist (yet).
    let is_media = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "mp4" | "webm" | "mov" | "mkv" | "gif"
            )
        });
    if is_media {
        PlayerKind::Video
    } else {
        PlayerKind::Scene
    }
}

fn player_bin(kind: PlayerKind) -> &'static str {
    match kind {
        PlayerKind::Scene => "rustwalld",
        PlayerKind::Video => "mpvpaper",
    }
}

fn player_namespace(kind: PlayerKind) -> &'static str {
    match kind {
        PlayerKind::Scene => "rustwalld",
        PlayerKind::Video => "mpvpaper",
    }
}

fn player_units(kind: PlayerKind) -> [&'static str; 2] {
    match kind {
        PlayerKind::Scene => [ENGINE_UNIT, ENGINE_UNIT_NEXT],
        PlayerKind::Video => [MPV_UNIT, MPV_UNIT_NEXT],
    }
}

const ALL_ENGINE_UNITS: [&str; 4] = [ENGINE_UNIT, ENGINE_UNIT_NEXT, MPV_UNIT, MPV_UNIT_NEXT];

/// mpvpaper argv for `target`: one process covers every output
/// (`ALL`), or the single named output when there is exactly one.
fn mpvpaper_argv(target: &Path, outputs: &[String]) -> Vec<String> {
    let output = if outputs.len() == 1 {
        outputs[0].clone()
    } else {
        "ALL".to_string()
    };
    vec![
        "-o".to_string(),
        // hwdec=vaapi + vo=gpu-next measured on UHD 730 with a 4K
        // wallpaper: 212 MB / ~3% CPU, vs 552 MB / ~130% with the
        // default VO (dmabuf feedback path). The remaining ~210 MB
        // is the irreducible 4K decode surface pool.
        "no-audio loop-file=inf hwdec=vaapi vo=gpu-next".to_string(),
        output,
        target.display().to_string(),
    ]
}

fn player_argv(kind: PlayerKind, target: &Path, outputs: &[String]) -> Vec<String> {
    match kind {
        PlayerKind::Scene => engine_argv(target, outputs),
        PlayerKind::Video => mpvpaper_argv(target, outputs),
    }
}

fn wayland_display() -> String {
    std::env::var("WAYLAND_DISPLAY").unwrap_or_default()
}

/// True when every output's active workspace holds a fullscreen or
/// maximized window, i.e. the animated wallpaper is fully covered
/// and can be SIGSTOP-paused at zero visible cost.
pub(crate) fn outputs_covered(
    outputs: &[String],
    active: &std::collections::HashMap<String, String>,
    fullscreen: &std::collections::HashMap<String, std::collections::HashSet<String>>,
    maximized: &std::collections::HashMap<String, std::collections::HashSet<String>>,
) -> bool {
    !outputs.is_empty()
        && outputs.iter().all(|name| {
            let Some(active) = active.get(name) else {
                return false;
            };
            fullscreen.get(name).is_some_and(|set| set.contains(active))
                || maximized.get(name).is_some_and(|set| set.contains(active))
        })
}

/// Cost-trimming engine flags applied on every launch: no audio
/// (muted + no analysis), no particle systems, no parallax/mouse
/// tracking. Scenes designed around those features degrade to
/// their static base layer instead of simulating per frame.
const ENGINE_TRIM_FLAGS: [&str; 6] = [
    "--silent",
    "--disable-particles",
    "--disable-parallax",
    "--disable-mouse",
    // Compositor-GPU viewport scaling: rustwalld uploads source-sized
    // frames and Hyprland's texture scaler upscales them, keeping CPU
    // near-idle on animated picks (slightly softer than the CPU
    // nearest-neighbour path; accepted for the always-on pick flow).
    "--gpu-scale",
    // hyprrust is the only pauser (its covered check is per active
    // workspace); the engine's own global fullscreen detector would
    // freeze the wallpaper for fullscreen windows on other
    // workspaces where it is perfectly visible.
    "--no-fullscreen-pause",
];

/// Engine argv (after the binary name) for `target` on `outputs`.
fn engine_argv(target: &Path, outputs: &[String]) -> Vec<String> {
    let target = target.display().to_string();
    let mut argv: Vec<String> = ENGINE_TRIM_FLAGS.iter().map(|s| s.to_string()).collect();
    if outputs.is_empty() {
        argv.push(target);
        return argv;
    }
    for name in outputs {
        argv.extend(
            [
                "--screen-root",
                name,
                "--bg",
                &target,
                "--scaling",
                "fill",
                "--clamp",
                "border",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
    }
    argv
}

/// Which unit the next switch launches on: the alternate when only
/// the primary is active, otherwise the primary.
fn pick_target_unit(
    primary_active: bool,
    next_active: bool,
    primary: &'static str,
    next: &'static str,
) -> &'static str {
    if primary_active && !next_active {
        next
    } else {
        primary
    }
}

/// systemd-run argv prefix carrying the session env the engine
/// needs (a transient unit gets neither var by default).
fn systemd_run_env_args() -> Vec<String> {
    let mut args = vec!["--setenv=XDG_SESSION_TYPE=wayland".to_string()];
    let display = wayland_display();
    if !display.is_empty() {
        args.push(format!("--setenv=WAYLAND_DISPLAY={display}"));
    }
    args
}

fn run_quiet(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn unit_active(unit: &str) -> bool {
    run_quiet("systemctl", &["--user", "is-active", "--quiet", unit])
}

fn unit_main_pid(unit: &str) -> Option<u32> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "show", unit, "-p", "MainPID", "--value"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Sends SIGCONT to every running engine process, synchronously.
/// Used at bar startup to clear a pause left by a previous bar
/// instance (whose in-memory pause flag died with it); synchronous
/// so the first covered-evaluation afterwards ordering is exact.
pub(crate) fn cont_engine() {
    signal_engine("-CONT");
}

/// Sends `signal` (e.g. "-STOP") to every running wallpaper player
/// process synchronously; true when at least one was signaled.
/// Synchronous so callers only record state that actually applied
/// (a fire-and-forget shell kill racing a launch would desync).
pub(crate) fn signal_engine(signal: &str) -> bool {
    let Ok(out) = std::process::Command::new("pidof")
        .args(["rustwalld", "linux-wallpaperengine", "mpvpaper"])
        .output()
    else {
        return false;
    };
    let mut signaled = false;
    for token in String::from_utf8_lossy(&out.stdout).split_whitespace() {
        if token.parse::<u32>().is_ok() {
            let ok = std::process::Command::new("kill")
                .args([signal, token])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            signaled |= ok;
        }
    }
    signaled
}

/// True when `hyprctl layers` output lists an engine surface owned
/// by `pid` (the new scene is actually on screen).
/// MinRustWM `query layers` reply lines:
/// `layer ns={} output={} layer={:?} geo={x},{y},{w},{h} pid={}`.
fn layers_query_contain(text: &str, pid: u32, namespace: &str) -> bool {
    let ns = format!("ns={namespace} ");
    let pid_suffix = format!("pid={pid}");
    text.lines()
        .any(|line| line.contains(&ns) && line.ends_with(&pid_suffix))
}

/// Whether the new player's surface is mapped: polls MinRustWM's
/// layers query when that backend is active, else `hyprctl layers`.
/// `None` when neither can be polled (caller swaps blind).
fn poll_layer_mapped(kind: PlayerKind, pid: u32) -> Option<bool> {
    if crate::hypr::minrust_active() {
        return crate::hypr::query_minrust("layers")
            .map(|text| layers_query_contain(&text, pid, player_namespace(kind)));
    }
    let out = std::process::Command::new("hyprctl")
        .arg("layers")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(layers_contain_pid(
        &String::from_utf8_lossy(&out.stdout),
        pid,
        player_namespace(kind),
    ))
}

fn layers_contain_pid(layers: &str, pid: u32, namespace: &str) -> bool {
    let needle = format!("namespace: {namespace}, pid: {pid}");
    // The char after the pid must not be another digit (pid 424
    // must not match the line for pid 4242).
    let mut from = 0;
    while let Some(at) = layers[from..].find(&needle) {
        let after = from + at + needle.len();
        if !layers[after..].starts_with(|c: char| c.is_ascii_digit()) {
            return true;
        }
        from = after;
    }
    false
}

/// Generation of the latest engine switch request. A switch thread
/// captures its generation at spawn; a newer switch, or clearing the
/// engine for a static pick, bumps it. A thread whose generation is
/// stale must tear down only its own launch and never stop other
/// units or respawn its target (that would resurrect an animated
/// wallpaper over a static pick made while it was still polling).
static ENGINE_SWITCH_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn next_engine_switch_generation() -> u64 {
    ENGINE_SWITCH_GENERATION
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1)
}

/// Invalidates any in-flight engine switch (see the generation note).
pub(crate) fn cancel_engine_switches() {
    let _ = next_engine_switch_generation();
}

fn engine_switch_stale(generation: u64) -> bool {
    generation != ENGINE_SWITCH_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

/// CONT before TERM so a SIGSTOP-paused process can die.
fn kill_process_cont_term(pid: u32) {
    for signal in ["-CONT", "-TERM"] {
        let _ = std::process::Command::new("kill")
            .args([signal, &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Starts the animated wallpaper at `target`. With `replace`
/// (chooser/config picks) the new engine launches on the alternate
/// transient unit and the old one is stopped only after the new
/// surface maps, so the static fallback never flashes through.
/// Without `replace` (bar startup) an already-running engine is
/// left alone.
pub(crate) fn spawn_engine(target: &Path, outputs: &[String], replace: bool) {
    if !replace {
        crate::actions::spawn_shell(&engine_launch_command(target, outputs));
        return;
    }
    let target = target.to_path_buf();
    let outputs = outputs.to_vec();
    let generation = next_engine_switch_generation();
    std::thread::spawn(move || engine_switch(&target, &outputs, generation));
}

fn engine_switch(target: &Path, outputs: &[String], generation: u64) {
    let kind = player_for_path(target);
    let [primary, next] = player_units(kind);
    let unit = pick_target_unit(unit_active(primary), unit_active(next), primary, next);
    run_quiet("systemctl", &["--user", "stop", unit]);
    run_quiet("systemctl", &["--user", "reset-failed", unit]);

    let mut args: Vec<String> = vec![
        "--user".into(),
        "--collect".into(),
        format!("--unit={unit}"),
    ];
    args.extend(systemd_run_env_args());
    args.push(player_bin(kind).into());
    args.extend(player_argv(kind, target, outputs));
    let started = std::process::Command::new("systemd-run")
        .args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let new_pid = started.then(|| unit_main_pid(unit)).flatten();
    let Some(new_pid) = new_pid.filter(|&pid| pid > 0) else {
        // Launch failed outright: fall back to the plain shell path
        // against the primary unit (stops everything, starts fresh).
        // A stale switch (superseded while launching) must not: its
        // fallback would kill and relaunch over the newer choice.
        if !engine_switch_stale(generation) {
            crate::actions::spawn_shell(&format!(
                "kill -CONT $(pidof rustwalld linux-wallpaperengine mpvpaper) 2>/dev/null; \
                 kill $(pidof rustwalld linux-wallpaperengine mpvpaper) 2>/dev/null; true; {}",
                engine_launch_command(target, outputs)
            ));
        }
        return;
    };

    // Wait until the new surface is mapped (or the pid dies / a
    // generous timeout passes), keeping the old engine painting.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if engine_switch_stale(generation) || !pid_alive(new_pid) {
            break;
        }
        match poll_layer_mapped(kind, new_pid) {
            Some(true) => break,
            Some(false) => {}
            None => {
                // Nothing to poll (no hyprctl / no MinRust socket):
                // give the engine a moment, then swap anyway.
                std::thread::sleep(std::time::Duration::from_secs(2));
                break;
            }
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    if engine_switch_stale(generation) {
        // Superseded while polling (a static pick cleared the
        // engine, or a newer switch replaced this target): tear
        // down only our own launch. Stopping the other units or
        // respawning below would kill/resurrect over the new choice.
        run_quiet("systemctl", &["--user", "stop", unit]);
        kill_process_cont_term(new_pid);
        return;
    }

    // A covered-paused old engine cannot die on SIGTERM until
    // continued (systemctl stop would block on it); CONT everyone
    // first (the new engine is running, so CONT is a no-op for it).
    cont_engine();
    for other in ALL_ENGINE_UNITS {
        if other != unit {
            run_quiet("systemctl", &["--user", "stop", other]);
        }
    }
    if let Ok(out) = std::process::Command::new("pidof")
        .args(["rustwalld", "linux-wallpaperengine", "mpvpaper"])
        .output()
    {
        for token in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            if let Ok(pid) = token.parse::<u32>()
                && pid != new_pid
            {
                // CONT before TERM so a paused engine can die.
                kill_process_cont_term(pid);
            }
        }
    }
    // Dead-pid fallback resurrects a crashed launch — but never a
    // launch the stop phase just killed on purpose at the user's
    // newer static pick (stale check again: the stop phase above
    // can take seconds, long enough for the choice to change).
    if !pid_alive(new_pid) && !engine_switch_stale(generation) {
        crate::actions::spawn_shell(&engine_launch_command(target, outputs));
    }
}

/// Shell command that runs the animated wallpaper at `target` (a
/// workshop directory) under `rustwalld`, managed as the
/// transient user unit `hyprrust-wallpaperengine` so it survives bar
/// restarts (a plain child would die with the service cgroup). An
/// already-running engine is left alone. Used at bar startup and as
/// the fallback when the overlap switch cannot launch.
pub(crate) fn engine_launch_command(target: &Path, outputs: &[String]) -> String {
    let kind = player_for_path(target);
    let bin = player_bin(kind);
    let unit = player_units(kind)[0];
    // Without a screen specification the WE build creates no layer
    // surface at all (verified live): scene argv carries an
    // explicit `--screen-root … --bg …` per output. mpvpaper argv
    // names one output or ALL.
    let engine_args = player_argv(kind, target, outputs)
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    // The engine refuses to start without XDG_SESSION_TYPE (it
    // cannot detect the window server otherwise) and needs
    // WAYLAND_DISPLAY. Neither is in a transient unit's environment
    // by default, so pass both explicitly on every launch path.
    // The systemd-run command is built from the same argv parts as
    // the overlap switch (systemd_run_env_args + player_argv) so
    // the two paths cannot drift apart again.
    let wayland_display = wayland_display();
    let env_prefix = if wayland_display.is_empty() {
        "XDG_SESSION_TYPE=wayland ".to_string()
    } else {
        format!(
            "XDG_SESSION_TYPE=wayland WAYLAND_DISPLAY={} ",
            shell_quote(&wayland_display)
        )
    };
    let mut run_args: Vec<String> = vec![
        "--user".to_string(),
        "--collect".to_string(),
        format!("--unit={unit}"),
    ];
    run_args.extend(systemd_run_env_args());
    run_args.push(bin.to_string());
    run_args.extend(player_argv(kind, target, outputs));
    let run_cmd = run_args
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let launch = format!(
        "systemd-run {run_cmd} \
         || {env_prefix}setsid systemd-cat -t {unit} \
            {bin} {engine_args} >/dev/null 2>&1 &"
    );
    format!("pidof {bin} >/dev/null || {launch}")
}

/// Shell command that stops the animated engine however it was
/// started. CONT first: a SIGSTOP-paused engine cannot act on a
/// pending SIGTERM until it is continued, so TERM alone would
/// leave it frozen (and its stale frame on screen) forever.
pub(crate) const ENGINE_STOP_COMMAND: &str = "kill -CONT $(pidof rustwalld linux-wallpaperengine mpvpaper) 2>/dev/null; \
     kill $(pidof rustwalld linux-wallpaperengine mpvpaper) 2>/dev/null; true";

/// Persists several `[wallpaper]` keys in the config file at
/// `config_path`, preserving every other line. The new text is
/// validated by a full config load from a temp file before it
/// replaces the live config (temp+rename, or direct write through a
/// symlink), so a bad edit can never brick the running bar. Missing
/// keys are inserted at the end of the section (or a new section is
/// appended).
pub(crate) fn set_wallpaper_keys(
    config_path: &Path,
    updates: &[(&str, &str)],
) -> Result<(), String> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|e| format!("cannot read {}: {e}", config_path.display()))?;
    let line_for = |key: &str, value: &str| {
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        format!("{key} = \"{escaped}\"")
    };
    let mut pending: Vec<(&str, String)> =
        updates.iter().map(|(k, v)| (*k, line_for(k, v))).collect();
    let mut out: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut saw_section = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_section {
                for (_, new_line) in pending.drain(..) {
                    out.push(new_line);
                }
            }
            in_section = trimmed == "[wallpaper]";
            saw_section |= in_section;
        }
        if in_section
            && let Some(pos) = pending.iter().position(|(key, _)| {
                trimmed
                    .strip_prefix(key)
                    .is_some_and(|rest| rest.trim_start().starts_with('='))
            })
        {
            let (_, new_line) = pending.remove(pos);
            out.push(new_line);
            continue;
        }
        out.push(line.to_string());
    }
    if in_section {
        for (_, new_line) in pending.drain(..) {
            out.push(new_line);
        }
    }
    let mut new_text = out.join("\n");
    new_text.push('\n');
    if !saw_section {
        new_text.push_str("[wallpaper]\n");
        for (key, value) in updates {
            new_text.push_str(&line_for(key, value));
            new_text.push('\n');
        }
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
        set_wallpaper_keys(&cfg, &[("path", &img.display().to_string())]).unwrap();
        let loaded = crate::config::Config::load_from(&cfg).unwrap();
        assert_eq!(
            loaded.wallpaper.path.as_deref(),
            Some(img.to_str().unwrap())
        );
        assert_eq!(loaded.bar.width, 48);
        // No [wallpaper] section yet: one is appended.
        let cfg2 = dir.join("config2.toml");
        std::fs::write(&cfg2, "[bar]\nwidth = 48\n").unwrap();
        set_wallpaper_keys(&cfg2, &[("path", &img.display().to_string())]).unwrap();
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

    #[test]
    fn color_categories_cover_the_buckets() {
        assert_eq!(color_category(255, 10, 10), "red");
        assert_eq!(color_category(120, 72, 20), "brown");
        assert_eq!(color_category(255, 140, 0), "orange");
        assert_eq!(color_category(240, 220, 20), "yellow");
        assert_eq!(color_category(20, 200, 60), "green");
        assert_eq!(color_category(20, 200, 200), "cyan");
        assert_eq!(color_category(30, 60, 230), "blue");
        assert_eq!(color_category(140, 40, 220), "purple");
        assert_eq!(color_category(240, 80, 180), "pink");
        assert_eq!(color_category(128, 128, 128), "grey");
        assert_eq!(color_category(245, 245, 245), "white");
        assert_eq!(color_category(15, 15, 18), "black");
        // Average of a 2x1 red/blue thumb is purple-ish, not an error.
        let rgba = vec![255, 0, 0, 255, 0, 0, 255, 255];
        assert_eq!(avg_color_category(&rgba), Some("purple"));
        assert_eq!(avg_color_category(&[9, 9, 9, 0]), None);
    }

    #[test]
    fn project_json_parses_flat_fields() {
        let text = r#"{"title":"Blue Sky [4K]","type":"scene","preview":"preview.gif"}"#;
        let info = parse_project_json(text).unwrap();
        assert!(info.animated);
        assert_eq!(info.title.as_deref(), Some("Blue Sky [4K]"));
        assert_eq!(info.preview.as_deref(), Some("preview.gif"));
        let img = parse_project_json(r#"{"title":"Pic","type":"image"}"#).unwrap();
        assert!(!img.animated);
        let vid = parse_project_json(
            r#"{"title":"Clip","type":"video","file":"Above Nyc 4K V2.mp4","preview":"preview.jpg"}"#,
        )
        .unwrap();
        assert!(vid.animated && vid.video);
        assert_eq!(vid.file.as_deref(), Some("Above Nyc 4K V2.mp4"));
        assert_eq!(parse_project_json("not json"), None);
        let esc = parse_project_json(r#"{"type":"Scene","title":"a \"quoted\" name"}"#).unwrap();
        assert!(esc.animated);
        assert_eq!(esc.title.as_deref(), Some("a \"quoted\" name"));
        // Nested decoys (real project.json shape) must not win.
        let nested = parse_project_json(
            "{\"general\":{\"properties\":{\"type\":\"color\"}},\"preview\":\"preview.jpg\",\"title\":\"Real\",\"type\":\"scene\"}",
        )
        .unwrap();
        assert!(nested.animated);
        assert_eq!(nested.title.as_deref(), Some("Real"));
        assert_eq!(nested.preview.as_deref(), Some("preview.jpg"));
    }

    #[test]
    fn scan_workshop_finds_only_animated_items() {
        let root = std::env::temp_dir().join(format!("hyprrust-ws-{}", std::process::id()));
        for (id, ty) in [("111", "scene"), ("222", "image"), ("333", "video")] {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("project.json"),
                format!(r#"{{"title":"Item {id}","type":"{ty}","file":"clip.mp4","preview":"preview.jpg"}}"#),
            )
            .unwrap();
        }
        std::fs::write(root.join("333/clip.mp4"), b"not a real video").unwrap();
        std::fs::create_dir_all(root.join("444")).unwrap(); // no project.json
        let found = scan_animated_workshop(&root);
        let labels: Vec<&str> = found.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, vec!["Item 111", "Item 333"]);
        assert_eq!(found[0].kind, WallKind::Animated);
        assert_eq!(found[0].path, root.join("111"));
        assert_eq!(found[1].kind, WallKind::Video);
        assert_eq!(found[1].path, root.join("333/clip.mp4"));
        assert!(found.iter().all(|e| e.preview.as_deref()
            == Some(root.join("111").join("preview.jpg").as_path())
            || e.preview.as_deref() == Some(root.join("333").join("preview.jpg").as_path())));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn menu_filter_matches_name_color_and_kind() {
        let mut menu = WallpaperMenuState::default();
        menu.entries = vec![
            WallpaperEntry {
                path: std::path::PathBuf::from("/x/red-sunset.jpg"),
                kind: WallKind::Static,
                label: "red-sunset.jpg".into(),
                preview: None,
            },
            WallpaperEntry {
                path: std::path::PathBuf::from("/x/Workshop/42"),
                kind: WallKind::Animated,
                label: "Night Forest".into(),
                preview: None,
            },
            WallpaperEntry {
                path: std::path::PathBuf::from("/x/ocean.jpg"),
                kind: WallKind::Static,
                label: "ocean.jpg".into(),
                preview: None,
            },
        ];
        menu.thumbs = vec![None; 3];
        menu.colors = vec![Some("red"), None, Some("blue")];
        menu.decoded = vec![true; 3];
        menu.rebuild_view();
        assert_eq!(menu.rows.len(), 3);
        assert!(menu.rows[1].starts_with("[live] "));

        menu.type_char(Some('r'));
        menu.type_char(Some('e'));
        menu.type_char(Some('d'));
        assert_eq!(menu.rows, vec!["red-sunset.jpg"]);
        menu.type_char(None);
        menu.type_char(None);
        menu.type_char(None);
        menu.query = "live".into();
        menu.rebuild_view();
        assert_eq!(menu.rows.len(), 1);
        assert_eq!(menu.entry_at(0).map(|e| e.kind), Some(WallKind::Animated));
        menu.query = "blue".into();
        menu.rebuild_view();
        assert_eq!(menu.rows, vec!["ocean.jpg"]);
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn evict_thumbs_caps_retained_outside_view() {
        let mut menu = WallpaperMenuState::default();
        menu.entries = (0..120)
            .map(|i| WallpaperEntry {
                path: std::path::PathBuf::from(format!("/x/{i}.jpg")),
                kind: WallKind::Static,
                label: format!("{i}.jpg"),
                preview: None,
            })
            .collect();
        let dummy = crate::metrics::TrayIcon {
            service: String::new(),
            title: String::new(),
            width: 1,
            height: 1,
            rgba: std::rc::Rc::new(vec![0; 4]),
        };
        menu.thumbs = (0..120).map(|_| Some(dummy.clone())).collect();
        menu.colors = vec![None; 120];
        menu.decoded = vec![true; 120];
        menu.view = (0..20).collect();
        menu.evict_thumbs();
        let retained = menu.thumbs.iter().filter(|t| t.is_some()).count();
        assert_eq!(retained, MAX_RETAINED_THUMBS);
        assert!(menu.thumbs[19].is_some());
        assert!(menu.thumbs[119].is_none());
        // Colors/decoded flags survive eviction (search still works).
        assert!(menu.decoded[119]);
    }

    #[test]
    fn set_keys_writes_path_and_engine() {
        let dir = std::env::temp_dir().join(format!("hyprrust-setkeys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        let img = dir.join("new.jpg");
        std::fs::write(&img, include_bytes!("../tests/fixtures/tiny-red-2x2.jpg")).unwrap();
        let img = img.to_str().unwrap().to_string();
        std::fs::write(&cfg, "[wallpaper]\npath = \"/old/pic.png\"\n").unwrap();
        // engine must name an existing directory (config validation).
        let engine_dir = dir.display().to_string();
        set_wallpaper_keys(&cfg, &[("engine", &engine_dir), ("path", &img)]).unwrap();
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            text.contains(&format!("engine = \"{engine_dir}\"")),
            "{text}"
        );
        assert!(text.contains(&format!("path = \"{img}\"")), "{text}");
        assert!(!text.contains("/old/pic.png"), "{text}");
        // Clearing the engine writes an empty string, not a removed key.
        set_wallpaper_keys(&cfg, &[("engine", "")]).unwrap();
        let loaded = crate::config::Config::load_from(&cfg).unwrap();
        assert_eq!(loaded.wallpaper.engine, "");
        assert_eq!(loaded.wallpaper.path.as_deref(), Some(img.as_str()));
        // A media file is also a valid engine target (mpvpaper).
        let clip = dir.join("clip.mp4");
        std::fs::write(&clip, b"").unwrap();
        let clip = clip.to_str().unwrap().to_string();
        set_wallpaper_keys(&cfg, &[("engine", &clip)]).unwrap();
        let loaded = crate::config::Config::load_from(&cfg).unwrap();
        assert_eq!(loaded.wallpaper.engine, clip);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_launch_includes_screen_root_per_output() {
        let cmd = engine_launch_command(
            Path::new("/ws/431960/42"),
            &["HDMI-A-2".to_string(), "DP-1".to_string()],
        );
        assert!(
            cmd.contains("'--screen-root' 'HDMI-A-2' '--bg' '/ws/431960/42'"),
            "{cmd}"
        );
        assert!(
            cmd.contains("'--screen-root' 'DP-1' '--bg' '/ws/431960/42'"),
            "{cmd}"
        );
        assert!(cmd.contains("--setenv=XDG_SESSION_TYPE=wayland"), "{cmd}");
        assert!(cmd.contains("pidof rustwalld"), "{cmd}");
        assert!(cmd.contains("'--gpu-scale'"), "{cmd}");
        assert!(cmd.contains("'rustwalld'"), "{cmd}");
        // Stop/pause paths must also reach a legacy engine instance.
        assert!(
            ENGINE_STOP_COMMAND.contains("pidof rustwalld linux-wallpaperengine"),
            "{ENGINE_STOP_COMMAND}"
        );
        assert!(!cmd.contains("pkill"), "{cmd}");
        let bare = engine_launch_command(Path::new("/ws/42"), &[]);
        assert!(bare.contains("--disable-mouse"), "{bare}");
        assert!(bare.contains("'/ws/42'"), "{bare}");
        // Video targets launch mpvpaper on its own unit.
        let video = engine_launch_command(
            Path::new("/ws/431960/42/clip.mp4"),
            &["HDMI-A-2".to_string(), "DP-1".to_string()],
        );
        assert!(video.contains("--unit=hyprrust-mpvpaper"), "{video}");
        assert!(video.contains("mpvpaper"), "{video}");
        assert!(video.contains("'ALL'"), "{video}");
        assert!(video.contains("pidof mpvpaper"), "{video}");
    }

    #[test]
    fn overlap_switch_picks_alternate_unit_and_matches_layers() {
        assert_eq!(
            pick_target_unit(true, false, ENGINE_UNIT, ENGINE_UNIT_NEXT),
            ENGINE_UNIT_NEXT
        );
        assert_eq!(
            pick_target_unit(false, false, ENGINE_UNIT, ENGINE_UNIT_NEXT),
            ENGINE_UNIT
        );
        assert_eq!(
            pick_target_unit(false, true, MPV_UNIT, MPV_UNIT_NEXT),
            MPV_UNIT
        );
        assert_eq!(
            pick_target_unit(true, true, MPV_UNIT, MPV_UNIT_NEXT),
            MPV_UNIT
        );
        let layers = "\t\tLayer 0x1: xywh: 0 0 1920 1080, a: 1, namespace: rustwalld, pid: 4242\n\t\tLayer 0x2: xywh: 0 0 48 1080, a: 1, namespace: hyprrust, pid: 99\n\t\tLayer 0x3: xywh: 0 0 1920 1080, a: 1, namespace: mpvpaper, pid: 777\n";
        assert!(layers_contain_pid(layers, 4242, "rustwalld"));
        assert!(!layers_contain_pid(layers, 424, "rustwalld"));
        assert!(!layers_contain_pid(layers, 99, "rustwalld"));
        assert!(layers_contain_pid(layers, 777, "mpvpaper"));
        assert!(!layers_contain_pid(layers, 777, "rustwalld"));
        let minrust_layers = "layer ns=hyprrust output=HDMI-A-1 layer=Overlay geo=0,0,48,1080 pid=99\nlayer ns=mpvpaper output=HDMI-A-1 layer=Bottom geo=0,0,1920,1080 pid=4242\nlayer ns=rustwalld output=HDMI-A-1 layer=Bottom geo=0,0,1920,1080 pid=424\n";
        assert!(layers_query_contain(minrust_layers, 4242, "mpvpaper"));
        assert!(layers_query_contain(
            minrust_layers,
            424,
            "rustwalld"
        ));
        assert!(!layers_query_contain(minrust_layers, 424, "mpvpaper"));
        assert!(!layers_query_contain(minrust_layers, 99, "mpvpaper"));
        assert_eq!(
            mpvpaper_argv(Path::new("/v/clip.mp4"), &["HDMI-A-2".to_string()]),
            vec!["-o", "no-audio loop-file=inf hwdec=vaapi vo=gpu-next", "HDMI-A-2", "/v/clip.mp4"]
        );
        assert_eq!(
            mpvpaper_argv(
                Path::new("/v/clip.mp4"),
                &["HDMI-A-2".to_string(), "DP-1".to_string()]
            ),
            vec!["-o", "no-audio loop-file=inf hwdec=vaapi vo=gpu-next", "ALL", "/v/clip.mp4"]
        );
        let argv = engine_argv(Path::new("/ws/42"), &["HDMI-A-2".to_string()]);
        assert_eq!(
            argv,
            vec![
                "--silent",
                "--disable-particles",
                "--disable-parallax",
                "--disable-mouse",
                "--gpu-scale",
                "--no-fullscreen-pause",
                "--screen-root",
                "HDMI-A-2",
                "--bg",
                "/ws/42",
                "--scaling",
                "fill",
                "--clamp",
                "border"
            ]
        );
    }

    #[test]
    fn downscaled_variant_prefers_1080p_sibling() {
        let dir = std::env::temp_dir().join("hyprrust-1080p-variant-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("clip.mp4"), b"x").unwrap();
        assert_eq!(downscaled_variant(&dir.join("clip.mp4")), None);
        std::fs::write(dir.join("clip.1080p.mp4"), b"x").unwrap();
        assert_eq!(
            downscaled_variant(&dir.join("clip.mp4")),
            Some(dir.join("clip.1080p.mp4"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn outputs_covered_requires_every_output_covered() {
        use std::collections::{HashMap, HashSet};
        let outputs = vec!["HDMI-A-2".to_string(), "DP-1".to_string()];
        let active: HashMap<String, String> = [
            ("HDMI-A-2".to_string(), "1".to_string()),
            ("DP-1".to_string(), "2".to_string()),
        ]
        .into_iter()
        .collect();
        let full: HashMap<String, HashSet<String>> =
            [("HDMI-A-2".to_string(), HashSet::from(["1".to_string()]))]
                .into_iter()
                .collect();
        let maximized: HashMap<String, HashSet<String>> =
            [("DP-1".to_string(), HashSet::from(["2".to_string()]))]
                .into_iter()
                .collect();
        // HDMI fullscreen + DP maximized: fully covered.
        assert!(outputs_covered(&outputs, &active, &full, &maximized));
        // Fullscreen on an inactive workspace does not cover.
        let other: HashMap<String, HashSet<String>> =
            [("DP-1".to_string(), HashSet::from(["9".to_string()]))]
                .into_iter()
                .collect();
        assert!(!outputs_covered(&outputs, &active, &full, &other));
        assert!(!outputs_covered(&[], &active, &full, &maximized));
    }

    #[test]
    fn engine_switch_generation_invalidates_older_switches() {
        let first = next_engine_switch_generation();
        assert!(!engine_switch_stale(first));
        // A newer switch (or a static pick cancelling switches)
        // supersedes the previous generation.
        let second = next_engine_switch_generation();
        assert!(engine_switch_stale(first));
        assert!(!engine_switch_stale(second));
        cancel_engine_switches();
        assert!(engine_switch_stale(second));
    }
}
