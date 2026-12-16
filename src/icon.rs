//! Tintable raster icon masks (PNG alpha + a subset SVG rasterizer).
//!
//! Module icons may be a glyph (the historical path), a file path
//! (`icon = "/path/to/icon.svg"` or `~/...`), or a themed icon name
//! (`icon = "folder"`). Files resolve to a monochrome alpha mask
//! cached per (path, pixel size) and tinted by the existing icon
//! color at draw time — the same coverage-blend the glyph pipeline
//! uses, so recoloring and state-rule icon swaps are free.
//!
//! SVG support is a deliberate subset: `<path>` `d` attribute
//! (M/L/H/V/C/S/Q/T/A/Z, absolute and relative), `<rect>`
//! (unrounded), `<circle>`, `<ellipse>`, `viewBox`, per-element
//! `transform`, and `fill-rule`. Strokes, gradients, `<use>`, and
//! text are ignored (such icons fall back to PNG or glyph).
//! Rasterization runs at 4x supersampling, box-downsampled to
//! coverage — resolution-independent like glyphs.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
};

/// One cached icon: per-pixel alpha coverage, cropped to content.
pub(crate) struct IconMask {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) alpha: Vec<u8>,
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
}

impl IconCache {
    /// Resolves an icon spec (path or themed name) to a mask whose
    /// longest side is `pixel_size` device pixels.
    pub(crate) fn resolve(&mut self, spec: &str, pixel_size: u32) -> Option<Rc<IconMask>> {
        let key = (spec.to_string(), pixel_size);
        if let Some(hit) = self.by_spec.get(&key) {
            return hit.clone();
        }
        let mask = resolve_icon_path(spec).and_then(|path| self.mask_for_path(&path, pixel_size));
        if self.by_spec.len() >= 1024 {
            self.by_spec.clear();
        }
        self.by_spec.insert(key, mask.clone());
        mask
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

/// Converts a mask to premultiplied RGBA tinted with `color` (the
/// layout tray pixmaps use), for image-thumbnail draw paths.
pub(crate) fn tinted_rgba(mask: &IconMask, color: crate::config::Color) -> Vec<u8> {
    let mut out = Vec::with_capacity(mask.alpha.len() * 4);
    for &a in &mask.alpha {
        let a16 = a as u16;
        out.push((color.r as u16 * a16 / 255) as u8);
        out.push((color.g as u16 * a16 / 255) as u8);
        out.push((color.b as u16 * a16 / 255) as u8);
        out.push(a);
    }
    out
}

/// Resolves a spec to an existing file: an explicit path (with `~`
/// expansion) when it contains `/` or ends in .svg/.png, else a
/// themed-name search.
fn resolve_icon_path(spec: &str) -> Option<PathBuf> {
    let lower = spec.to_ascii_lowercase();
    let path_like = spec.contains('/') || lower.ends_with(".svg") || lower.ends_with(".png");
    if path_like {
        let expanded = crate::config::theme::expand_tilde(spec);
        let path = PathBuf::from(expanded);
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

/// Crops a mask to its non-transparent bounding box.
fn crop_to_contents(mask: IconMask) -> Option<IconMask> {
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

// ---------------------------------------------------------------------
// SVG subset rasterizer

type Pt = (f32, f32);

/// 2D affine transform: x' = a*x + c*y + e, y' = b*x + d*y + f.
#[derive(Clone, Copy)]
struct Affine {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl Affine {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn apply(&self, p: Pt) -> Pt {
        (
            self.a * p.0 + self.c * p.1 + self.e,
            self.b * p.0 + self.d * p.1 + self.f,
        )
    }

    /// `self ∘ other`: apply `other` first, then `self`.
    fn mul(&self, o: &Self) -> Self {
        Self {
            a: self.a * o.a + self.c * o.b,
            b: self.b * o.a + self.d * o.b,
            c: self.a * o.c + self.c * o.d,
            d: self.b * o.c + self.d * o.d,
            e: self.a * o.e + self.c * o.f + self.e,
            f: self.b * o.e + self.d * o.f + self.f,
        }
    }
}

fn parse_number_list(s: &str) -> Vec<f32> {
    let mut out = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        if chars[i] == '-' || chars[i] == '+' {
            i += 1;
        }
        while i < chars.len()
            && (chars[i].is_ascii_digit() || chars[i] == '.' || chars[i] == 'e' || chars[i] == 'E')
        {
            // Stop an exponent's 'e' being consumed without digits is
            // handled by float parsing failure below.
            if (chars[i] == 'e' || chars[i] == 'E')
                && i + 1 < chars.len()
                && !(chars[i + 1].is_ascii_digit() || chars[i + 1] == '-' || chars[i + 1] == '+')
            {
                break;
            }
            i += 1;
            if (chars[i - 1] == 'e' || chars[i - 1] == 'E')
                && i < chars.len()
                && (chars[i] == '-' || chars[i] == '+')
            {
                i += 1;
            }
        }
        if let Ok(v) = chars[start..i].iter().collect::<String>().parse::<f32>() {
            out.push(v);
        } else {
            break;
        }
    }
    out
}

/// Parses an SVG `transform` attribute (translate/scale/rotate/
/// matrix/skewX/skewY lists) into one affine. Unknown functions are
/// skipped.
fn parse_transform(s: &str) -> Affine {
    let mut result = Affine::IDENTITY;
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        while i < chars.len() && chars[i].is_ascii_alphabetic() {
            i += 1;
        }
        let name: String = chars[start..i].iter().collect();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '(' {
            break;
        }
        i += 1;
        let arg_start = i;
        while i < chars.len() && chars[i] != ')' {
            i += 1;
        }
        let args = parse_number_list(&chars[arg_start..i].iter().collect::<String>());
        if i < chars.len() {
            i += 1; // ')'
        }
        let m = match name.as_str() {
            "translate" => Affine {
                e: *args.first().unwrap_or(&0.0),
                f: *args.get(1).unwrap_or(&0.0),
                ..Affine::IDENTITY
            },
            "scale" => {
                let sx = *args.first().unwrap_or(&1.0);
                Affine {
                    a: sx,
                    d: *args.get(1).unwrap_or(&sx),
                    ..Affine::IDENTITY
                }
            }
            "rotate" => {
                let (angle, cx, cy) = (
                    args.first().copied().unwrap_or(0.0).to_radians(),
                    args.get(1).copied().unwrap_or(0.0),
                    args.get(2).copied().unwrap_or(0.0),
                );
                let (sin, cos) = angle.sin_cos();
                let rot = Affine {
                    a: cos,
                    b: sin,
                    c: -sin,
                    d: cos,
                    ..Affine::IDENTITY
                };
                let to_origin = Affine {
                    e: -cx,
                    f: -cy,
                    ..Affine::IDENTITY
                };
                let back = Affine {
                    e: cx,
                    f: cy,
                    ..Affine::IDENTITY
                };
                back.mul(&rot).mul(&to_origin)
            }
            "matrix" if args.len() >= 6 => Affine {
                a: args[0],
                b: args[1],
                c: args[2],
                d: args[3],
                e: args[4],
                f: args[5],
            },
            "skewX" => Affine {
                c: args.first().copied().unwrap_or(0.0).to_radians().tan(),
                ..Affine::IDENTITY
            },
            "skewY" => Affine {
                b: args.first().copied().unwrap_or(0.0).to_radians().tan(),
                ..Affine::IDENTITY
            },
            _ => Affine::IDENTITY,
        };
        result = result.mul(&m);
    }
    result
}

/// Attribute map for one tag: lowercased names to raw values.
fn parse_attrs(tag_inner: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let chars: Vec<char> = tag_inner.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == '/' || chars[i] == '>') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let name_start = i;
        while i < chars.len()
            && !chars[i].is_whitespace()
            && chars[i] != '='
            && chars[i] != '>'
            && chars[i] != '/'
        {
            i += 1;
        }
        let name: String = chars[name_start..i]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i < chars.len() && chars[i] == '=' {
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if i < chars.len() && (chars[i] == '"' || chars[i] == '\'') {
                let quote = chars[i];
                i += 1;
                let value_start = i;
                while i < chars.len() && chars[i] != quote {
                    i += 1;
                }
                let value: String = chars[value_start..i].iter().collect();
                if i < chars.len() {
                    i += 1;
                }
                attrs.insert(name, value);
            }
        }
    }
    attrs
}

fn dist(a: Pt, b: Pt) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

fn flatten_cubic(out: &mut Vec<Pt>, p0: Pt, p1: Pt, p2: Pt, p3: Pt, tol: f32, depth: u32) {
    // Flatness: control points' distance to the chord.
    let chord = dist(p0, p3).max(1e-6);
    let d1 = ((p1.0 - p0.0) * (p3.1 - p0.1) - (p1.1 - p0.1) * (p3.0 - p0.0)).abs() / chord;
    let d2 = ((p2.0 - p0.0) * (p3.1 - p0.1) - (p2.1 - p0.1) * (p3.0 - p0.0)).abs() / chord;
    if (d1.max(d2) < tol || depth >= 12) && dist(p0, p3) > 0.0 {
        out.push(p3);
        return;
    }
    if depth >= 12 {
        out.push(p3);
        return;
    }
    let mid = |a: Pt, b: Pt| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let m01 = mid(p0, p1);
    let m12 = mid(p1, p2);
    let m23 = mid(p2, p3);
    let m012 = mid(m01, m12);
    let m123 = mid(m12, m23);
    let m = mid(m012, m123);
    flatten_cubic(out, p0, m01, m012, m, tol, depth + 1);
    flatten_cubic(out, m, m123, m23, p3, tol, depth + 1);
}

fn flatten_quad(out: &mut Vec<Pt>, p0: Pt, p1: Pt, p2: Pt, tol: f32, depth: u32) {
    // Elevate to cubic and reuse the subdivision.
    let c1 = (p0.0 + 2.0 * p1.0 / 3.0, p0.1 + 2.0 * p1.1 / 3.0);
    let c2 = (p2.0 + 2.0 * p1.0 / 3.0, p2.1 + 2.0 * p1.1 / 3.0);
    flatten_cubic(out, p0, c1, c2, p2, tol, depth);
}

/// Elliptical arc endpoints -> sampled points (spec F.6.5),
/// excluding the start point, including the end point.
#[allow(clippy::too_many_arguments)]
fn flatten_arc(
    out: &mut Vec<Pt>,
    from: Pt,
    to: Pt,
    rx_in: f32,
    ry_in: f32,
    angle_deg: f32,
    large_arc: bool,
    sweep: bool,
) {
    let (mut rx, mut ry) = (rx_in.abs(), ry_in.abs());
    if rx == 0.0 || ry == 0.0 || dist(from, to) == 0.0 {
        out.push(to);
        return;
    }
    let phi = angle_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let dx = (from.0 - to.0) / 2.0;
    let dy = (from.1 - to.1) / 2.0;
    let x1p = cos_phi * dx + sin_phi * dy;
    let y1p = -sin_phi * dx + cos_phi * dy;
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = (rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p).max(0.0);
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let mut co = (num / den.max(1e-12)).sqrt();
    if large_arc == sweep {
        co = -co;
    }
    let cxp = co * rx * y1p / ry;
    let cyp = -co * ry * x1p / rx;
    let cx = cos_phi * cxp - sin_phi * cyp + (from.0 + to.0) / 2.0;
    let cy = sin_phi * cxp + cos_phi * cyp + (from.1 + to.1) / 2.0;
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| -> f32 {
        let dot = ((ux * vx + uy * vy) / (ux.hypot(uy) * vx.hypot(vy)).max(1e-12)).clamp(-1.0, 1.0);
        let mut a = dot.acos();
        if ux * vy - uy * vx < 0.0 {
            a = -a;
        }
        a
    };
    let theta1 = angle(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut dtheta = angle(
        (x1p - cxp) / rx,
        (y1p - cyp) / ry,
        (-x1p - cxp) / rx,
        (-y1p - cyp) / ry,
    );
    if !sweep && dtheta > 0.0 {
        dtheta -= 2.0 * std::f32::consts::PI;
    }
    if sweep && dtheta < 0.0 {
        dtheta += 2.0 * std::f32::consts::PI;
    }
    let segments = (dtheta.abs() / (std::f32::consts::PI / 8.0)).ceil() as usize;
    let segments = segments.clamp(1, 96);
    for i in 1..=segments {
        let t = theta1 + dtheta * i as f32 / segments as f32;
        let (ex, ey) = (rx * t.cos(), ry * t.sin());
        out.push((
            cos_phi * ex - sin_phi * ey + cx,
            sin_phi * ex + cos_phi * ey + cy,
        ));
    }
}

/// Tokenizer over path data.
struct PathTokens {
    chars: Vec<char>,
    pos: usize,
}

impl PathTokens {
    fn skip_separators(&mut self) {
        while self.pos < self.chars.len()
            && (self.chars[self.pos].is_whitespace() || self.chars[self.pos] == ',')
        {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<char> {
        self.skip_separators();
        self.chars.get(self.pos).copied()
    }

    fn next_command(&mut self) -> Option<char> {
        let c = self.peek()?;
        if c.is_ascii_alphabetic() {
            self.pos += 1;
            Some(c)
        } else {
            None
        }
    }

    fn number(&mut self) -> Option<f32> {
        self.skip_separators();
        let start = self.pos;
        if self.pos < self.chars.len()
            && (self.chars[self.pos] == '-' || self.chars[self.pos] == '+')
        {
            self.pos += 1;
        }
        let mut seen_digit = false;
        while self.pos < self.chars.len() && self.chars[self.pos].is_ascii_digit() {
            self.pos += 1;
            seen_digit = true;
        }
        if self.pos < self.chars.len() && self.chars[self.pos] == '.' {
            self.pos += 1;
            while self.pos < self.chars.len() && self.chars[self.pos].is_ascii_digit() {
                self.pos += 1;
                seen_digit = true;
            }
        }
        if !seen_digit {
            self.pos = start;
            return None;
        }
        if self.pos < self.chars.len()
            && (self.chars[self.pos] == 'e' || self.chars[self.pos] == 'E')
        {
            let save = self.pos;
            self.pos += 1;
            if self.pos < self.chars.len()
                && (self.chars[self.pos] == '-' || self.chars[self.pos] == '+')
            {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.pos < self.chars.len() && self.chars[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == exp_start {
                self.pos = save;
            }
        }
        self.chars[start..self.pos]
            .iter()
            .collect::<String>()
            .parse::<f32>()
            .ok()
    }

    fn flag(&mut self) -> Option<bool> {
        self.skip_separators();
        match self.chars.get(self.pos) {
            Some('0') => {
                self.pos += 1;
                Some(false)
            }
            Some('1') => {
                self.pos += 1;
                Some(true)
            }
            _ => None,
        }
    }
}

/// Flattens path data into closed-for-fill subpaths (points in user
/// space, before element/viewBox transforms).
fn flatten_path(d: &str, tol: f32) -> Vec<Vec<Pt>> {
    let mut tokens = PathTokens {
        chars: d.chars().collect(),
        pos: 0,
    };
    let mut subpaths: Vec<Vec<Pt>> = Vec::new();
    let mut current: Vec<Pt> = Vec::new();
    let mut cur: Pt = (0.0, 0.0);
    let mut start: Pt = (0.0, 0.0);
    let mut last_cubic_ctrl: Option<Pt> = None;
    let mut last_quad_ctrl: Option<Pt> = None;
    let mut cmd: Option<char> = None;

    let finish = |subpaths: &mut Vec<Vec<Pt>>, current: &mut Vec<Pt>| {
        if current.len() >= 2 {
            subpaths.push(std::mem::take(current));
        } else {
            current.clear();
        }
    };

    while let Some(c) = tokens.peek() {
        let command = if c.is_ascii_alphabetic() {
            tokens.next_command()
        } else {
            // Implicit repeat; moveto repeats become lineto.
            match cmd {
                Some('M') => Some('L'),
                Some('m') => Some('l'),
                other => other,
            }
        };
        let Some(command) = command else { break };
        cmd = Some(command);
        let rel = command.is_lowercase();
        let pt = |x: f32, y: f32, cur: Pt| {
            if rel { (cur.0 + x, cur.1 + y) } else { (x, y) }
        };
        match command.to_ascii_uppercase() {
            'M' => {
                let (Some(x), Some(y)) = (tokens.number(), tokens.number()) else {
                    break;
                };
                finish(&mut subpaths, &mut current);
                cur = pt(x, y, cur);
                start = cur;
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            'L' => {
                let (Some(x), Some(y)) = (tokens.number(), tokens.number()) else {
                    break;
                };
                cur = pt(x, y, cur);
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            'H' => {
                let Some(x) = tokens.number() else { break };
                cur = (pt(x, cur.1, cur).0, cur.1);
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            'V' => {
                let Some(y) = tokens.number() else { break };
                cur = (cur.0, pt(cur.0, y, cur).1);
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            'C' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x3), Some(y3)) = (
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                ) else {
                    break;
                };
                let (p1, p2, p3) = (pt(x1, y1, cur), pt(x2, y2, cur), pt(x3, y3, cur));
                flatten_cubic(&mut current, cur, p1, p2, p3, tol, 0);
                last_cubic_ctrl = Some(p2);
                last_quad_ctrl = None;
                cur = p3;
            }
            'S' => {
                let (Some(x2), Some(y2), Some(x3), Some(y3)) = (
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                ) else {
                    break;
                };
                let p1 = match last_cubic_ctrl {
                    Some(ctrl) => (2.0 * cur.0 - ctrl.0, 2.0 * cur.1 - ctrl.1),
                    None => cur,
                };
                let (p2, p3) = (pt(x2, y2, cur), pt(x3, y3, cur));
                flatten_cubic(&mut current, cur, p1, p2, p3, tol, 0);
                last_cubic_ctrl = Some(p2);
                last_quad_ctrl = None;
                cur = p3;
            }
            'Q' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                ) else {
                    break;
                };
                let (p1, p2) = (pt(x1, y1, cur), pt(x2, y2, cur));
                flatten_quad(&mut current, cur, p1, p2, tol, 0);
                last_quad_ctrl = Some(p1);
                last_cubic_ctrl = None;
                cur = p2;
            }
            'T' => {
                let (Some(x2), Some(y2)) = (tokens.number(), tokens.number()) else {
                    break;
                };
                let p1 = match last_quad_ctrl {
                    Some(ctrl) => (2.0 * cur.0 - ctrl.0, 2.0 * cur.1 - ctrl.1),
                    None => cur,
                };
                let p2 = pt(x2, y2, cur);
                flatten_quad(&mut current, cur, p1, p2, tol, 0);
                last_quad_ctrl = Some(p1);
                last_cubic_ctrl = None;
                cur = p2;
            }
            'A' => {
                let (Some(rx), Some(ry), Some(rot), Some(large), Some(sweep), Some(x), Some(y)) = (
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.flag(),
                    tokens.flag(),
                    tokens.number(),
                    tokens.number(),
                ) else {
                    break;
                };
                let to = pt(x, y, cur);
                flatten_arc(&mut current, cur, to, rx, ry, rot, large, sweep);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                cur = to;
            }
            'Z' => {
                if let Some(first) = current.first().copied()
                    && cur != first
                {
                    current.push(first);
                }
                cur = start;
                finish(&mut subpaths, &mut current);
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            _ => break,
        }
    }
    finish(&mut subpaths, &mut current);
    subpaths
}

/// One fillable shape in device (supersampled) coordinates.
struct Shape {
    polygons: Vec<Vec<Pt>>,
    evenodd: bool,
}

/// Rasterizes SVG bytes to a cropped alpha mask fitting
/// `pixel_size` on the longest side. Fill-only subset.
pub(crate) fn rasterize_svg(bytes: &[u8], pixel_size: u32) -> Option<IconMask> {
    if pixel_size == 0 || bytes.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    let (view_box, shapes_user) = parse_svg_shapes(&text)?;
    let (min_x, min_y, vb_w, vb_h) = view_box;
    if vb_w <= 0.0 || vb_h <= 0.0 {
        return None;
    }
    const SS: u32 = 4;
    let scale0 = pixel_size as f32 / vb_w.max(vb_h);
    let (out_w, out_h) = (
        ((vb_w * scale0).round() as u32).max(1),
        ((vb_h * scale0).round() as u32).max(1),
    );
    let to_device = |p: Pt| -> Pt {
        (
            (p.0 - min_x) * scale0 * SS as f32,
            (p.1 - min_y) * scale0 * SS as f32,
        )
    };
    let shapes: Vec<Shape> = shapes_user
        .into_iter()
        .map(|(polys, evenodd)| Shape {
            polygons: polys
                .into_iter()
                .map(|poly| poly.into_iter().map(to_device).collect())
                .collect(),
            evenodd,
        })
        .collect();

    let (sw, sh) = ((out_w * SS) as usize, (out_h * SS) as usize);
    let mut coverage = vec![0u32; sw * sh];
    for shape in &shapes {
        // All subpaths of a shape fill together: evenodd holes and
        // nonzero winding only make sense across the whole shape.
        let mut edges: Vec<(Pt, Pt)> = Vec::new();
        for poly in &shape.polygons {
            edges.extend(
                poly.iter()
                    .zip(poly.iter().skip(1).chain(poly.iter().take(1)))
                    .map(|(a, b)| (*a, *b)),
            );
        }
        fill_edges(&mut coverage, sw, sh, &edges, shape.evenodd);
    }
    let mut alpha = vec![0u8; (out_w * out_h) as usize];
    for y in 0..out_h as usize {
        for x in 0..out_w as usize {
            let mut sum = 0u32;
            for dy in 0..SS as usize {
                for dx in 0..SS as usize {
                    sum += coverage[(y * SS as usize + dy) * sw + x * SS as usize + dx];
                }
            }
            alpha[y * out_w as usize + x] = (sum * 255 / (SS * SS)).min(255) as u8;
        }
    }
    crop_to_contents(IconMask {
        width: out_w,
        height: out_h,
        alpha,
    })
}

/// Scanline-fills a shape's edges into the coverage grid (counts
/// clamp at downsample time, so overlapping shapes union).
fn fill_edges(
    coverage: &mut [u32],
    grid_w: usize,
    grid_h: usize,
    edges: &[(Pt, Pt)],
    evenodd: bool,
) {
    if edges.len() < 3 {
        return;
    }
    let mut crossings: Vec<(f32, i32)> = Vec::new();
    for row in 0..grid_h {
        crossings.clear();
        let yc = row as f32 + 0.5;
        for &(a, b) in edges {
            let (x0, y0) = a;
            let (x1, y1) = b;
            if (y0 <= yc && y1 > yc) || (y1 <= yc && y0 > yc) {
                let x = x0 + (yc - y0) * (x1 - x0) / (y1 - y0);
                crossings.push((x, if y1 > y0 { 1 } else { -1 }));
            }
        }
        if crossings.len() < 2 {
            continue;
        }
        crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let fill_span = |coverage: &mut [u32], xa: f32, xb: f32| {
            let start = ((xa - 0.5).ceil() as i32).max(0);
            let end = ((xb - 0.5).ceil() as i32).min(grid_w as i32);
            for px in start..end {
                coverage[row * grid_w + px as usize] += 1;
            }
        };
        if evenodd {
            for pair in crossings.chunks(2) {
                if pair.len() == 2 {
                    fill_span(coverage, pair[0].0, pair[1].0);
                }
            }
        } else {
            let mut winding = 0i32;
            for i in 0..crossings.len() {
                winding += crossings[i].1;
                if winding != 0 && i + 1 < crossings.len() {
                    fill_span(coverage, crossings[i].0, crossings[i + 1].0);
                }
            }
        }
    }
}

/// Parsed shapes: polygons per shape, plus its fill rule.
type SvgShapes = Vec<(Vec<Vec<Pt>>, bool)>;

/// Parses the SVG subset into (viewBox, polygons per shape).
/// Element transforms are baked into the points; viewBox mapping
/// happens in the caller.
fn parse_svg_shapes(text: &str) -> Option<((f32, f32, f32, f32), SvgShapes)> {
    // --- viewBox / root size ---
    let mut view_box: Option<(f32, f32, f32, f32)> = None;
    let mut shapes: SvgShapes = Vec::new();
    let mut tol_hint: f32 = 0.1;

    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '<' {
            i += 1;
            continue;
        }
        // Comments / declarations.
        if i + 1 < chars.len() && chars[i + 1] == '!' {
            // Skip to '>' (comments may contain '>' rarely; good enough
            // for icon files, and DOCTYPEs end at '>').
            while i < chars.len() && chars[i] != '>' {
                i += 1;
            }
            i += 1;
            continue;
        }
        if i + 1 < chars.len() && chars[i + 1] == '/' {
            // Closing tag: skip to '>'.
            while i < chars.len() && chars[i] != '>' {
                i += 1;
            }
            i += 1;
            continue;
        }
        // Opening tag: find '>' respecting quotes.
        let tag_start = i + 1;
        let mut j = tag_start;
        let mut quote: Option<char> = None;
        while j < chars.len() {
            match quote {
                Some(q) => {
                    if chars[j] == q {
                        quote = None;
                    }
                }
                None => {
                    if chars[j] == '"' || chars[j] == '\'' {
                        quote = Some(chars[j]);
                    } else if chars[j] == '>' {
                        break;
                    }
                }
            }
            j += 1;
        }
        if j >= chars.len() {
            break;
        }
        let inner: String = chars[tag_start..j].iter().collect();
        i = j + 1;
        let mut name_end = 0;
        let inner_chars: Vec<char> = inner.chars().collect();
        while name_end < inner_chars.len()
            && !inner_chars[name_end].is_whitespace()
            && inner_chars[name_end] != '/'
        {
            name_end += 1;
        }
        let tag: String = inner_chars[..name_end]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        let attrs = parse_attrs(&inner[name_end..]);

        if tag == "svg" && view_box.is_none() {
            if let Some(vb) = attrs.get("viewbox") {
                let nums = parse_number_list(vb);
                if nums.len() == 4 {
                    view_box = Some((nums[0], nums[1], nums[2], nums[3]));
                }
            }
            if view_box.is_none() {
                let w = attrs
                    .get("width")
                    .and_then(|v| parse_number_list(v).first().copied());
                let h = attrs
                    .get("height")
                    .and_then(|v| parse_number_list(v).first().copied());
                if let (Some(w), Some(h)) = (w, h)
                    && w > 0.0
                    && h > 0.0
                {
                    view_box = Some((0.0, 0.0, w, h));
                }
            }
            continue;
        }
        if !matches!(tag.as_str(), "path" | "rect" | "circle" | "ellipse") {
            continue;
        }
        let evenodd = attrs
            .get("fill-rule")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("evenodd"));
        let transform = attrs
            .get("transform")
            .map(|t| parse_transform(t))
            .unwrap_or(Affine::IDENTITY);
        let apply = |polys: Vec<Vec<Pt>>| -> Vec<Vec<Pt>> {
            polys
                .into_iter()
                .map(|poly| poly.into_iter().map(|p| transform.apply(p)).collect())
                .collect()
        };
        let polys: Vec<Vec<Pt>> = match tag.as_str() {
            "path" => {
                let Some(d) = attrs.get("d") else { continue };
                // Tolerance refined after viewBox known; 0.05 user
                // units is far finer than icon rendering needs.
                flatten_path(d, tol_hint)
            }
            "rect" => {
                let num = |k: &str, default: f32| {
                    attrs
                        .get(k)
                        .and_then(|v| parse_number_list(v).first().copied())
                        .unwrap_or(default)
                };
                let (x, y, w, h) = (
                    num("x", 0.0),
                    num("y", 0.0),
                    num("width", 0.0),
                    num("height", 0.0),
                );
                if w <= 0.0 || h <= 0.0 {
                    continue;
                }
                vec![vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)]]
            }
            "circle" | "ellipse" => {
                let num = |k: &str, default: f32| {
                    attrs
                        .get(k)
                        .and_then(|v| parse_number_list(v).first().copied())
                        .unwrap_or(default)
                };
                let (cx, cy) = (num("cx", 0.0), num("cy", 0.0));
                let (rx, ry) = if tag == "circle" {
                    let r = num("r", 0.0);
                    (r, r)
                } else {
                    (num("rx", 0.0), num("ry", 0.0))
                };
                if rx <= 0.0 || ry <= 0.0 {
                    continue;
                }
                let mut poly = Vec::new();
                let steps = 48;
                for k in 0..steps {
                    let t = 2.0 * std::f32::consts::PI * k as f32 / steps as f32;
                    poly.push((cx + rx * t.cos(), cy + ry * t.sin()));
                }
                vec![poly]
            }
            _ => continue,
        };
        if let Some((_, _, vb_w, vb_h)) = view_box {
            tol_hint = (vb_w.min(vb_h) / 256.0).max(0.01);
        }
        shapes.push((apply(polys), evenodd));
    }
    let view_box = view_box?;
    Some((view_box, shapes))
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
    fn tinted_rgba_premultiplies() {
        let mask = IconMask {
            width: 2,
            height: 1,
            alpha: vec![255, 128],
        };
        let rgba = tinted_rgba(&mask, crate::config::Color::new(200, 100, 50, 255));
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
