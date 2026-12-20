//! Tintable raster icon masks (PNG alpha + a subset SVG rasterizer).
//!
//! Module icons may be a glyph (the historical path), a file path
//! (`icon = "/path/to/icon.svg"` or `~/...`), or a themed icon name
//! (`icon = "folder"`). Files resolve to a tintable alpha mask
//! cached per (path, pixel size) and tinted by the existing icon
//! color at draw time — the same coverage-blend the glyph pipeline
//! uses, so recoloring and state-rule icon swaps are free.
//!
//! Two cache flavours share the resolution: alpha masks (tinted module
//! icons) and premultiplied RGBA images (launcher thumbnails), where
//! achromatic/symbolic art is flagged `tintable` so callers can tint it
//! while colorful logos keep their palette.
//!
//! SVG support is a hand-rolled fill+stroke subset (see `svg.rs`):
//! `<path>` commands, `<rect>` (rounded too), `<circle>`, `<ellipse>`,
//! `<polygon>`/`<polyline>`, nested group transforms and style
//! inheritance, fractional opacity, `fill-rule`, approximated strokes,
//! and basic `<use>` references. Definition subtrees are never painted;
//! gradients paint flat, and text, filters, and dash patterns are
//! ignored. Rasterization runs at 4x supersampling, box-downsampled to
//! coverage — resolution-independent like glyphs.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
};

use crate::svg::rasterize_svg;

/// One cached icon: per-pixel alpha coverage, cropped to content.
pub(crate) struct IconMask {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) alpha: Vec<u8>,
}

/// One cached color icon: premultiplied RGBA, cropped to content.
/// `tintable` marks single-paint icons (symbolic themes, line art)
/// that callers should tint instead of drawing in their own color.
pub(crate) struct IconImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
    pub(crate) tintable: bool,
}

/// Hard cap on total cached mask bytes; the whole cache clears when
/// exceeded (icons are few and re-derivable, like the glyph caches).
const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Refuse absurd source files (decode bombs via icon paths).
const MAX_SOURCE_BYTES: u64 = 4 * 1024 * 1024;

/// Resolved-icon cache, owned by the text renderer (its users are
/// exactly the draw paths that already hold `&mut TextRenderer`).
#[derive(Default)]
pub(crate) struct IconCache {
    entries: HashMap<(PathBuf, u32), Rc<IconMask>>,
    /// Spec-level memo (including misses): theme lookup walks the
    /// filesystem, so it must not rerun per frame per row.
    by_spec: HashMap<(String, u32), Option<Rc<IconMask>>>,
    bytes: usize,
    color_entries: HashMap<(PathBuf, u32), Rc<IconImage>>,
    color_by_spec: HashMap<(String, u32), Option<Rc<IconImage>>>,
    color_bytes: usize,
    /// Directory relative icon paths resolve against (the config
    /// file's directory), not the process CWD.
    base_dir: Option<PathBuf>,
}

impl IconCache {
    /// Sets the directory relative icon paths resolve against.
    pub(crate) fn set_base_dir(&mut self, dir: &Path) {
        self.base_dir = Some(dir.to_path_buf());
        self.by_spec.clear();
        self.color_by_spec.clear();
    }

    /// Resolves an icon spec (path or themed name) to a mask whose
    /// longest side is `pixel_size` device pixels.
    pub(crate) fn resolve(&mut self, spec: &str, pixel_size: u32) -> Option<Rc<IconMask>> {
        let key = (spec.to_string(), pixel_size);
        if let Some(hit) = self.by_spec.get(&key) {
            return hit.clone();
        }
        let mask = resolve_icon_path(spec, self.base_dir.as_deref())
            .and_then(|path| self.mask_for_path(&path, pixel_size));
        if self.by_spec.len() >= 1024 {
            self.by_spec.clear();
        }
        self.by_spec.insert(key, mask.clone());
        mask
    }

