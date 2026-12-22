//! hyprrust (skeleton edition): a stdin-driven Wayland status bar.
//!
//! Lemonbar for Wayland. Read lines on stdin, draw them. No config
//! file, no D-Bus, no threads, no metrics, no popups: the producer
//! owns all state, this only renders. Wilful minimalism — the full
//! shell lives on the `shell` branch.
//!
//! Line protocol (lemonbar subset):
//!   `%l` / `%c` / `%r`  left / center / right segment
//!   `%{F#rrggbb}`       foreground color for following text (`%{F-}` = default)
//!   `%{B#rrggbb}`       background color behind following text (`%{B-}` = bar bg)
//!   `%%`                literal percent
//! Other `%{...}` forms are parsed and ignored. EOF on stdin exits.
//!
//! Flags: `-g WxH+X+Y` geometry (W=0 spans the width; X/Y are the
//! left/top margins), `-F`/`-B` default colors, `-f` font size in
//! pixels, `-l` layer (background|bottom|top|overlay, default overlay),
//! `-h`/`--help` usage.

use std::{
    error::Error,
    fs::File,
    io::{self},
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    time::Duration,
};

use swash::{
    FontRef,
    scale::{Render, ScaleContext, Source},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_registry, wl_shm,
        wl_shm_pool, wl_surface,
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/GoogleSansFlex-SemiBold.ttf");
const USAGE: &str =
    "usage: hyprrust [-g WxH+X+Y] [-F #rrggbb] [-B #rrggbb] [-f px] [-l layer] [-h] < lines";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Color {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl Color {
    const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
    fn parse(s: &str) -> Option<Color> {
        let hex = s.strip_prefix('#')?;
        // Reject "+fffff" (from_str_radix accepts a sign) and any
        // non-hex byte before looking at the length.
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let digit = |i: usize| (hex.as_bytes()[i] as char).to_digit(16).unwrap() as u8;
        Some(match hex.len() {
            3 => Color::new(digit(0) * 17, digit(1) * 17, digit(2) * 17, 255),
            6 | 8 => {
                let v = u32::from_str_radix(hex, 16).ok()?;
                Color::new(
                    (v >> 16) as u8,
                    (v >> 8) as u8,
                    v as u8,
                    if hex.len() == 8 { (v >> 24) as u8 } else { 255 },
                )
            }
            _ => return None,
        })
    }
    /// Bytes for `ARGB8888` (little-endian `B,G,R,A`), which the
    /// compositor expects **premultiplied**: scale the color by alpha.
    fn bgra(self) -> [u8; 4] {
        let a = self.a as u32;
        [
            (self.b as u32 * a / 255) as u8,
            (self.g as u32 * a / 255) as u8,
            (self.r as u32 * a / 255) as u8,
            self.a,
        ]
    }
}

#[derive(Clone, Debug)]
struct Opts {
    width: u32,
    height: u32,
    margin_top: i32,
    margin_left: i32,
    fg: Color,
    bg: Color,
    size: f32,
    layer: zwlr_layer_shell_v1::Layer,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            width: 0,
            height: 32,
            margin_top: 0,
            margin_left: 0,
            fg: Color::new(245, 245, 245, 255),
            bg: Color::new(17, 17, 17, 255),
            size: 16.0,
            layer: zwlr_layer_shell_v1::Layer::Overlay,
        }
    }
}

/// Parses lemonbar geometry `WxH+X+Y` (signs optional per offset).
fn parse_geometry(s: &str) -> Option<(u32, u32, i32, i32)> {
    let (w, rest) = s.split_once('x')?;
    let width: u32 = w.parse().ok()?;
    // Rest is H, then optionally signed X and Y offsets.
    let mut idx = rest.find(['+', '-']).unwrap_or(rest.len());
    let height: u32 = rest[..idx].parse().ok()?;
    let mut offsets = [0i32; 2];
    let mut n = 0;
    while idx < rest.len() && n < 2 {
        let next = rest[idx + 1..]
            .find(['+', '-'])
            .map(|i| idx + 1 + i)
            .unwrap_or(rest.len());
        offsets[n] = rest[idx..next].parse().ok()?;
        n += 1;
        idx = next;
    }
    // A third offset or trailing garbage is a typo, not a margin.
    if idx < rest.len() {
        return None;
    }
    Some((width, height, offsets[0], offsets[1]))
}

/// Borrows the value after a flag, advancing `i` (no allocation).
fn take_value<'a>(args: &'a [String], i: &mut usize, arg: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))
}

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-g" => {
                let v = take_value(args, &mut i, arg)?;
                let (w, h, x, y) =
                    parse_geometry(v).ok_or_else(|| format!("bad geometry {v:?}\n{USAGE}"))?;
                opts.width = w.min(8192);
                opts.height = h.clamp(1, 8192);
                opts.margin_top = y;
                opts.margin_left = x;
            }
            "-F" => {
                let v = take_value(args, &mut i, arg)?;
                opts.fg = Color::parse(v).ok_or_else(|| format!("bad -F color {v:?}"))?;
            }
            "-B" => {
                let v = take_value(args, &mut i, arg)?;
                opts.bg = Color::parse(v).ok_or_else(|| format!("bad -B color {v:?}"))?;
            }
            "-f" => {
                let v = take_value(args, &mut i, arg)?;
                let size: f32 = v
                    .parse()
                    .map_err(|_| format!("bad -f size {v:?}\n{USAGE}"))?;
                if !size.is_finite() || size <= 0.0 {
                    return Err(format!("bad -f size {v:?}\n{USAGE}"));
                }
                // Clamped: huge sizes overflow placement math and make the
                // rasterizer allocate enormous glyph bitmaps.
                opts.size = size.clamp(1.0, 512.0);
            }
            "-l" => {
                let v = take_value(args, &mut i, arg)?;
                opts.layer = match v {
                    "background" => zwlr_layer_shell_v1::Layer::Background,
                    "bottom" => zwlr_layer_shell_v1::Layer::Bottom,
                    "top" => zwlr_layer_shell_v1::Layer::Top,
                    "overlay" => zwlr_layer_shell_v1::Layer::Overlay,
                    _ => return Err(format!("unknown layer {v:?}\n{USAGE}")),
                };
            }
            "-h" | "--help" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
        i += 1;
    }
    Ok(opts)
}

