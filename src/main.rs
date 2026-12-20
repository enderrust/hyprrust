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
//! Flags: `-g WxH+X+Y` geometry (W=0 spans the width; X/Y are
//! top/left margins), `-F`/`-B` default colors, `-f` font size in
//! pixels, `-l` layer (background|bottom|top|overlay, default overlay).

use std::{
    error::Error,
    fs::File,
    io::{self},
    os::fd::{AsFd, AsRawFd, FromRawFd},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use swash::{
    FontRef,
    scale::{Render, ScaleContext, Source},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{wl_buffer, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/GoogleSansFlex-SemiBold.ttf");
const USAGE: &str =
    "usage: hyprrust [-g WxH+X+Y] [-F #rrggbb] [-B #rrggbb] [-f px] [-l layer] < lines";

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
        let v = u32::from_str_radix(hex, 16).ok()?;
        Some(match hex.len() {
            3 => {
                let mut d = [0u8; 3];
                for (i, slot) in d.iter_mut().enumerate() {
                    *slot = ((hex.as_bytes()[i] as char).to_digit(16)? * 17) as u8;
                }
                Color::new(d[0], d[1], d[2], 255)
            }
            6 => Color::new((v >> 16) as u8, (v >> 8) as u8, v as u8, 255),
            8 => Color::new((v >> 16) as u8, (v >> 8) as u8, v as u8, (v >> 24) as u8),
            _ => return None,
        })
    }
    fn bgra(self) -> [u8; 4] {
        [self.b, self.g, self.r, self.a]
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
    Some((width, height, offsets[0], offsets[1]))
}

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let take = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "-g" => {
                let v = take(&mut i)?;
                let (w, h, x, y) =
                    parse_geometry(&v).ok_or_else(|| format!("bad geometry {v:?}\n{USAGE}"))?;
                opts.width = w.min(8192);
                opts.height = h.clamp(1, 8192);
                opts.margin_top = y;
                opts.margin_left = x;
            }
            "-F" => {
                let v = take(&mut i)?;
                opts.fg = Color::parse(&v).ok_or_else(|| format!("bad -F color {v:?}"))?;
            }
            "-B" => {
                let v = take(&mut i)?;
                opts.bg = Color::parse(&v).ok_or_else(|| format!("bad -B color {v:?}"))?;
            }
            "-f" => {
                let v = take(&mut i)?;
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
                let v = take(&mut i)?;
                opts.layer = match v.as_str() {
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
                run.width = run_width(font, &run.text);
            }
        }
    }
}