    /// Resolves an icon spec to a full-color (premultiplied RGBA)
    /// image whose longest side is `pixel_size`, from cache when
    /// possible. Uses its own cache so the alpha-mask users do not pay
    /// for color pixels.
    pub(crate) fn resolve_image(&mut self, spec: &str, pixel_size: u32) -> Option<Rc<IconImage>> {
        let key = (spec.to_string(), pixel_size);
        if let Some(hit) = self.color_by_spec.get(&key) {
            return hit.clone();
        }
        let image = resolve_icon_path(spec, self.base_dir.as_deref())
            .and_then(|path| self.image_for_path(&path, pixel_size));
        if self.color_by_spec.len() >= 1024 {
            self.color_by_spec.clear();
        }
        self.color_by_spec.insert(key, image.clone());
        image
    }

    /// Loads (or returns the cached) color image for one file at one
    /// size.
    pub(crate) fn image_for_path(&mut self, path: &Path, pixel_size: u32) -> Option<Rc<IconImage>> {
        if pixel_size == 0 {
            return None;
        }
        let key = (path.to_path_buf(), pixel_size);
        if let Some(image) = self.color_entries.get(&key) {
            return Some(Rc::clone(image));
        }
        let image = Rc::new(load_image(path, pixel_size)?);
        if self.color_bytes + image.rgba.len() > MAX_CACHE_BYTES {
            self.color_entries.clear();
            self.color_by_spec.clear();
            self.color_bytes = 0;
        }
        self.color_bytes += image.rgba.len();
        self.color_entries.insert(key, Rc::clone(&image));
        Some(image)
    }

    /// Loads (or returns the cached) mask for one file at one size.
    pub(crate) fn mask_for_path(&mut self, path: &Path, pixel_size: u32) -> Option<Rc<IconMask>> {
        if pixel_size == 0 {
            return None;
        }
        let key = (path.to_path_buf(), pixel_size);
        if let Some(mask) = self.entries.get(&key) {
            return Some(Rc::clone(mask));
        }
        let mask = load_mask(path, pixel_size)?;
        let mask = Rc::new(mask);
        if mask.alpha.len() > MAX_CACHE_BYTES {
            return Some(mask);
        }
        if self.bytes + mask.alpha.len() > MAX_CACHE_BYTES {
            self.entries.clear();
            self.by_spec.clear();
            self.bytes = 0;
        }
        self.bytes += mask.alpha.len();
        self.entries.insert(key, Rc::clone(&mask));
        Some(mask)
    }
}

/// Converts a color image to premultiplied RGBA tinted with `color`
/// (same convention as `tinted_rgba`).
pub(crate) fn tinted_image(image: &IconImage, color: crate::config::Color) -> Vec<u8> {
    let mut out = Vec::with_capacity(image.rgba.len());
    for px in image.rgba.as_chunks::<4>().0 {
        let a = px[3] as u16;
        out.push((color.r as u16 * a / 255) as u8);
        out.push((color.g as u16 * a / 255) as u8);
        out.push((color.b as u16 * a / 255) as u8);
        out.push(px[3]);
    }
    out
}

/// Resolves a spec to an existing file: an explicit path (with `~`
/// expansion) when it contains `/` or ends in .svg/.png, else a
/// themed-name search.
fn resolve_icon_path(spec: &str, base_dir: Option<&Path>) -> Option<PathBuf> {
    let lower = spec.to_ascii_lowercase();
    let path_like = spec.contains('/') || lower.ends_with(".svg") || lower.ends_with(".png");
    if path_like {
        let expanded = crate::config::theme::expand_tilde(spec);
        let mut path = PathBuf::from(expanded);
        if path.is_relative()
            && let Some(base) = base_dir
        {
            path = base.join(path);
        }
        return path.is_file().then_some(path);
    }
    find_icon_file(spec)
}