#[derive(Clone, Debug, PartialEq)]
struct Run {
    text: String,
    fg: Color,
    bg: Option<Color>,
    /// Advance width in pixels, measured once when the line is parsed.
    width: f32,
    /// Shaped glyphs (id, advance) for this run, so drawing never repeats
    /// charmap or advance lookups.
    glyphs: Vec<(u16, f32)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Segments {
    left: Vec<Run>,
    center: Vec<Run>,
    right: Vec<Run>,
}

impl Segments {
    /// Measures every run once (called when a line changes, never per
    /// frame).
    fn measure(&mut self, font: &mut Font) {
        for runs in [&mut self.left, &mut self.center, &mut self.right] {
            for run in runs {
                run.glyphs.clear();
                run.width = 0.0;
                for ch in run.text.chars() {
                    let gid = font.gid(ch);
                    let advance = font.advance(gid);
                    run.glyphs.push((gid, advance));
                    run.width += advance;
                }
            }
        }
    }
}

/// Parses one stdin line into left/center/right runs (see module doc).
fn parse_line(line: &str, default_fg: Color) -> Segments {
    let mut out = Segments::default();
    let (mut fg, mut bg, mut seg) = (default_fg, None, 0usize); // 0 left, 1 center, 2 right
    let mut chars = line.chars();
    let push = |out: &mut Segments, seg: usize, ch: char, fg: Color, bg: Option<Color>| {
        // Untrusted producer text: never render control or
        // bidi/zero-width format characters.
        if ch.is_control()
            || matches!(ch as u32,
                0x200b..=0x200f | 0x202a..=0x202e | 0x2066..=0x2069 | 0xfeff)
        {
            return;
        }
        let runs = match seg {
            0 => &mut out.left,
            1 => &mut out.center,
            _ => &mut out.right,
        };
        match runs.last_mut() {
            Some(run) if run.fg == fg && run.bg == bg => run.text.push(ch),
            _ => runs.push(Run {
                text: ch.to_string(),
                fg,
                bg,
                width: 0.0,
                glyphs: Vec::new(),
            }),
        }
    };
    while let Some(c) = chars.next() {
        if c != '%' {
            push(&mut out, seg, c, fg, bg);
            continue;
        }
        match chars.next() {
            Some('%') => push(&mut out, seg, '%', fg, bg),
            Some('l') => seg = 0,
            Some('c') => seg = 1,
            Some('r') => seg = 2,
            Some('{') => {
                let mut code = String::new();
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '}' {
                        closed = true;
                        break;
                    }
                    code.push(inner);
                }
                if !closed {
                    // Unterminated escape: the text after it must not
                    // silently vanish.
                    push(&mut out, seg, '%', fg, bg);
                    push(&mut out, seg, '{', fg, bg);
                    for inner in code.chars() {
                        push(&mut out, seg, inner, fg, bg);
                    }
                    continue;
                }
                match code.as_str() {
                    "l" => seg = 0,
                    "c" => seg = 1,
                    "r" => seg = 2,
                    _ => {}
                }
                match code.strip_prefix(['F', 'B']) {
                    Some(rest) if code.starts_with('F') => {
                        fg = if rest == "-" {
                            default_fg
                        } else {
                            Color::parse(rest).unwrap_or(fg)
                        };
                    }
                    Some(rest) => {
                        bg = if rest == "-" {
                            None
                        } else {
                            Color::parse(rest).map(Some).unwrap_or(bg)
                        };
                    }
                    None => {}
                }
            }
            Some(other) => {
                push(&mut out, seg, '%', fg, bg);
                push(&mut out, seg, other, fg, bg);
            }
            None => push(&mut out, seg, '%', fg, bg),
        }
    }
    out
}

struct GlyphImg {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

struct Font {
    font: FontRef<'static>,
    ctx: ScaleContext,
    size: f32,
    ascent: f32,
    descent: f32,
    cache: std::collections::HashMap<u16, GlyphImg>,
    /// Insertion order for FIFO eviction (the cache never wipes wholesale).
    cache_order: std::collections::VecDeque<u16>,
    /// Total bytes of cached glyph bitmaps (the real memory bound).
    cache_bytes: usize,
    advances: std::collections::HashMap<u16, f32>,
}

impl Font {
    fn new(size: f32) -> Option<Font> {
        let font = FontRef::from_index(FONT_BYTES, 0)?;
        let raw = font.metrics(&[]);
        let upem = f32::from(raw.units_per_em.max(1));
        // Float abs: i16::MIN.abs() would panic.
        let (ascent, descent) = (raw.ascent * size / upem, raw.descent.abs() * size / upem);
        Some(Font {
            font,
            ctx: ScaleContext::new(),
            size,
            ascent,
            descent,
            cache: std::collections::HashMap::new(),
            cache_order: std::collections::VecDeque::new(),
            cache_bytes: 0,
            advances: std::collections::HashMap::new(),
        })
    }

    fn gid(&self, ch: char) -> u16 {
        self.font.charmap().map(ch)
    }

    fn advance(&mut self, gid: u16) -> f32 {
        if let Some(&adv) = self.advances.get(&gid) {
            return adv;
        }
        let adv = self
            .font
            .glyph_metrics(&[])
            .scale(self.size)
            .advance_width(gid);
        self.advances.insert(gid, adv);
        adv
    }

    fn glyph(&mut self, gid: u16) -> Option<&GlyphImg> {
        if !self.cache.contains_key(&gid) {
            self.render_glyph(gid);
        }
        self.cache.get(&gid)
    }

