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
    Connection, Dispatch, QueueHandle,
    protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface},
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
                opts.width = w;
                opts.height = h.max(1);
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
                if let Ok(size) = v.parse::<f32>()
                    && size.is_finite()
                    && size > 0.0
                {
                    opts.size = size;
                }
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
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Segments {
    left: Vec<Run>,
    center: Vec<Run>,
    right: Vec<Run>,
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

    fn glyph(&mut self, gid: u16, size: f32) -> Option<&GlyphImg> {
        if !self.cache.contains_key(&gid) {
            if self.cache.len() >= 4096 {
                self.cache.clear();
            }
            let mut scaler = self.ctx.builder(self.font).size(size).hint(true).build();
            let image = Render::new(&[Source::Outline])
                .format(swash::zeno::Format::Alpha)
                .render(&mut scaler, gid)?;
            self.cache.insert(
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
        self.cache.get(&gid)
    }
}

fn blend(px: &mut [u8], fg: Color, cov: u8) {
    if cov == 0 {
        return;
    }
    let sa = (cov as u32 * fg.a as u32 + 127) / 255;
    if sa == 0 {
        return;
    }
    let inv = 255 - sa;
    for i in 0..3 {
        let src = [fg.b, fg.g, fg.r][i] as u32;
        px[i] = ((src * sa + px[i] as u32 * inv + 127) / 255) as u8;
    }
    px[3] = (sa + px[3] as u32 * inv / 255).min(255) as u8;
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(pixels: &mut [u8], bw: u32, bh: u32, x: i32, y: i32, w: u32, h: u32, c: Color) {
    for row in y..y + h as i32 {
        if row < 0 || row >= bh as i32 {
            continue;
        }
        for col in x..x + w as i32 {
            if col < 0 || col >= bw as i32 {
                continue;
            }
            let off = ((row as u32 * bw + col as u32) * 4) as usize;
            pixels[off..off + 4].copy_from_slice(&c.bgra());
        }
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
    size: f32,
    baseline: i32,
    mut x: f32,
    run: &Run,
) {
    if let Some(bg) = run.bg {
        let w = run_width(font, &run.text);
        fill_rect(pixels, bw, bh, x as i32, 0, w.ceil() as u32, bh, bg);
    }
    for ch in run.text.chars() {
        let gid = font.gid(ch);
        let adv = font.advance(gid);
        if let Some(img) = font.glyph(gid, size) {
            let gx = x as i32 + img.left;
            let gy = baseline - img.top;
            for row in 0..img.height as i32 {
                for col in 0..img.width as i32 {
                    let px = gx + col;
                    let py = gy + row;
                    if px < 0 || py < 0 || px >= bw as i32 || py >= bh as i32 {
                        continue;
                    }
                    let cov = img.data[(row as u32 * img.width + col as u32) as usize];
                    let off = ((py as u32 * bw + px as u32) * 4) as usize;
                    blend(&mut pixels[off..off + 4], run.fg, cov);
                }
            }
        }
        x += adv;
    }
}

fn draw_line(pixels: &mut [u8], bw: u32, bh: u32, font: &mut Font, opts: &Opts, seg: &Segments) {
    for px in pixels.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&opts.bg.bgra());
    }
    let baseline = ((bh as f32 - (font.ascent + font.descent)) / 2.0 + font.ascent) as i32;
    let center_w = seg
        .center
        .iter()
        .map(|r| run_width(font, &r.text))
        .sum::<f32>();
    let right_w = seg
        .right
        .iter()
        .map(|r| run_width(font, &r.text))
        .sum::<f32>();
    let mut draw_seg = |runs: &[Run], mut x: f32| {
        for run in runs {
            draw_run(pixels, bw, bh, font, opts.size, baseline, x, run);
            x += run_width(font, &run.text);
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
    released: bool,
    configured: bool,
    width: u32,
    height: u32,
    segments: Segments,
    dirty: bool,
    running: bool,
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
        let _ = state;
        let _ = event;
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
                if width == 0 || height == 0 {
                    state.running = false;
                    return;
                }
                state.width = width;
                state.height = height;
                state.configured = true;
                let needs = state
                    .buffer
                    .as_ref()
                    .is_none_or(|b| b.width != width || b.height != height);
                if needs {
                    if let Some(old) = state.buffer.take() {
                        old.proxy.destroy();
                    }
                    match ShmBuffer::create(state.shm.as_ref().unwrap(), width, height, qh) {
                        Ok(buffer) => {
                            state.buffer = Some(buffer);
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
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.released = true;
        }
    }
}

wayland_client::delegate_noop!(App: ignore wl_compositor::WlCompositor);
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

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_opts(&args) {
        Ok(opts) => opts,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    unsafe {
        libc::signal(
            libc::SIGTERM,
            request_shutdown as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            request_shutdown as *const () as libc::sighandler_t,
        );
    }
    // Nonblocking stdin: lines arrive via poll alongside Wayland.
    unsafe {
        let flags = libc::fcntl(0, libc::F_GETFL);
        libc::fcntl(0, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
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
        released: false,
        configured: false,
        width: 0,
        height: 0,
        segments: Segments::default(),
        dirty: true,
        running: true,
        opts,
        font,
    };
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

    let surface = compositor.create_surface(&qh, ());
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
    layer.set_exclusive_zone(app.opts.height as i32 + app.opts.margin_top.max(0));
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    app.surface = Some(surface);
    app.layer = Some(layer);
    app.surface.as_ref().unwrap().commit();

    let mut input_buf: Vec<u8> = Vec::new();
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
            surf.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
            surf.commit();
            app.released = false;
            app.dirty = false;
        }
        match conn.flush() {
            Ok(()) => {}
            Err(e) if is_transient_io(&e) => {}
            Err(e) => return Err(e.into()),
        }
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
                fd: 0,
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
        if result == 0 {
            drop(guard);
            continue;
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            drop(guard);
            break;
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
        if fds[1].revents & libc::POLLIN != 0 {
            // Raw fd read (not io::stdin): its internal buffer could
            // hold bytes the poll fd no longer reports as ready.
            let mut chunk = [0u8; 4096];
            let n =
                unsafe { libc::read(0, chunk.as_mut_ptr().cast::<libc::c_void>(), chunk.len()) };
            if n == 0 {
                break; // EOF: producer went away, exit like lemonbar
            } else if n < 0 {
                let e = io::Error::last_os_error();
                if !matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    return Err(e.into());
                }
            } else {
                input_buf.extend_from_slice(&chunk[..n as usize]);
                while let Some(nl) = input_buf.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = input_buf.drain(..=nl).collect();
                    let text = String::from_utf8_lossy(&line[..line.len() - 1])
                        .trim_end_matches('\r')
                        .to_string();
                    app.segments = parse_line(&text, app.opts.fg);
                    app.dirty = true;
                }
            }
        }
        if fds[1].revents & (libc::POLLHUP | libc::POLLERR) != 0
            && fds[1].revents & libc::POLLIN == 0
        {
            break;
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