/// Finds an icon file by themed name under the usual icon roots.
/// Prefers `-symbolic.svg`, then any `.svg`, then `.png` (fixed-size
/// dirs largest-first for downsampling quality). The `hicolor`
/// theme is searched first (its symbolic set is guaranteed), then
/// other installed themes alphabetically — deterministic but not
/// theme-aware; pass an explicit path in config for exact control.
fn find_icon_file(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains("..") {
        return None;
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        roots.push(PathBuf::from(xdg).join("icons"));
    }
    if let Ok(home) = std::env::var("HOME") {
        roots.push(PathBuf::from(&home).join(".local/share/icons"));
        roots.push(PathBuf::from(home).join(".icons"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for dir in data_dirs.split(':') {
        if !dir.is_empty() {
            roots.push(PathBuf::from(dir).join("icons"));
        }
    }

    const CONTEXTS: &[&str] = &[
        "scalable/status",
        "scalable/apps",
        "scalable/devices",
        "scalable/places",
        "scalable/actions",
        "scalable/emotes",
        "symbolic/status",
        "symbolic/apps",
        "symbolic/actions",
        "symbolic/places",
        "symbolic/devices",
        "symbolic/emotes",
        "status",
        "apps",
        "devices",
        "actions",
        "places",
        "emblems",
        "mimetypes",
        "categories",
        "app",
        "legacy",
    ];

    for root in &roots {
        let mut themes: Vec<PathBuf> = match std::fs::read_dir(root) {
            Ok(rd) => rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .take(128)
                .collect(),
            Err(_) => Vec::new(),
        };
        themes.sort();
        // hicolor's symbolic set is the portable baseline.
        themes.sort_by_key(|p| {
            if p.file_name().is_some_and(|n| n == "hicolor") {
                0
            } else {
                1
            }
        });
        for suffix in ["-symbolic.svg", ".svg"] {
            for theme in &themes {
                for ctx in CONTEXTS {
                    let p = theme.join(ctx).join(format!("{name}{suffix}"));
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
        // SVG under fixed-size dirs (Papirus layout:
        // `{size}x{size}/symbolic/places/{name}-symbolic.svg`).
        for suffix in ["-symbolic.svg", ".svg"] {
            for size in [24, 22, 16, 32, 48, 64, 128, 256, 512] {
                for theme in &themes {
                    for ctx in [
                        "symbolic/status",
                        "symbolic/apps",
                        "symbolic/places",
                        "symbolic/actions",
                        "symbolic/devices",
                        "symbolic/emotes",
                        "status",
                        "apps",
                        "devices",
                        "actions",
                        "places",
                        "emblems",
                    ] {
                        let p = theme
                            .join(format!("{size}x{size}"))
                            .join(ctx)
                            .join(format!("{name}{suffix}"));
                        if p.is_file() {
                            return Some(p);
                        }
                    }
                }
            }
        }
        for theme in &themes {
            for ctx in CONTEXTS {
                let p = theme.join(ctx).join(format!("{name}.png"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        // Fixed-size PNG dirs, largest first (resampled down later).
        for size in [512, 256, 128, 96, 64, 48, 32, 24, 22, 16] {
            for theme in &themes {
                for ctx in ["status", "apps", "devices", "actions", "places", "emblems"] {
                    let p = theme
                        .join(format!("{size}x{size}"))
                        .join(ctx)
                        .join(format!("{name}.png"));
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }
    // Flat pixmaps dir (no theme/context nesting).
    for base in ["/usr/share/pixmaps", "/usr/local/share/pixmaps"] {
        for suffix in ["-symbolic.svg", ".svg", ".png"] {
            let p = PathBuf::from(base).join(format!("{name}{suffix}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Loads one icon file as a cropped alpha mask fitted to
/// `pixel_size` on its longest side.
fn load_mask(path: &Path, pixel_size: u32) -> Option<IconMask> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let raw = if ext == "svg" {
        rasterize_svg(&bytes, pixel_size)?
    } else if ext == "png" {
        let (w, h, rgba) = crate::png::decode_rgba(&bytes, 1024)?;
        let alpha: Vec<u8> = rgba.iter().skip(3).step_by(4).copied().collect();
        resize_alpha(&alpha, w, h, pixel_size)?
    } else if bytes
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|b| *b == b'<')
    {
        rasterize_svg(&bytes, pixel_size)?
    } else {
        let (w, h, rgba) = crate::png::decode_rgba(&bytes, 1024)?;
        let alpha: Vec<u8> = rgba.iter().skip(3).step_by(4).copied().collect();
        resize_alpha(&alpha, w, h, pixel_size)?
    };
    crop_to_contents(raw)
}

/// Loads one icon file as a cropped, full-color image fitted to
/// `pixel_size` on its longest side.
fn load_image(path: &Path, pixel_size: u32) -> Option<IconImage> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if ext == "svg"
        || (ext != "png"
            && bytes
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| *b == b'<'))
    {
        return crate::svg::rasterize_svg_color(&bytes, pixel_size);
    }
    let (w, h, rgba) = crate::png::decode_rgba(&bytes, 1024)?;
    let tintable = rgba_is_tintable(&rgba);
    let premultiplied = premultiply(&rgba);
    let resized = resize_rgba(&premultiplied, w, h, pixel_size)?;
    crop_image(IconImage {
        tintable,
        ..resized
    })
}

/// Crops a mask to its non-transparent bounding box.
pub(crate) fn crop_to_contents(mask: IconMask) -> Option<IconMask> {
    let (w, h) = (mask.width as usize, mask.height as usize);
    let (mut min_x, mut min_y) = (w, h);
    let (mut max_x, mut max_y) = (0usize, 0usize);
    for y in 0..h {
        for x in 0..w {
            if mask.alpha[y * w + x] > 0 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x > max_x {
        return None;
    }
    let (cw, ch) = (max_x - min_x + 1, max_y - min_y + 1);
    let mut alpha = Vec::with_capacity(cw * ch);
    for y in min_y..=max_y {
        alpha.extend_from_slice(&mask.alpha[y * w + min_x..=y * w + max_x]);
    }
    Some(IconMask {
        width: cw as u32,
        height: ch as u32,
        alpha,
    })
}

/// Crops a color image to its non-transparent bounding box.
pub(crate) fn crop_image(image: IconImage) -> Option<IconImage> {
    let (w, h) = (image.width as usize, image.height as usize);
    let (mut min_x, mut min_y) = (w, h);
    let (mut max_x, mut max_y) = (0usize, 0usize);
    for y in 0..h {
        for x in 0..w {
            if image.rgba[(y * w + x) * 4 + 3] > 0 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x > max_x {
        return None;
    }
    let (cw, ch) = (max_x - min_x + 1, max_y - min_y + 1);
    let mut rgba = Vec::with_capacity(cw * ch * 4);
    for y in min_y..=max_y {
        let start = (y * w + min_x) * 4;
        rgba.extend_from_slice(&image.rgba[start..start + cw * 4]);
    }
    Some(IconImage {
        width: cw as u32,
        height: ch as u32,
        rgba,
        tintable: image.tintable,
    })
}

/// Straight RGBA to premultiplied RGBA (the thumbnail draw path
/// un-premultiplies when blending).
fn premultiply(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.as_chunks::<4>().0 {
        let a = px[3] as u16;
        if a == 255 {
            out.extend_from_slice(px);
        } else {
            out.push((px[0] as u16 * a / 255) as u8);
            out.push((px[1] as u16 * a / 255) as u8);
            out.push((px[2] as u16 * a / 255) as u8);
            out.push(px[3]);
        }
    }
    out
}

/// True when every visible pixel is achromatic (black/white/gray):
/// symbolic line art that should be tinted rather than drawn as-is.
/// Saturated pixels mean a real logo whose colors must survive.
fn rgba_is_tintable(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>().0.iter().all(|px| {
        px[3] <= 32 || {
            let max = px[0].max(px[1]).max(px[2]);
            let min = px[0].min(px[1]).min(px[2]);
            max - min <= 20
        }
    })
}

/// Bilinear resample of premultiplied RGBA so the longest side is
/// `target`, preserving aspect ratio.
fn resize_rgba(rgba: &[u8], w: u32, h: u32, target: u32) -> Option<IconImage> {
    if w == 0 || h == 0 || rgba.len() != (w * h * 4) as usize || target == 0 {
        return None;
    }
    let longest = w.max(h) as f32;
    let scale = target as f32 / longest;
    let (dw, dh) = (
        ((w as f32 * scale).round() as u32).max(1),
        ((h as f32 * scale).round() as u32).max(1),
    );
    if dw == w && dh == h {
        return Some(IconImage {
            width: w,
            height: h,
            rgba: rgba.to_vec(),
            tintable: false,
        });
    }
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    let at = |x: i64, y: i64, c: usize| -> f32 {
        let xi = x.clamp(0, w as i64 - 1) as usize;
        let yi = y.clamp(0, h as i64 - 1) as usize;
        rgba[(yi * w as usize + xi) * 4 + c] as f32
    };
    for dy in 0..dh {
        let sy = (dy as f32 + 0.5) * h as f32 / dh as f32 - 0.5;
        let y0 = sy.floor();
        let fy = sy - y0;
        for dx in 0..dw {
            let sx = (dx as f32 + 0.5) * w as f32 / dw as f32 - 0.5;
            let x0 = sx.floor();
            let fx = sx - x0;
            let (x0i, y0i) = (x0 as i64, y0 as i64);
            for c in 0..4 {
                let v = (1.0 - fx) * (1.0 - fy) * at(x0i, y0i, c)
                    + fx * (1.0 - fy) * at(x0i + 1, y0i, c)
                    + (1.0 - fx) * fy * at(x0i, y0i + 1, c)
                    + fx * fy * at(x0i + 1, y0i + 1, c);
                out[((dy * dw + dx) * 4) as usize + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    Some(IconImage {
        width: dw,
        height: dh,
        rgba: out,
        tintable: false,
    })
}

/// Resamples an alpha channel so its longest side is `target`
/// (bilinear), preserving aspect ratio.
fn resize_alpha(alpha: &[u8], w: u32, h: u32, target: u32) -> Option<IconMask> {
    if w == 0 || h == 0 || alpha.len() != (w * h) as usize || target == 0 {
        return None;
    }
    let longest = w.max(h) as f32;
    let scale = target as f32 / longest;
    let (dw, dh) = (
        ((w as f32 * scale).round() as u32).max(1),
        ((h as f32 * scale).round() as u32).max(1),
    );
    if dw == w && dh == h {
        return Some(IconMask {
            width: w,
            height: h,
            alpha: alpha.to_vec(),
        });
    }
    let mut out = vec![0u8; (dw * dh) as usize];
    let at =
        |x: u32, y: u32| alpha[y.min(h - 1) as usize * w as usize + x.min(w - 1) as usize] as f32;
    for dy in 0..dh {
        let sy = (dy as f32 + 0.5) * h as f32 / dh as f32 - 0.5;
        let y0 = sy.floor();
        let fy = sy - y0;
        for dx in 0..dw {
            let sx = (dx as f32 + 0.5) * w as f32 / dw as f32 - 0.5;
            let x0 = sx.floor();
            let fx = sx - x0;
            let (x0i, y0i) = (x0 as i64, y0 as i64);
            let v = (1.0 - fx) * (1.0 - fy) * at(x0i.max(0) as u32, y0i.max(0) as u32)
                + fx * (1.0 - fy) * at((x0i + 1).max(0) as u32, y0i.max(0) as u32)
                + (1.0 - fx) * fy * at(x0i.max(0) as u32, (y0i + 1).max(0) as u32)
                + fx * fy * at((x0i + 1).max(0) as u32, (y0i + 1).max(0) as u32);
            out[(dy * dw + dx) as usize] = v.round().clamp(0.0, 255.0) as u8;
        }
    }
    Some(IconMask {
        width: dw,
        height: dh,
        alpha: out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask_alpha(mask: &IconMask, x: u32, y: u32) -> u8 {
        mask.alpha[(y * mask.width + x) as usize]
    }

    #[test]
    fn rect_path_fills_interior_only() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 4H20V20H4Z"/></svg>"#;
        let mask = rasterize_svg(svg, 24).expect("mask");
        // Cropped to the 4..20 square.
        assert_eq!((mask.width, mask.height), (16, 16));
        assert_eq!(mask_alpha(&mask, 8, 8), 255);
        assert_eq!(mask_alpha(&mask, 0, 0), 255);
    }

    #[test]
    fn evenodd_punches_hole_nonzero_fills() {
        let d = "M2 2H22V22H2Z M9 9H15V15H9Z";
        let even = format!(r#"<svg viewBox="0 0 24 24"><path fill-rule="evenodd" d="{d}"/></svg>"#);
        let mask = rasterize_svg(even.as_bytes(), 24).unwrap();
        // Center of the inner square (12,12) is a hole.
        assert_eq!(mask_alpha(&mask, 10, 10), 0);
        assert_eq!(mask_alpha(&mask, 1, 1), 255);

        let nonzero = format!(r#"<svg viewBox="0 0 24 24"><path d="{d}"/></svg>"#);
        let mask = rasterize_svg(nonzero.as_bytes(), 24).unwrap();
        assert_eq!(mask_alpha(&mask, 10, 10), 255);
    }

    #[test]
    fn relative_commands_match_absolute() {
        let abs = rasterize_svg(
            br#"<svg viewBox="0 0 24 24"><path d="M4 4L20 4L20 20L4 20Z"/></svg>"#,
            24,
        )
        .unwrap();
        let rel = rasterize_svg(
            br#"<svg viewBox="0 0 24 24"><path d="m4 4h16v16h-16Z"/></svg>"#,
            24,
        )
        .unwrap();
        assert_eq!(abs.alpha, rel.alpha);
    }

    #[test]
    fn arc_semicircle_and_transform() {
        // Top semicircle: filled above y=12, empty below.
        let svg = br#"<svg viewBox="0 0 24 24"><path d="M2 12A10 10 0 0 1 22 12Z"/></svg>"#;
        let mask = rasterize_svg(svg, 24).unwrap();
        // Sweep=1 from the left point bulges UP: cropped height is
        // only the top half (y 2..12 -> 10px), never the bottom half.
        assert_eq!((mask.width, mask.height), (20, 10));
        assert!(mask_alpha(&mask, mask.width / 2, 4) > 200);

        let moved = rasterize_svg(
            br#"<svg viewBox="0 0 24 24"><path transform="translate(6,0)" d="M0 0H6V6H0Z"/></svg>"#,
            24,
        )
        .unwrap();
        assert_eq!((moved.width, moved.height), (6, 6));
    }

    #[test]
    fn circle_element_and_curve_fill() {
        let svg = br#"<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="8"/></svg>"#;
        let mask = rasterize_svg(svg, 24).unwrap();
        assert_eq!(mask_alpha(&mask, mask.width / 2, mask.height / 2), 255);
        // Bbox corner (user 4,4) lies outside the circle.
        assert_eq!(mask_alpha(&mask, 0, 0), 0);
    }

    #[test]
    fn cubic_curve_fills_center() {
        // A closed blob from cubics around the center.
        let svg = br#"<svg viewBox="0 0 24 24"><path d="M12 3C17 3 21 7 21 12C21 17 17 21 12 21C7 21 3 17 3 12C3 7 7 3 12 3Z"/></svg>"#;
        let mask = rasterize_svg(svg, 48).unwrap();
        assert_eq!(mask_alpha(&mask, mask.width / 2, mask.height / 2), 255);
        assert_eq!(mask_alpha(&mask, 0, 0), 0);
    }

    #[test]
    fn cache_returns_same_mask_and_respects_size() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("hyprrust-icon-test-{}.svg", std::process::id()));
        std::fs::write(
            &path,
            br#"<svg viewBox="0 0 24 24"><path d="M4 4H20V20H4Z"/></svg>"#,
        )
        .unwrap();
        let mut cache = IconCache::default();
        let a = cache.mask_for_path(&path, 24).expect("mask a");
        let b = cache.mask_for_path(&path, 24).expect("mask b");
        assert!(Rc::ptr_eq(&a, &b));
        let c = cache.mask_for_path(&path, 48).expect("mask c");
        assert!(!Rc::ptr_eq(&a, &c));
        assert_eq!((c.width, c.height), (32, 32));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tinted_image_premultiplies() {
        let image = IconImage {
            width: 2,
            height: 1,
            rgba: vec![255, 255, 255, 255, 128, 128, 128, 128],
            tintable: true,
        };
        let rgba = tinted_image(&image, crate::config::Color::new(200, 100, 50, 255));
        // Full coverage keeps the color; half coverage halves it
        // (premultiplied) with alpha preserved.
        assert_eq!(rgba, vec![200, 100, 50, 255, 100, 50, 25, 128]);
    }

    #[test]
    fn resize_alpha_preserves_aspect() {
        let alpha = vec![200u8; 100 * 50];
        let mask = resize_alpha(&alpha, 100, 50, 25).unwrap();
        assert_eq!((mask.width, mask.height), (25, 13));
        assert!(mask.alpha.iter().all(|v| *v == 200));
    }
}