    /// Rasterizes and caches one glyph, evicting FIFO under an entry and a
    /// byte budget instead of wiping the hot working set.
    fn render_glyph(&mut self, gid: u16) {
        let Font {
            font,
            ctx,
            size,
            cache,
            cache_order,
            cache_bytes,
            ..
        } = self;
        let mut scaler = ctx.builder(*font).size(*size).hint(false).build();
        // Failures are memoized as empty bitmaps: a glyph that cannot be
        // rendered must not re-run the scaler every frame.
        let (left, top, width, height, data) = match Render::new(&[Source::Outline])
            .format(swash::zeno::Format::Alpha)
            .render(&mut scaler, gid)
        {
            Some(image) => (
                image.placement.left,
                image.placement.top,
                image.placement.width,
                image.placement.height,
                image.data,
            ),
            None => (0, 0, 0, 0, Vec::new()),
        };
        const MAX_GLYPH_BYTES: usize = 8 * 1024 * 1024;
        while cache.len() >= 4096 || *cache_bytes > MAX_GLYPH_BYTES {
            let Some(old) = cache_order.pop_front() else {
                break;
            };
            if let Some(glyph) = cache.remove(&old) {
                *cache_bytes = cache_bytes.saturating_sub(glyph.data.len());
            }
        }
        cache_order.push_back(gid);
        *cache_bytes += data.len();
        cache.insert(
            gid,
            GlyphImg {
                left,
                top,
                width,
                height,
                data,
            },
        );
    }
}

fn blend(px: &mut [u8; 4], fg: Color, cov: u8) {
    if cov == 0 || fg.a == 0 {
        return;
    }
    if cov == 255 && fg.a == 255 {
        *px = fg.bgra();
        return;
    }
    let sa = (cov as u32 * fg.a as u32 + 127) / 255;
    if sa == 0 {
        return;
    }
    let inv = 255 - sa;
    for (dst, src) in px.iter_mut().zip([fg.b, fg.g, fg.r]) {
        *dst = ((src as u32 * sa + *dst as u32 * inv + 127) / 255) as u8;
    }
    if px[3] != 255 {
        px[3] = (sa + px[3] as u32 * inv / 255).min(255) as u8;
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(pixels: &mut [u8], bw: u32, bh: u32, x: i32, y: i32, w: u32, h: u32, c: Color) {
    debug_assert!(pixels.len() >= bw as usize * bh as usize * 4);
    // Clip once in i64 (no overflow for absurd widths), then touch only
    // the visible pixels.
    let x0 = (x as i64).clamp(0, bw as i64);
    let y0 = (y as i64).clamp(0, bh as i64);
    let x1 = (x as i64 + w as i64).clamp(0, bw as i64);
    let y1 = (y as i64 + h as i64).clamp(0, bh as i64);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = bw as usize * 4;
    if c.a == 255 {
        let color = c.bgra();
        for row in y0..y1 {
            let start = row as usize * stride + x0 as usize * 4;
            let end = row as usize * stride + x1 as usize * 4;
            pixels[start..end].as_chunks_mut::<4>().0.fill(color);
        }
    } else {
        // Translucent fill: source-over, not replace.
        for row in y0..y1 {
            let start = row as usize * stride + x0 as usize * 4;
            let end = row as usize * stride + x1 as usize * 4;
            for px in pixels[start..end].as_chunks_mut::<4>().0 {
                blend(px, c, 255);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_run(
    pixels: &mut [u8],
    bw: u32,
    bh: u32,
    font: &mut Font,
    baseline: i32,
    mut x: f32,
    run: &Run,
    clip_from: u32,
) {
    debug_assert!(pixels.len() >= bw as usize * bh as usize * 4);
    let clip = clip_from as i32;
    if let Some(bg) = run.bg {
        // One rounding for both edges: no 1 px overlap into the next run,
        // and never paint left of the damaged region.
        let x0 = (x.round() as i32).max(clip);
        let x1 = (x + run.width).round() as i32;
        fill_rect(pixels, bw, bh, x0, 0, (x1 - x0).max(0) as u32, bh, bg);
    }
    for &(gid, advance) in &run.glyphs {
        // Everything past the right edge is off-screen: stop before
        // rasterizing the rest of the run.
        if x as i32 >= bw as i32 {
            break;
        }
        if let Some(img) = font.glyph(gid) {
            debug_assert_eq!(img.data.len(), img.width as usize * img.height as usize);
            let gx = x as i32 + img.left;
            let gy = baseline - img.top;
            // Clip the glyph box once instead of testing every pixel.
            let x0 = i64::from(gx).max(i64::from(clip)).max(0);
            let y0 = i64::from(gy).max(0);
            let x1 = (i64::from(gx) + i64::from(img.width)).min(i64::from(bw));
            let y1 = (i64::from(gy) + i64::from(img.height)).min(i64::from(bh));
            if x0 < x1 && y0 < y1 {
                let first = (x0 - i64::from(gx)) as usize;
                let span = (x1 - x0) as usize;
                for py in y0..y1 {
                    let src_row = (py - i64::from(gy)) as usize * img.width as usize;
                    let src = &img.data[src_row + first..src_row + first + span];
                    let dst_start = py as usize * bw as usize * 4 + x0 as usize * 4;
                    let dst = &mut pixels[dst_start..dst_start + span * 4];
                    for (coverage, pixel) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                        blend(pixel, run.fg, *coverage);
                    }
                }
            }
        }
        x += advance;
    }
}

fn draw_line(
    pixels: &mut [u8],
    bw: u32,
    bh: u32,
    font: &mut Font,
    opts: &Opts,
    seg: &Segments,
    damage_from: u32,
) {
    debug_assert_eq!(pixels.len(), bw as usize * bh as usize * 4);
    // Only the changed x-range is cleared: everything left of it is
    // identical to the previous frame.
    let from = damage_from.min(bw) as usize;
    let stride = bw as usize * 4;
    let background = opts.bg.bgra();
    for row in 0..bh as usize {
        let start = row * stride + from * 4;
        pixels[start..row * stride + bw as usize * 4]
            .as_chunks_mut::<4>()
            .0
            .fill(background);
    }
    let baseline = ((bh as f32 - (font.ascent + font.descent)) / 2.0 + font.ascent) as i32;
    let center_w: f32 = seg.center.iter().map(|r| r.width).sum();
    let right_w: f32 = seg.right.iter().map(|r| r.width).sum();
    let mut draw_seg = |runs: &[Run], mut x: f32| {
        for run in runs {
            // Skip runs entirely left of the damage: repainting them would
            // blend their antialiased edges a second time.
            if (x + run.width) > from as f32 {
                draw_run(pixels, bw, bh, font, baseline, x, run, from as u32);
            }
            x += run.width;
        }
    };
    draw_seg(&seg.left, 0.0);
    draw_seg(&seg.center, ((bw as f32 - center_w) / 2.0).max(0.0));
    draw_seg(&seg.right, (bw as f32 - right_w).max(0.0));
}

// --- SHM buffer (memfd, mmap, pool) ---

struct ShmBuffer {
    proxy: wl_buffer::WlBuffer,
    _file: File,
    ptr: *mut libc::c_void,
    len: usize,
    width: u32,
    height: u32,
}

impl ShmBuffer {
    fn create(
        shm: &wl_shm::WlShm,
        width: u32,
        height: u32,
        format: wl_shm::Format,
        qh: &QueueHandle<App>,
    ) -> Result<ShmBuffer, Box<dyn Error>> {
        let width = width.clamp(1, 8192);
        let height = height.clamp(1, 8192);
        let stride = width.checked_mul(4).ok_or("shm stride overflow")?;
        let size = usize::try_from(stride.checked_mul(height).ok_or("shm size overflow")?)
            .map_err(|_| "shm size overflow")?;
        let fd = unsafe {
            libc::memfd_create(
                c"hyprrust-shm".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(size as u64)?;
        // Seal the memfd so the shared mapping cannot be shrunk under the
        // compositor (which maps this same fd) and fault it with SIGBUS.
        if unsafe {
            libc::fcntl(
                fd,
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW,
            )
        } < 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let size_i32 = i32::try_from(size).map_err(|_| "shm pool too large")?;
        let pool = shm.create_pool(file.as_fd(), size_i32, qh, ());
        let proxy = pool.create_buffer(
            0,
            i32::try_from(width).map_err(|_| "shm width too large")?,
            i32::try_from(height).map_err(|_| "shm height too large")?,
            i32::try_from(stride).map_err(|_| "shm stride too large")?,
            format,
            qh,
            (),
        );
        pool.destroy();
        Ok(ShmBuffer {
            proxy,
            _file: file,
            ptr,
            len: size,
            width,
            height,
        })
    }
    /// Pixels for drawing.
    ///
    /// The caller must only mutate while the compositor has released the
    /// buffer (the event loop gates drawing on `released`), so the shared
    /// mapping is not being read concurrently.
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: ptr is a successful mmap of len bytes owned by self, and
        // &mut self gives exclusive access for this borrow. The
        // compositor-released precondition is documented above.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        // Safe to destroy here: the caller only drops a buffer after its
        // Release (or at shutdown, when the connection is going away).
        self.proxy.destroy();
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

// --- Wayland state ---

struct BarRole;

struct App {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    surface: Option<wl_surface::WlSurface>,
    layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    buffer: Option<ShmBuffer>,
    /// Buffers replaced on resize whose `wl_buffer::Release` has not
    /// arrived yet; destroyed only once the compositor is done with
    /// them.
    retired: Vec<ShmBuffer>,
    released: bool,
    configured: bool,
    /// Logical bar size from the last configure.
    width: u32,
    height: u32,
    /// Buffer scale (HiDPI): buffer pixels = logical size * scale.
    scale: i32,
    /// Scale requested by wl_surface.preferred_buffer_scale (0 = unset).
    preferred_scale: i32,
    /// Bound outputs: (registry name, proxy, scale).
    outputs: Vec<(u32, wl_output::WlOutput, i32)>,
    /// Outputs the bar surface is currently on.
    entered_outputs: Vec<u32>,
    /// A resize deferred because too many buffers are still in flight.
    pending_size: Option<(u32, u32)>,
    compositor_name: Option<u32>,
    shm_name: Option<u32>,
    layer_shell_name: Option<u32>,
    warned_zero_width: bool,
    /// Set by the sync callback of a bounded roundtrip.
    sync_done: bool,
    /// Left edge of the region that changed since the last commit.
    damage_from: u32,
    segments: Segments,
    /// Last stdin line applied, to skip re-parsing identical lines.
    last_line: Vec<u8>,
    dirty: bool,
    running: bool,
    /// Whether `wl_shm` advertised ARGB8888 (checked before use).
    argb_supported: bool,
    /// XRGB8888 fallback when only that format is advertised.
    xrgb_supported: bool,
    /// Empty input region: the bar handles no pointer input.
    input_region: Option<wl_region::WlRegion>,
    opts: Opts,
    font: Font,
}

impl Dispatch<wl_registry::WlRegistry, ()> for App {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let (name, interface, version) = match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => (name, interface, version),
            wl_registry::Event::GlobalRemove { name } => {
                if state.compositor_name == Some(name) {
                    state.compositor = None;
                }
                if state.shm_name == Some(name) {
                    state.shm = None;
                    state.argb_supported = false;
                }
                if state.layer_shell_name == Some(name) {
                    state.layer_shell = None;
                }
                if let Some((_, output, _)) = state.outputs.iter().find(|(id, _, _)| *id == name)
                    && output.version() >= 3
                {
                    output.release();
                }
                state.outputs.retain(|(id, _, _)| *id != name);
                state.entered_outputs.retain(|id| *id != name);
                update_scale(state, qh);
                if state.compositor.is_none() || state.shm.is_none() || state.layer_shell.is_none()
                {
                    eprintln!("hyprrust: a required Wayland global was removed");
                    state.running = false;
                }
                return;
            }
            _ => return,
        };
        match interface.as_str() {
            "wl_compositor" if state.compositor.is_none() => {
                state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                state.compositor_name = Some(name);
            }
            "wl_shm" if state.shm.is_none() => {
                state.shm = Some(registry.bind(name, 1, qh, ()));
                state.shm_name = Some(name);
            }
            "wl_output" => {
                let output: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
                state.outputs.retain(|(id, _, _)| *id != name);
                state.outputs.push((name, output, 1));
            }
            "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                state.layer_shell = Some(registry.bind(name, version.min(1), qh, ()));
                state.layer_shell_name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for App {
    fn event(
        state: &mut Self,
        _: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { format } = event {
            match format {
                wayland_client::WEnum::Value(wl_shm::Format::Argb8888) => {
                    state.argb_supported = true;
                }
                wayland_client::WEnum::Value(wl_shm::Format::Xrgb8888) => {
                    state.xrgb_supported = true;
                }
                _ => {}
            }
        }
    }
}

/// Creates a buffer of the given pixel size, retiring (not destroying) the
/// previous one until its own Release arrives.
fn allocate_buffer(state: &mut App, width: u32, height: u32, qh: &QueueHandle<App>) -> bool {
    let Some(shm) = state.shm.as_ref() else {
        eprintln!("wl_shm went away");
        state.running = false;
        return false;
    };
    // Prefer ARGB8888; XRGB8888 only drops the alpha channel.
    let format = if state.argb_supported {
        wl_shm::Format::Argb8888
    } else if state.xrgb_supported {
        wl_shm::Format::Xrgb8888
    } else {
        eprintln!("compositor advertises no usable shm format");
        state.running = false;
        return false;
    };
    match ShmBuffer::create(shm, width, height, format, qh) {
        Ok(buffer) => {
            if let Some(old) = state.buffer.replace(buffer) {
                if state.released {
                    drop(old);
                } else {
                    state.retired.push(old);
                }
            }
            state.released = true;
            state.dirty = true;
            state.damage_from = 0;
            state.pending_size = None;
            true
        }
        Err(error) => {
            eprintln!("buffer creation failed: {error}");
            state.running = false;
            false
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, BarRole> for App {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &BarRole,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if !state.running {
                    return;
                }
                // Logical size; zero means "client chooses".
                let width = if width == 0 {
                    if state.width != 0 {
                        state.width
                    } else {
                        state.opts.width
                    }
                } else {
                    width
                };
                let height = if height == 0 {
                    if state.height != 0 {
                        state.height
                    } else {
                        state.opts.height
                    }
                } else {
                    height
                };
                if width == 0 {
                    // Auto-width and nothing decided yet: wait for a real
                    // size instead of committing a 1 px bar.
                    if !state.warned_zero_width {
                        state.warned_zero_width = true;
                        eprintln!("hyprrust: waiting for a non-zero layer width");
                    }
                    return;
                }
                // One clamp for logical sizes, matching the 8192 pixel cap.
                let scale = state.scale.max(1) as u32;
                let width = width.min((8192 / scale).max(1));
                let height = height.min((8192 / scale).max(1));
                let resized = state.width != width || state.height != height;
                state.width = width;
                state.height = height;
                state.configured = true;
                // The reserved strip follows the height the compositor
                // actually gave us (corner anchors reserve nothing).
                if state.opts.width == 0 {
                    layer.set_exclusive_zone(
                        (i64::from(height) + i64::from(state.opts.margin_top.max(0)))
                            .clamp(0, i64::from(i32::MAX)) as i32,
                    );
                }
                if resized {
                    state.dirty = true;
                    state.damage_from = 0;
                }
                let (buffer_w, buffer_h) = (width * scale, height * scale);
                let needs = state
                    .buffer
                    .as_ref()
                    .is_none_or(|b| b.width != buffer_w || b.height != buffer_h);
                if needs {
                    if !state.released && state.retired.len() >= 2 {
                        // Never destroy an unreleased buffer: remember the
                        // size and retry after the next Release.
                        state.pending_size = Some((buffer_w, buffer_h));
                        return;
                    }
                    allocate_buffer(state, buffer_w, buffer_h, qh);
                } else {
                    // A satisfied configure supersedes any deferred resize.
                    state.pending_size = None;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.running = false,
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for App {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if !matches!(event, wl_buffer::Event::Release) {
            return;
        }
        // Route by buffer identity: a late release for a retired buffer
        // must not mark the current one free.
        if state.buffer.as_ref().is_some_and(|b| b.proxy == *buffer) {
            state.released = true;
        } else if let Some(pos) = state.retired.iter().position(|b| b.proxy == *buffer) {
            state.retired.swap_remove(pos);
        }
        if state.released
            && let Some((width, height)) = state.pending_size
        {
            // Only honour the deferred size if it still matches the latest
            // configure; a newer one may have superseded it.
            let scale = state.scale.max(1) as u32;
            let expected = (state.width * scale, state.height * scale);
            if (width, height) == expected {
                state.pending_size = None;
                if state
                    .buffer
                    .as_ref()
                    .is_none_or(|b| b.width != width || b.height != height)
                {
                    allocate_buffer(state, width, height, qh);
                    state.configured = true;
                }
            } else {
                state.pending_size = None;
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for App {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.sync_done = true;
        }
    }
}

wayland_client::delegate_noop!(App: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(App: ignore wl_region::WlRegion);
impl Dispatch<wl_output::WlOutput, u32> for App {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = event
            && let Some(entry) = state.outputs.iter_mut().find(|(id, _, _)| id == name)
        {
            entry.2 = factor.max(1);
            update_scale(state, qh);
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_surface::Event::Enter { output } => {
                if let Some((name, _, _)) = state
                    .outputs
                    .iter()
                    .find(|(_, proxy, _)| proxy.id() == output.id())
                    && !state.entered_outputs.contains(name)
                {
                    state.entered_outputs.push(*name);
                    update_scale(state, qh);
                }
            }
            wl_surface::Event::Leave { output } => {
                if let Some((name, _, _)) = state
                    .outputs
                    .iter()
                    .find(|(_, proxy, _)| proxy.id() == output.id())
                {
                    state.entered_outputs.retain(|id| id != name);
                    update_scale(state, qh);
                }
            }
            wl_surface::Event::PreferredBufferScale { factor } => {
                state.preferred_scale = factor;
                update_scale(state, qh);
            }
            _ => {}
        }
    }
}
wayland_client::delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(App: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
/// Signal that requested shutdown (0 = none), re-raised on exit.
static SHUTDOWN_SIGNAL: AtomicI32 = AtomicI32::new(0);
/// Write end of the signal wake pipe (`-1` when unavailable).
static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn request_shutdown(signal: libc::c_int) {
    SHUTDOWN_SIGNAL.store(signal, Ordering::Relaxed);
    SHUTDOWN.store(true, Ordering::Relaxed);
    let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; O_NONBLOCK means a full
        // pipe cannot block the handler (a wakeup is already pending).
        unsafe {
            libc::write(fd, [1u8].as_ptr().cast(), 1);
        }
    }
}

/// Read end of the signal wake pipe, kept open for the process lifetime.
struct SignalWake {
    read: OwnedFd,
    _write: OwnedFd,
}

fn is_transient_io(error: &(dyn Error + 'static)) -> bool {
    fn transient(io: &io::Error) -> bool {
        matches!(
            io.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        )
    }
    let mut current: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(err) = current {
        if let Some(io) = err.downcast_ref::<io::Error>() {
            return transient(io);
        }
        // WaylandError implements only the deprecated cause(), not
        // source(), so the generic chain walk stops at it: unwrap it here.
        if let Some(wayland_client::backend::WaylandError::Io(io)) =
            err.downcast_ref::<wayland_client::backend::WaylandError>()
        {
            return transient(io);
        }
        current = err.source();
    }
    false
}

/// Nonblocking stdin, with the old flags restored on exit: fd 0 shares its
/// open file description with the parent shell, so the flag must not leak.
struct StdinFlags(i32);

impl Drop for StdinFlags {
    fn drop(&mut self) {
        unsafe {
            libc::fcntl(0, libc::F_SETFL, self.0);
        }
    }
}

fn set_stdin_nonblocking() -> Option<StdinFlags> {
    let old = unsafe { libc::fcntl(0, libc::F_GETFL) };
    if old < 0 {
        return None;
    }
    if unsafe { libc::fcntl(0, libc::F_SETFL, old | libc::O_NONBLOCK) } < 0 {
        return None;
    }
    Some(StdinFlags(old))
}

/// Installs the shutdown handlers with `sigaction` and no `SA_RESTART`, plus a
/// self-pipe the handler writes to: the pipe fd is polled, so a signal landing
/// between the flag check and `poll` cannot be lost. The handler itself only
/// stores an atomic and does one async-signal-safe write.
fn install_signal_handlers() -> Option<SignalWake> {
    let mut fds = [0i32; 2];
    // SAFETY: fds is a valid two-element array; pipe2 fills both entries.
    let wake = if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } == 0
    {
        SIGNAL_WRITE_FD.store(fds[1], Ordering::Relaxed);
        Some(SignalWake {
            // SAFETY: fresh fds owned by this function, transferred once.
            read: unsafe { OwnedFd::from_raw_fd(fds[0]) },
            _write: unsafe { OwnedFd::from_raw_fd(fds[1]) },
        })
    } else {
        eprintln!(
            "hyprrust: cannot create signal wake pipe: {}",
            io::Error::last_os_error()
        );
        None
    };
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = request_shutdown as *const () as libc::sighandler_t;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGQUIT, libc::SIGHUP] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                eprintln!(
                    "hyprrust: cannot install handler for signal {signal}: {}",
                    io::Error::last_os_error()
                );
            }
        }
    }
    wake
}

/// Longest accepted line; anything longer is discarded until its newline.
const MAX_LINE: usize = 64 * 1024;

/// Appends a stdin chunk, parses only the last complete line (each line
/// replaces the bar, and the frame is drawn after the read), and enforces the
/// line cap. Linear in the chunk size: one scan, one drain.
fn feed_input(app: &mut App, buf: &mut Vec<u8>, discarding: &mut bool, chunk: &[u8]) {
    buf.extend_from_slice(chunk);
    if let Some(line) = split_last_line(buf, discarding) {
        apply_line(app, &line);
    }
}

/// Splits the last complete line out of `buf` (each line replaces the bar and
/// the frame is drawn afterwards, so earlier lines can never be shown),
/// enforcing the line cap. Linear: one backward scan, one drain.
fn split_last_line(buf: &mut Vec<u8>, discarding: &mut bool) -> Option<Vec<u8>> {
    if *discarding {
        if let Some(newline) = buf.iter().position(|b| *b == b'\n') {
            buf.drain(..=newline);
            *discarding = false;
        } else {
            buf.clear();
            return None;
        }
    }
    let line = if let Some(last) = buf.iter().rposition(|b| *b == b'\n') {
        let start = buf[..last]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        // Oversized complete lines are discarded, never parsed.
        let line = (last - start <= MAX_LINE).then(|| buf[start..last].to_vec());
        buf.drain(..=last);
        line
    } else {
        None
    };
    // An unterminated line that grew past the cap is dropped and the rest of
    // it resynchronized at the next newline.
    if buf.len() > MAX_LINE {
        buf.clear();
        *discarding = true;
    }
    line
}

/// Left edge from which the bar content changed. Runs are laid out left to
/// right, so everything after the first changed run can shift; the whole
/// containing segment is damaged to be safe.
fn damage_start(old: &Segments, new: &Segments, bw: u32) -> u32 {
    fn differs(a: &[Run], b: &[Run]) -> bool {
        a.len() != b.len()
            || a.iter().zip(b).any(|(x, y)| {
                x.text != y.text || x.fg != y.fg || x.bg != y.bg || x.width != y.width
            })
    }
    fn width(runs: &[Run]) -> f32 {
        runs.iter().map(|run| run.width).sum()
    }
    if differs(&old.left, &new.left) {
        return 0;
    }
    if differs(&old.center, &new.center) {
        let old_x = ((bw as f32 - width(&old.center)) / 2.0).max(0.0);
        let new_x = ((bw as f32 - width(&new.center)) / 2.0).max(0.0);
        return old_x.min(new_x) as u32;
    }
    if differs(&old.right, &new.right) {
        let old_x = (bw as f32 - width(&old.right)).max(0.0);
        let new_x = (bw as f32 - width(&new.right)).max(0.0);
        return old_x.min(new_x) as u32;
    }
    bw
}

/// Parses and measures one line; redraws only when the bar content changed.
fn apply_line(app: &mut App, line: &[u8]) {
    // Identical re-sends (clock, volume, polled producers) cost nothing:
    // no parse, no measurement, no allocation.
    if line == app.last_line {
        return;
    }
    app.last_line.clear();
    app.last_line.extend_from_slice(line);
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end_matches('\r');
    let mut segments = parse_line(text, app.opts.fg);
    segments.measure(&mut app.font);
    if segments != app.segments {
        let bw = app.buffer.as_ref().map_or(0, |buffer| buffer.width);
        let start = damage_start(&app.segments, &segments, bw);
        app.damage_from = app.damage_from.min(start);
        app.segments = segments;
        app.dirty = true;
    }
}

/// Sleeps in short slices so a shutdown signal is noticed promptly.
fn wait_before_retry() {
    for _ in 0..20 {
        if SHUTDOWN.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Pipes and sockets are the only stdin kinds put in nonblocking mode: a
/// terminal or regular file shares its open file description with the
/// parent shell, and a single read per poll event is already safe there.
fn stdin_is_stream() -> bool {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(0, &mut stat) } != 0 {
        return false;
    }
    matches!(stat.st_mode & libc::S_IFMT, libc::S_IFIFO | libc::S_IFSOCK)
}

/// Paints and commits the current line when a buffer is free. Also run once
/// after the loop so a final line read at EOF still reaches the screen.
fn draw_if_dirty(app: &mut App) {
    if !(app.dirty && app.released && app.configured) {
        return;
    }
    let Some(buffer) = app.buffer.as_mut() else {
        return;
    };
    let (bw, bh) = (buffer.width, buffer.height);
    let damage_from = app.damage_from.min(bw);
    draw_line(
        buffer.bytes_mut(),
        bw,
        bh,
        &mut app.font,
        &app.opts,
        &app.segments,
        damage_from,
    );
    let surf = app.surface.as_ref().unwrap();
    surf.attach(Some(&buffer.proxy), 0, 0);
    let damage_width = bw.saturating_sub(damage_from) as i32;
    if surf.version() >= 4 {
        surf.damage_buffer(damage_from as i32, 0, damage_width, bh as i32);
    } else {
        surf.damage(damage_from as i32, 0, damage_width, bh as i32);
    }
    surf.commit();
    app.released = false;
    app.dirty = false;
    app.damage_from = u32::MAX;
}

/// Applies an unterminated trailing line once, then it can be dropped.
fn flush_trailing(app: &mut App, buf: &[u8], discarding: bool) {
    if !buf.is_empty() && !discarding {
        apply_line(app, buf);
    }
}

/// Recomputes the buffer scale from the outputs the surface is on (or the
/// compositor's preferred scale) and re-renders at the new pixel density.
fn update_scale(app: &mut App, qh: &QueueHandle<App>) {
    let output_scale = app
        .entered_outputs
        .iter()
        .filter_map(|id| {
            app.outputs
                .iter()
                .find(|(name, _, _)| name == id)
                .map(|(_, _, scale)| *scale)
        })
        .max()
        .unwrap_or(1);
    let scale = if app.preferred_scale > 0 {
        app.preferred_scale
    } else {
        output_scale
    }
    .clamp(1, 8);
    if scale == app.scale {
        return;
    }
    // Only switch when the new font is available: buffer density and glyph
    // metrics must agree.
    let Some(font) = Font::new(app.opts.size * scale as f32) else {
        return;
    };
    app.scale = scale;
    app.font = font;
    // Cached widths came from the old font size: re-measure, and forget the
    // last line so an identical re-send is applied again.
    app.segments.measure(&mut app.font);
    app.last_line.clear();
    if let Some(surface) = app.surface.as_ref() {
        surface.set_buffer_scale(scale);
    }
    app.dirty = true;
    app.damage_from = 0;
    // The logical size did not change, so no new configure is needed:
    // allocate the buffer at the new density directly.
    if app.configured && app.width > 0 && app.height > 0 {
        let (width, height) = (app.width * scale as u32, app.height * scale as u32);
        if app
            .buffer
            .as_ref()
            .is_none_or(|b| b.width != width || b.height != height)
        {
            if app.released || app.retired.len() < 2 {
                allocate_buffer(app, width, height, qh);
            } else {
                app.pending_size = Some((width, height));
                app.configured = false;
            }
        }
    }
}

/// `EventQueue::roundtrip` with a deadline: a compositor that accepts the
/// connection but never answers cannot hang startup, and a shutdown signal
/// aborts it between polls.
fn bounded_roundtrip(
    conn: &Connection,
    queue: &mut wayland_client::EventQueue<App>,
    app: &mut App,
    signal_fd: i32,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let qh = queue.handle();
    app.sync_done = false;
    let _callback = conn.display().sync(&qh, ());
    conn.flush()?;
    let deadline = std::time::Instant::now() + timeout;
    while !app.sync_done {
        queue.dispatch_pending(app)?;
        if app.sync_done {
            break;
        }
        if SHUTDOWN.load(Ordering::Relaxed) {
            return Err(io::Error::other("shutdown requested").into());
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(io::Error::other("Wayland compositor did not answer").into());
        }
        let timeout_ms = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
        let Some(guard) = conn.prepare_read() else {
            continue;
        };
        let mut fds = [
            libc::pollfd {
                fd: conn.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: signal_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if result < 0 {
            let error = io::Error::last_os_error();
            drop(guard);
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if result == 0 {
            drop(guard);
            return Err(io::Error::other("Wayland compositor did not answer").into());
        }
        if fds[0].revents & libc::POLLIN != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(e) if is_transient_io(&e) => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            drop(guard);
        }
    }
    queue.dispatch_pending(app)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let result = run();
    // Re-raise a shutdown signal with its default disposition so the exit
    // status reflects how we were stopped (128+signal), not a plain 0.
    let signal = SHUTDOWN_SIGNAL.load(Ordering::Relaxed);
    if signal != 0 {
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
    result
}

fn run() -> Result<(), Box<dyn Error>> {
    // argv is OsString on purpose: a non-UTF-8 argument must be a usage
    // error, not a panic.
    let args: Vec<String> = match std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(args) => args,
        Err(_) => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    // Help is a success path (stdout, exit 0), unlike a usage error.
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let opts = match parse_opts(&args) {
        Ok(opts) => opts,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    let signal_wake = install_signal_handlers();
    // Nonblocking stdin only for pipes/sockets; a tty or regular file is
    // read once per poll event so its shared flags are left alone.
    let stdin_flags = if stdin_is_stream() {
        set_stdin_nonblocking()
    } else {
        None
    };
    let font =
        Font::new(opts.size).ok_or_else(|| io::Error::other("bundled font failed to load"))?;

    // Retry in-process instead of exiting when the compositor socket
    // is absent (started before the session); log throttled and wake
    // for shutdown between short sleeps.
    let mut waits = 0u32;
    let conn = loop {
        if SHUTDOWN.load(Ordering::Relaxed) {
            return Ok(());
        }
        match Connection::connect_to_env() {
            Ok(conn) => break conn,
            // Only "the session is not up yet" is worth retrying: a
            // missing library or a garbage WAYLAND_SOCKET is permanent.
            Err(error @ wayland_client::ConnectError::NoCompositor) => {
                waits = waits.saturating_add(1);
                if waits == 1 || waits.is_multiple_of(15) {
                    eprintln!("hyprrust: waiting for Wayland compositor: {error}");
                }
                wait_before_retry();
                if SHUTDOWN.load(Ordering::Relaxed) {
                    return Ok(());
                }
            }
            Err(error) => return Err(error.into()),
        }
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut app = App {
        compositor: None,
        shm: None,
        layer_shell: None,
        surface: None,
        layer: None,
        buffer: None,
        retired: Vec::new(),
        released: false,
        configured: false,
        width: 0,
        height: 0,
        scale: 1,
        preferred_scale: 0,
        outputs: Vec::new(),
        entered_outputs: Vec::new(),
        pending_size: None,
        compositor_name: None,
        shm_name: None,
        layer_shell_name: None,
        warned_zero_width: false,
        sync_done: false,
        damage_from: u32::MAX,
        segments: Segments::default(),
        last_line: Vec::new(),
        dirty: true,
        running: true,
        argb_supported: false,
        xrgb_supported: false,
        input_region: None,
        opts,
        font,
    };
    let signal_fd = signal_wake
        .as_ref()
        .map_or(-1, |wake| wake.read.as_raw_fd());
    let startup_timeout = Duration::from_secs(5);
    bounded_roundtrip(&conn, &mut queue, &mut app, signal_fd, startup_timeout)?;
    // Second round: the globals bound above advertise their capabilities
    // (wl_shm formats) in the next batch of events.
    bounded_roundtrip(&conn, &mut queue, &mut app, signal_fd, startup_timeout)?;
    let compositor = app
        .compositor
        .clone()
        .ok_or_else(|| io::Error::other("wl_compositor was not advertised"))?;
    let layer_shell = app
        .layer_shell
        .clone()
        .ok_or_else(|| io::Error::other("zwlr_layer_shell_v1 was not advertised"))?;
    if app.shm.is_none() {
        return Err(io::Error::other("wl_shm was not advertised").into());
    }
    if !app.argb_supported && !app.xrgb_supported {
        return Err(io::Error::other("compositor advertises neither ARGB8888 nor XRGB8888").into());
    }

    let surface = compositor.create_surface(&qh, ());
    // The bar handles no pointer input: an empty region keeps clicks out.
    let empty_region = compositor.create_region(&qh, ());
    surface.set_input_region(Some(&empty_region));
    app.input_region = Some(empty_region);
    let layer = layer_shell.get_layer_surface(
        &surface,
        None,
        app.opts.layer,
        "hyprrust".to_string(),
        &qh,
        BarRole,
    );
    let mut anchor = zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left;
    if app.opts.width == 0 {
        anchor |= zwlr_layer_surface_v1::Anchor::Right;
    }
    layer.set_anchor(anchor);
    layer.set_size(app.opts.width, app.opts.height);
    layer.set_margin(app.opts.margin_top, 0, 0, app.opts.margin_left);
    // A positive exclusive zone only counts when the surface is anchored to
    // one edge (or one edge plus both perpendicular ones); a corner anchor
    // is ignored by the compositor, so reserve nothing in fixed-width mode.
    layer.set_exclusive_zone(if app.opts.width == 0 {
        (i64::from(app.opts.height) + i64::from(app.opts.margin_top.max(0)))
            .clamp(0, i64::from(i32::MAX)) as i32
    } else {
        0
    });
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    app.surface = Some(surface);
    app.layer = Some(layer);
    app.surface.as_ref().unwrap().commit();

    let mut input_buf: Vec<u8> = Vec::new();
    let mut discarding = false;
    let mut pending_flush;
    let mut outcome: Result<(), Box<dyn Error>> = Ok(());
    'events: while app.running && !SHUTDOWN.load(Ordering::Relaxed) {
        match queue.dispatch_pending(&mut app) {
            Ok(_) => {}
            Err(e) if is_transient_io(&e) => {}
            Err(e) => {
                outcome = Err(e.into());
                break 'events;
            }
        }
        if !app.running {
            break;
        }
        draw_if_dirty(&mut app);
        match conn.flush() {
            Ok(()) => pending_flush = false,
            Err(e) if is_transient_io(&e) => pending_flush = true,
            Err(e) => {
                outcome = Err(e.into());
                break 'events;
            }
        }
        let Some(guard) = conn.prepare_read() else {
            continue;
        };
        let mut fds = [
            libc::pollfd {
                fd: conn.as_fd().as_raw_fd(),
                events: libc::POLLIN | if pending_flush { libc::POLLOUT } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: signal_wake
                    .as_ref()
                    .map_or(-1, |wake| wake.read.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if result < 0 {
            let error = io::Error::last_os_error();
            drop(guard);
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            outcome = Err(error.into());
            break 'events;
        }
        if fds[2].revents & libc::POLLIN != 0 {
            // Signal wake: the flag is already set; drain the pipe.
            let mut drain = [0u8; 64];
            while unsafe {
                libc::read(
                    fds[2].fd,
                    drain.as_mut_ptr().cast::<libc::c_void>(),
                    drain.len(),
                )
            } > 0
            {}
        }
        // Handle readable data before HUP/ERR so the last events are not lost.
        if fds[0].revents & libc::POLLIN != 0 {
            match guard.read() {
                Ok(0) => {
                    outcome = Err(io::Error::other("wayland connection closed").into());
                    break 'events;
                }
                Ok(_) => {}
                Err(e) if is_transient_io(&e) => {}
                Err(e) => {
                    outcome = Err(e.into());
                    break 'events;
                }
            }
        } else {
            drop(guard);
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
            && fds[0].revents & libc::POLLIN == 0
        {
            outcome = Err(io::Error::other("wayland connection closed").into());
            break 'events;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            // Drain with a budget so a fast producer cannot starve
            // Wayland dispatch; the fd stays readable for the next poll.
            let mut budget = 64 * 1024usize;
            let mut chunk = [0u8; 4096];
            let mut eof = false;
            while budget > 0 {
                let want = budget.min(chunk.len());
                let n = unsafe { libc::read(0, chunk.as_mut_ptr().cast::<libc::c_void>(), want) };
                if n > 0 {
                    let n = n as usize;
                    budget -= n;
                    feed_input(&mut app, &mut input_buf, &mut discarding, &chunk[..n]);
                    if stdin_flags.is_none() {
                        break; // blocking fd: one read per poll event
                    }
                } else if n == 0 {
                    eof = true;
                    break;
                } else {
                    let e = io::Error::last_os_error();
                    match e.kind() {
                        io::ErrorKind::WouldBlock => break,
                        io::ErrorKind::Interrupted => continue,
                        _ => {
                            outcome = Err(e.into());
                            break 'events;
                        }
                    }
                }
            }
            if eof {
                flush_trailing(&mut app, &input_buf, discarding);
                break 'events;
            }
        }
        if fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            && fds[1].revents & libc::POLLIN == 0
        {
            flush_trailing(&mut app, &input_buf, discarding);
            break 'events; // producer went away, exit like lemonbar
        }
    }
    // A line read in the final poll batch has not been painted yet.
    draw_if_dirty(&mut app);
    if let Some(layer) = app.layer.take() {
        layer.destroy();
    }
    if let Some(surface) = app.surface.take() {
        surface.destroy();
    }
    if let Some(region) = app.input_region.take() {
        region.destroy();
    }
    // Drop buffers before the final flush so their destroy requests are sent.
    app.buffer = None;
    app.retired.clear();
    let _ = conn.flush();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_alpha_is_premultiplied_in_bgra() {
        assert_eq!(Color::new(255, 0, 0, 128).bgra(), [0, 0, 128, 128]);
        assert_eq!(Color::new(255, 0, 0, 255).bgra(), [0, 0, 255, 255]);
    }

    #[test]
    fn line_splitting_caps_and_resyncs() {
        let mut buf = Vec::new();
        let mut discarding = false;
        assert_eq!(split_last_line(&mut buf, &mut discarding), None);
        buf.extend_from_slice(b"a\nb\n");
        assert_eq!(
            split_last_line(&mut buf, &mut discarding),
            Some(b"b".to_vec())
        );
        assert!(buf.is_empty());
        // A line split across chunks is kept until its newline.
        buf.extend_from_slice(b"par");
        assert_eq!(split_last_line(&mut buf, &mut discarding), None);
        buf.extend_from_slice(b"tial\n");
        assert_eq!(
            split_last_line(&mut buf, &mut discarding),
            Some(b"partial".to_vec())
        );
        // An oversized line is dropped and the next line is still delivered.
        buf.extend(std::iter::repeat_n(b'x', MAX_LINE + 10));
        assert_eq!(split_last_line(&mut buf, &mut discarding), None);
        assert!(discarding);
        buf.extend_from_slice(b"tail\n");
        assert_eq!(split_last_line(&mut buf, &mut discarding), None);
        assert!(!discarding);
        buf.extend_from_slice(b"ok\n");
        assert_eq!(
            split_last_line(&mut buf, &mut discarding),
            Some(b"ok".to_vec())
        );
    }

    #[test]
    fn escapes_keep_unterminated_text_and_brace_segments() {
        let fg = Color::new(255, 255, 255, 255);
        let seg = parse_line("%{c}MID%{F#ff0000", fg);
        // The unterminated escape is re-emitted literally, not swallowed
        // (same style, so it merges into one run).
        assert_eq!(seg.center[0].text, "MID%{F#ff0000");
    }

    #[test]
    fn parse_line_never_panics_on_truncation() {
        let fg = Color::new(255, 255, 255, 255);
        let line = "%lA%{F#ff0000}B%{B#00ff0080}C%{A:click}D%%%{c}E%r%{F#zz}%{";
        for end in 0..=line.len() {
            if line.is_char_boundary(end) {
                let _ = parse_line(&line[..end], fg);
            }
        }
    }

    #[test]
    fn control_and_bidi_chars_are_filtered() {
        let fg = Color::new(255, 255, 255, 255);
        let seg = parse_line("a\u{1b}\u{202e}b", fg);
        assert_eq!(seg.left[0].text, "ab");
    }

    #[test]
    fn parses_geometry_and_colors() {
        assert_eq!(parse_geometry("1920x32+0+0"), Some((1920, 32, 0, 0)));
        assert_eq!(parse_geometry("0x24+10+5"), Some((0, 24, 10, 5))); // (w, h, x, y)
        assert_eq!(parse_geometry("800x30"), Some((800, 30, 0, 0)));
        assert_eq!(parse_geometry("bogus"), None);
        assert_eq!(parse_geometry("800x30+1+2+3"), None);
        let c = Color::parse("#f80").unwrap();
        assert_eq!(c, Color::new(255, 136, 0, 255));
        let c = Color::parse("#80ff8800").unwrap();
        assert_eq!(c.a, 0x80);
        assert_eq!(Color::parse("red"), None);
        assert_eq!(Color::parse("#+fffff"), None);
    }

    #[test]
    fn fill_rect_clips_to_the_buffer() {
        let mut pixels = vec![0u8; 4 * 4 * 4];
        let red = Color::new(255, 0, 0, 255);
        // Huge, negative origin: only the visible part is touched and no
        // arithmetic overflows.
        fill_rect(&mut pixels, 4, 4, -100, -100, 1000, 1000, red);
        assert!(pixels.as_chunks::<4>().0.iter().all(|px| *px == red.bgra()));
        // Fully outside: nothing changes.
        let mut pixels = vec![0u8; 4 * 4 * 4];
        fill_rect(&mut pixels, 4, 4, 10, 10, 5, 5, red);
        assert!(pixels.iter().all(|b| *b == 0));
        // Partial: only the intersecting rows/columns.
        fill_rect(&mut pixels, 4, 4, 3, 3, 5, 5, red);
        let at = |x: usize, y: usize| &pixels[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4];
        assert_eq!(at(3, 3), &red.bgra());
        assert_eq!(at(2, 2), &[0, 0, 0, 0]);
    }

    #[test]
    fn transient_wayland_io_is_recognized() {
        // WaylandError only implements cause(), not source(): the helper
        // must unwrap it directly or a full socket buffer kills the bar.
        let wouldblock =
            wayland_client::backend::WaylandError::Io(io::Error::from(io::ErrorKind::WouldBlock));
        assert!(is_transient_io(&wouldblock));
        let fatal = wayland_client::backend::WaylandError::Io(io::Error::other("boom"));
        assert!(!is_transient_io(&fatal));
    }

    #[test]
    fn translucent_fill_composites_source_over() {
        let mut pixels = vec![0u8; 4];
        // Opaque blue bar background, then 50% red over it.
        fill_rect(&mut pixels, 1, 1, 0, 0, 1, 1, Color::new(0, 0, 255, 255));
        fill_rect(&mut pixels, 1, 1, 0, 0, 1, 1, Color::new(255, 0, 0, 128));
        // Premultiplied result: [B=127, G=0, R=128, A=255], not a replace.
        assert_eq!(pixels[1], 0);
        assert!(pixels[0].abs_diff(127) <= 1, "blue {:?}", pixels);
        assert!(pixels[2].abs_diff(128) <= 1, "red {:?}", pixels);
        assert_eq!(pixels[3], 255);
    }

    #[test]
    fn bad_font_size_is_an_error_and_huge_sizes_clamp() {
        assert!(parse_opts(&["-f".to_string(), "abc".to_string()]).is_err());
        assert!(parse_opts(&["-f".to_string(), "-3".to_string()]).is_err());
        let opts = parse_opts(&["-f".to_string(), "1e30".to_string()]).unwrap();
        assert_eq!(opts.size, 512.0);
    }

    #[test]
    fn parses_segments_colors_and_escapes() {
        let fg = Color::new(255, 255, 255, 255);
        let seg = parse_line("%lLEFT%{F#ff0000}RED%{F-}white%cMID%rRIGHT%%done", fg);
        assert_eq!(seg.left.len(), 3);
        assert_eq!(seg.left[0].text, "LEFT");
        assert_eq!(seg.left[1].text, "RED");
        assert_eq!(seg.left[1].fg, Color::new(255, 0, 0, 255));
        assert_eq!(seg.left[2].text, "white");
        assert_eq!(seg.left[2].fg, fg);
        assert_eq!(seg.center[0].text, "MID");
        assert_eq!(seg.right[0].text, "RIGHT%done");
        let seg = parse_line("%{B#00ff00}BG%{B-}plain%{A:ignored}tail", fg);
        assert_eq!(seg.left[0].bg, Some(Color::new(0, 255, 0, 255)));
        assert_eq!(seg.left[1].bg, None);
        assert_eq!(seg.left[1].text, "plaintail");
    }
}