/// Parses one stdin line into left/center/right runs (see module doc).
fn parse_line(line: &str, default_fg: Color) -> Segments {
    let mut out = Segments::default();
    let (mut fg, mut bg, mut seg) = (default_fg, None, 0usize); // 0 left, 1 center, 2 right
    let mut chars = line.chars().peekable();
    let push = |out: &mut Segments, seg: usize, ch: char, fg: Color, bg: Option<Color>| {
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
                for inner in chars.by_ref() {
                    if inner == '}' {
                        break;
                    }
                    code.push(inner);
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
    advances: std::collections::HashMap<u16, f32>,
}

impl Font {
    fn new(size: f32) -> Option<Font> {
        let font = FontRef::from_index(FONT_BYTES, 0)?;
        let gm = font.glyph_metrics(&[]);
        let upem = f32::from(gm.units_per_em().max(1));
        let raw = font.metrics(&[]);
        let (ascent, descent) = (raw.ascent * size / upem, raw.descent.abs() * size / upem);
        Some(Font {
            font,
            ctx: ScaleContext::new(),
            size,
            ascent,
            descent,
            cache: std::collections::HashMap::new(),
            cache_order: std::collections::VecDeque::new(),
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

    /// Rasterizes and caches one glyph, evicting the oldest entry at the
    /// cap instead of wiping the hot working set.
    fn render_glyph(&mut self, gid: u16) {
        let Font {
            font,
            ctx,
            size,
            cache,
            cache_order,
            ..
        } = self;
        let mut scaler = ctx.builder(*font).size(*size).hint(true).build();
        let Some(image) = Render::new(&[Source::Outline])
            .format(swash::zeno::Format::Alpha)
            .render(&mut scaler, gid)
        else {
            return;
        };
        if cache.len() >= 4096
            && let Some(old) = cache_order.pop_front()
        {
            cache.remove(&old);
        }
        cache_order.push_back(gid);
        cache.insert(
            gid,
            GlyphImg {
                left: image.placement.left,
                top: image.placement.top,
                width: image.placement.width,
                height: image.placement.height,
                data: image.data,
            },
        );
    }
}

fn blend(px: &mut [u8], fg: Color, cov: u8) {
    if cov == 0 || fg.a == 0 {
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
    px[3] = (sa + px[3] as u32 * inv / 255).min(255) as u8;
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(pixels: &mut [u8], bw: u32, bh: u32, x: i32, y: i32, w: u32, h: u32, c: Color) {
    // Clip once in i64 (no overflow for absurd widths), then touch only
    // the visible pixels.
    let x0 = (x as i64).clamp(0, bw as i64);
    let y0 = (y as i64).clamp(0, bh as i64);
    let x1 = (x as i64 + w as i64).clamp(0, bw as i64);
    let y1 = (y as i64 + h as i64).clamp(0, bh as i64);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let color = c.bgra();
    let stride = bw as usize * 4;
    for row in y0..y1 {
        let start = row as usize * stride + x0 as usize * 4;
        let end = row as usize * stride + x1 as usize * 4;
        pixels[start..end].as_chunks_mut::<4>().0.fill(color);
    }
}

fn run_width(font: &mut Font, text: &str) -> f32 {
    text.chars().map(|ch| font.advance(font.gid(ch))).sum()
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
) {
    if let Some(bg) = run.bg {
        fill_rect(pixels, bw, bh, x as i32, 0, run.width.ceil() as u32, bh, bg);
    }
    for ch in run.text.chars() {
        let gid = font.gid(ch);
        let adv = font.advance(gid);
        if let Some(img) = font.glyph(gid) {
            let gx = x as i32 + img.left;
            let gy = baseline - img.top;
            // Clip the glyph box once instead of testing every pixel.
            let x0 = i64::from(gx).max(0);
            let y0 = i64::from(gy).max(0);
            let x1 = (i64::from(gx) + i64::from(img.width)).min(i64::from(bw));
            let y1 = (i64::from(gy) + i64::from(img.height)).min(i64::from(bh));
            for py in y0..y1 {
                let src_row = (py - i64::from(gy)) as usize * img.width as usize;
                let dst_row = py as usize * bw as usize;
                for px in x0..x1 {
                    let cov = img.data[src_row + (px - i64::from(gx)) as usize];
                    let off = (dst_row + px as usize) * 4;
                    blend(&mut pixels[off..off + 4], run.fg, cov);
                }
            }
        }
        x += adv;
    }
}

fn draw_line(pixels: &mut [u8], bw: u32, bh: u32, font: &mut Font, opts: &Opts, seg: &Segments) {
    pixels.as_chunks_mut::<4>().0.fill(opts.bg.bgra());
    let baseline = ((bh as f32 - (font.ascent + font.descent)) / 2.0 + font.ascent) as i32;
    let center_w: f32 = seg.center.iter().map(|r| r.width).sum();
    let right_w: f32 = seg.right.iter().map(|r| r.width).sum();
    let mut draw_seg = |runs: &[Run], mut x: f32| {
        for run in runs {
            draw_run(pixels, bw, bh, font, baseline, x, run);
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
        qh: &QueueHandle<App>,
    ) -> Result<ShmBuffer, Box<dyn Error>> {
        let width = width.clamp(1, 8192);
        let height = height.clamp(1, 8192);
        let stride = width * 4;
        let size = (stride * height) as usize;
        let fd = unsafe { libc::memfd_create(c"hyprrust-shm".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(size as u64)?;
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
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().into());
        }
        let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
        let proxy = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            wl_shm::Format::Argb8888,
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
    fn bytes_mut(&mut self) -> &mut [u8] {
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
    width: u32,
    height: u32,
    segments: Segments,
    dirty: bool,
    running: bool,
    /// Whether `wl_shm` advertised ARGB8888 (checked before use).
    argb_supported: bool,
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
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_compositor" if state.compositor.is_none() => {
                state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
            }
            "wl_shm" if state.shm.is_none() => {
                state.shm = Some(registry.bind(name, 1, qh, ()));
            }
            "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                state.layer_shell = Some(registry.bind(name, version.min(1), qh, ()));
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
        if let wl_shm::Event::Format { format } = event
            && format == wayland_client::WEnum::Value(wl_shm::Format::Argb8888)
        {
            state.argb_supported = true;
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
                // Zero means "client chooses", not "close": fall back to
                // the requested/previous size.
                let width = if width == 0 {
                    state.width.max(state.opts.width).max(1)
                } else {
                    width
                };
                let height = if height == 0 {
                    state.height.max(state.opts.height).max(1)
                } else {
                    height
                };
                // Clamp once, consistently with ShmBuffer::create, so the
                // size check does not churn on every configure.
                let width = width.min(8192);
                let height = height.min(8192);
                state.width = width;
                state.height = height;
                state.configured = true;
                let needs = state
                    .buffer
                    .as_ref()
                    .is_none_or(|b| b.width != width || b.height != height);
                if needs {
                    let Some(shm) = state.shm.as_ref() else {
                        eprintln!("wl_shm went away");
                        state.running = false;
                        return;
                    };
                    if !state.argb_supported {
                        eprintln!("compositor does not advertise ARGB8888");
                        state.running = false;
                        return;
                    }
                    match ShmBuffer::create(shm, width, height, qh) {
                        Ok(buffer) => {
                            if let Some(old) = state.buffer.replace(buffer) {
                                // Still in flight? Keep it until its own
                                // Release arrives.
                                if state.released {
                                    drop(old);
                                } else {
                                    state.retired.push(old);
                                    // A compositor that never releases
                                    // must not grow us without bound.
                                    if state.retired.len() > 8 {
                                        state.retired.remove(0);
                                    }
                                }
                            }
                            state.released = true;
                            state.dirty = true;
                        }
                        Err(e) => {
                            eprintln!("buffer creation failed: {e}");
                            state.running = false;
                        }
                    }
                } else {
                    state.dirty = true;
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
        _: &QueueHandle<Self>,
    ) {
        if !matches!(event, wl_buffer::Event::Release) {
            return;
        }
        // Route by buffer identity: a late release for a retired buffer
        // must not mark the current one free.
        if state.buffer.as_ref().is_some_and(|b| b.proxy == *buffer) {
            state.released = true;
        } else if let Some(pos) = state.retired.iter().position(|b| b.proxy == *buffer) {
            state.retired.remove(pos);
        }
    }
}

wayland_client::delegate_noop!(App: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(App: ignore wl_region::WlRegion);
wayland_client::delegate_noop!(App: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(App: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn request_shutdown(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

fn is_transient_io(error: &(dyn Error + 'static)) -> bool {
    let mut current: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(err) = current {
        if let Some(io) = err.downcast_ref::<io::Error>() {
            return matches!(
                io.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            );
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

/// Installs the shutdown handlers with `sigaction` and *no* `SA_RESTART`, so
/// `poll` returns `EINTR` and the loop re-checks the flag instead of being
/// restarted. The handler only stores an atomic.
fn install_signal_handlers() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = request_shutdown as *const () as libc::sighandler_t;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGQUIT, libc::SIGHUP] {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Longest accepted line; anything longer is discarded until its newline.
const MAX_LINE: usize = 64 * 1024;

/// Appends a stdin chunk, parses only the last complete line (each line
/// replaces the bar, and the frame is drawn after the read), and enforces the
/// line cap. Linear in the chunk size: one scan, one drain.
fn feed_input(app: &mut App, buf: &mut Vec<u8>, discarding: &mut bool, chunk: &[u8]) {
    buf.extend_from_slice(chunk);
    if *discarding {
        if let Some(newline) = buf.iter().position(|b| *b == b'\n') {
            buf.drain(..=newline);
            *discarding = false;
        } else {
            buf.clear();
            return;
        }
    }
    if let Some(last) = buf.iter().rposition(|b| *b == b'\n') {
        let start = buf[..last]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        apply_line(app, &buf[start..last]);
        buf.drain(..=last);
    }
    if buf.len() > MAX_LINE {
        buf.clear();
        *discarding = true;
    }
}

/// Parses and measures one line; redraws only when the bar content changed.
fn apply_line(app: &mut App, line: &[u8]) {
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end_matches('\r');
    let mut segments = parse_line(text, app.opts.fg);
    segments.measure(&mut app.font);
    if segments != app.segments {
        app.segments = segments;
        app.dirty = true;
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_opts(&args) {
        Ok(opts) => opts,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    install_signal_handlers();
    let stdin_flags = set_stdin_nonblocking();
    let stdin_fd = if stdin_flags.is_some() { 0 } else { -1 };
    let font =
        Font::new(opts.size).ok_or_else(|| io::Error::other("bundled font failed to load"))?;

    // Retry in-process instead of exiting when the compositor socket
    // is absent (started before the session); log throttled.
    let mut waits = 0u32;
    let conn = loop {
        if SHUTDOWN.load(Ordering::Relaxed) {
            return Ok(());
        }
        match Connection::connect_to_env() {
            Ok(conn) => break conn,
            Err(error) => {
                waits += 1;
                if waits == 1 || waits.is_multiple_of(15) {
                    eprintln!("hyprrust: waiting for Wayland compositor: {error}");
                }
                std::thread::sleep(Duration::from_secs(2));
            }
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
        segments: Segments::default(),
        dirty: true,
        running: true,
        argb_supported: false,
        input_region: None,
        opts,
        font,
    };
    queue.roundtrip(&mut app)?;
    // Second round: the globals bound above advertise their capabilities
    // (wl_shm formats) in the next batch of events.
    queue.roundtrip(&mut app)?;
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
    if !app.argb_supported {
        return Err(io::Error::other("compositor does not advertise ARGB8888").into());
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
    layer.set_exclusive_zone(
        (i64::from(app.opts.height) + i64::from(app.opts.margin_top.max(0)))
            .clamp(0, i64::from(i32::MAX)) as i32,
    );
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    app.surface = Some(surface);
    app.layer = Some(layer);
    app.surface.as_ref().unwrap().commit();

    let mut input_buf: Vec<u8> = Vec::new();
    let mut discarding = false;
    let mut pending_flush;
    while app.running && !SHUTDOWN.load(Ordering::Relaxed) {
        match queue.dispatch_pending(&mut app) {
            Ok(_) => {}
            Err(e) if is_transient_io(&e) => {}
            Err(e) => return Err(e.into()),
        }
        if !app.running {
            break;
        }
        if app.dirty
            && app.released
            && app.configured
            && let Some(buffer) = app.buffer.as_mut()
        {
            let (bw, bh) = (buffer.width, buffer.height);
            draw_line(
                buffer.bytes_mut(),
                bw,
                bh,
                &mut app.font,
                &app.opts,
                &app.segments,
            );
            let surf = app.surface.as_ref().unwrap();
            surf.attach(Some(&buffer.proxy), 0, 0);
            if surf.version() >= 4 {
                surf.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
            } else {
                surf.damage(0, 0, buffer.width as i32, buffer.height as i32);
            }
            surf.commit();
            app.released = false;
            app.dirty = false;
        }
        match conn.flush() {
            Ok(()) => pending_flush = false,
            Err(e) if is_transient_io(&e) => pending_flush = true,
            Err(e) => return Err(e.into()),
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
                fd: stdin_fd,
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
            return Err(error.into());
        }
        // Handle readable data before HUP/ERR so the last events are not lost.
        if fds[0].revents & libc::POLLIN != 0 {
            match guard.read() {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if is_transient_io(&e) => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            drop(guard);
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
            && fds[0].revents & libc::POLLIN == 0
        {
            break;
        }
        if stdin_fd >= 0 && fds[1].revents & libc::POLLIN != 0 {
            // Drain to EAGAIN so a burst of lines becomes one repaint.
            loop {
                let mut chunk = [0u8; 4096];
                let n = unsafe {
                    libc::read(0, chunk.as_mut_ptr().cast::<libc::c_void>(), chunk.len())
                };
                if n > 0 {
                    feed_input(
                        &mut app,
                        &mut input_buf,
                        &mut discarding,
                        &chunk[..n as usize],
                    );
                } else if n == 0 {
                    // EOF: flush a trailing line that lacked its newline.
                    if !input_buf.is_empty() && !discarding {
                        apply_line(&mut app, &input_buf);
                    }
                    break;
                } else {
                    let e = io::Error::last_os_error();
                    match e.kind() {
                        io::ErrorKind::WouldBlock => break,
                        io::ErrorKind::Interrupted => continue,
                        _ => return Err(e.into()),
                    }
                }
            }
        }
        if stdin_fd >= 0
            && fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            && fds[1].revents & libc::POLLIN == 0
        {
            if !input_buf.is_empty() && !discarding {
                apply_line(&mut app, &input_buf);
            }
            break; // producer went away, exit like lemonbar
        }
    }
    if let Some(layer) = app.layer.take() {
        layer.destroy();
    }
    if let Some(surface) = app.surface.take() {
        surface.destroy();
    }
    let _ = conn.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_geometry_and_colors() {
        assert_eq!(parse_geometry("1920x32+0+0"), Some((1920, 32, 0, 0)));
        assert_eq!(parse_geometry("0x24+10+5"), Some((0, 24, 10, 5))); // (w, h, x, y)
        assert_eq!(parse_geometry("800x30"), Some((800, 30, 0, 0)));
        assert_eq!(parse_geometry("bogus"), None);
        let c = Color::parse("#f80").unwrap();
        assert_eq!(c, Color::new(255, 136, 0, 255));
        let c = Color::parse("#80ff8800").unwrap();
        assert_eq!(c.a, 0x80);
        assert_eq!(Color::parse("red"), None);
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
