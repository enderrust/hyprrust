//! P4 probe: render the same test sheet with three text stacks.
//!
//! Usage: `p4-text-probe <bitmap|fontdue|cosmic>`. Writes
//! `/tmp/p4-<stack>.ppm` and prints init, cold render, warm render, and peak
//! RSS numbers. The image size and dark background match the bar.

use std::{
    fs,
    time::{Duration, Instant},
};

use cosmic_text::{Attrs, Buffer, Color, FontSystem, Metrics, Shaping, SwashCache};
use fontdue::{Font, FontSettings};

const WIDTH: u32 = 1000;
const FONT_SIZE: f32 = 14.0;
const LINE_HEIGHT: f32 = 22.0;
const PAD: u32 = 8;
const WARM_ITERATIONS: u32 = 100;

const LINES: &[&str] = &[
    "WS 3 HYPRRUST P3 20:31:02 BT ON N 2",
    "C43 R59 T54 S37 B86",
    "Grüße, naïve café — Ωμέγα",
    "日本語のテキスト",
    "e\u{0301} combining acute",
    "🔥 emoji fallback",
    "WWW iii 111 ill 0O",
];

fn main() {
    let stack = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "cosmic".to_string());
    let start = Instant::now();

    let (canvas, init, cold, warm, glyphs) = match stack.as_str() {
        "bitmap" => render_bitmap(),
        "fontdue" => render_fontdue(),
        "cosmic" => render_cosmic(),
        other => {
            eprintln!("unknown stack: {other}");
            std::process::exit(2);
        }
    };

    let total = start.elapsed();
    canvas.write_ppm(format!("/tmp/p4-{stack}.ppm"));
    println!(
        "stack={stack} init_ms={:.2} cold_ms={:.2} warm_ms={:.3} glyphs={} total_ms={:.2} peak_rss_kb={}",
        init.as_secs_f64() * 1000.0,
        cold.as_secs_f64() * 1000.0,
        warm.as_secs_f64() * 1000.0,
        glyphs,
        total.as_secs_f64() * 1000.0,
        peak_rss_kb(),
    );
}

fn sheet_height() -> u32 {
    LINES.len() as u32 * LINE_HEIGHT as u32 + PAD * 2
}

/// Current bar font: 5x7 glyphs scaled 2x with a fixed 12px advance.
fn render_bitmap() -> (Canvas, Duration, Duration, Duration, usize) {
    let init = Duration::ZERO;
    let mut canvas = Canvas::new(WIDTH, sheet_height());
    let cold_start = Instant::now();
    let glyphs = paint_bitmap(&mut canvas);
    let cold = cold_start.elapsed();

    let warm_start = Instant::now();
    for _ in 0..WARM_ITERATIONS {
        paint_bitmap(&mut canvas);
    }
    let warm = warm_start.elapsed() / WARM_ITERATIONS;

    (canvas, init, cold, warm, glyphs)
}

fn paint_bitmap(canvas: &mut Canvas) -> usize {
    canvas.clear();
    let mut count = 0;

    for (line_index, line) in LINES.iter().enumerate() {
        let y = PAD + line_index as u32 * LINE_HEIGHT as u32 + 2;

        for (column, character) in clean_bitmap_text(line).chars().enumerate() {
            count += 1;
            let origin_x = PAD + column as u32 * 12;
            let rows = bitmap_glyph(character);

            for (row_index, bits) in rows.iter().enumerate() {
                for column in 0..5 {
                    if bits & (1 << (4 - column)) != 0 {
                        canvas.fill_rect(
                            origin_x + column * 2,
                            y + row_index as u32 * 2,
                            2,
                            2,
                            (220, 225, 230),
                        );
                    }
                }
            }
        }
    }

    count
}

/// Mirrors the bar's `clean_label`: uppercase ASCII only, unsupported to space.
fn clean_bitmap_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            let character = character.to_ascii_uppercase();
            if character.is_ascii_alphanumeric() || " ._-:/+".contains(character) {
                character
            } else {
                ' '
            }
        })
        .collect()
}

fn render_fontdue() -> (Canvas, Duration, Duration, Duration, usize) {
    let init_start = Instant::now();
    let mut database = fontdb::Database::new();
    database.load_system_fonts();
    // fontdb defaults generic sans-serif to Arial, which is not installed.
    database.set_sans_serif_family("Noto Sans");
    let id = database
        .query(&fontdb::Query {
            families: &[fontdb::Family::SansSerif],
            ..fontdb::Query::default()
        })
        .expect("system sans-serif font");
    let data = database
        .with_face_data(id, |data, _| data.to_vec())
        .expect("font data");
    let font = Font::from_bytes(data, FontSettings::default()).expect("parse font");
    let line_metrics = font
        .horizontal_line_metrics(FONT_SIZE)
        .expect("line metrics");
    let init = init_start.elapsed();

    let mut canvas = Canvas::new(WIDTH, sheet_height());
    let cold_start = Instant::now();
    let glyphs = paint_fontdue(&mut canvas, &font, line_metrics.ascent);
    let cold = cold_start.elapsed();

    let warm_start = Instant::now();
    for _ in 0..WARM_ITERATIONS {
        paint_fontdue(&mut canvas, &font, line_metrics.ascent);
    }
    let warm = warm_start.elapsed() / WARM_ITERATIONS;

    (canvas, init, cold, warm, glyphs)
}

fn paint_fontdue(canvas: &mut Canvas, font: &Font, ascent: f32) -> usize {
    canvas.clear();
    let mut count = 0;

    for (line_index, line) in LINES.iter().enumerate() {
        let baseline = PAD as f32 + line_index as f32 * LINE_HEIGHT + ascent;
        let mut pen_x = PAD as f32;

        for character in line.chars() {
            count += 1;
            let (metrics, bitmap) = font.rasterize(character, FONT_SIZE);

            if metrics.width > 0 && metrics.height > 0 {
                let x = pen_x as i32 + metrics.xmin;
                let y = (baseline - metrics.height as f32 - metrics.ymin as f32) as i32;

                for row in 0..metrics.height {
                    for column in 0..metrics.width {
                        let coverage = bitmap[row * metrics.width + column];
                        canvas.blend(x + column as i32, y + row as i32, coverage);
                    }
                }
            }

            pen_x += metrics.advance_width;
        }
    }

    count
}

fn render_cosmic() -> (Canvas, Duration, Duration, Duration, usize) {
    let init_start = Instant::now();
    let mut font_system = FontSystem::new();
    let mut cache = SwashCache::new();
    let init = init_start.elapsed();

    let mut canvas = Canvas::new(WIDTH, sheet_height());
    let text = LINES.join("\n");
    let cold_start = Instant::now();
    let glyphs = paint_cosmic(&mut canvas, &mut font_system, &mut cache, &text);
    let cold = cold_start.elapsed();

    let warm_start = Instant::now();
    for _ in 0..WARM_ITERATIONS {
        paint_cosmic(&mut canvas, &mut font_system, &mut cache, &text);
    }
    let warm = warm_start.elapsed() / WARM_ITERATIONS;

    (canvas, init, cold, warm, glyphs)
}

fn paint_cosmic(
    canvas: &mut Canvas,
    font_system: &mut FontSystem,
    cache: &mut SwashCache,
    text: &str,
) -> usize {
    canvas.clear();

    let mut buffer = Buffer::new(font_system, Metrics::new(FONT_SIZE, LINE_HEIGHT));
    buffer.set_size(Some(WIDTH as f32), Some(sheet_height() as f32));
    buffer.set_text(text, &Attrs::new(), Shaping::Advanced, None);
    buffer.shape_until_scroll(font_system, false);

    let count: usize = buffer.layout_runs().map(|run| run.glyphs.len()).sum();
    buffer.draw(
        font_system,
        cache,
        Color::rgb(220, 225, 230),
        |x, y, width, height, color| {
            let (r, g, b, a) = color.as_rgba_tuple();

            for row in 0..height as i32 {
                for column in 0..width as i32 {
                    canvas.blend_rgba(x + column, y + row, r, g, b, a);
                }
            }
        },
    );

    count
}

/// Minimal ARGB8888-surface-compatible canvas (BGRA bytes on little endian).
struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; (width * height * 4) as usize],
        }
    }

    fn clear(&mut self) {
        for pixel in self.pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[37, 31, 27, 255]);
        }
    }

    fn fill_rect(&mut self, x: u32, y: u32, width: u32, height: u32, color: (u8, u8, u8)) {
        let (r, g, b) = color;
        for py in y..(y + height).min(self.height) {
            for px in x..(x + width).min(self.width) {
                let offset = ((py * self.width + px) * 4) as usize;
                self.pixels[offset..offset + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
    }

    /// Blends white coverage at `coverage` over the existing pixel.
    fn blend(&mut self, x: i32, y: i32, coverage: u8) {
        self.blend_rgba(x, y, 220, 225, 230, coverage);
    }

    fn blend_rgba(&mut self, x: i32, y: i32, r: u8, g: u8, b: u8, alpha: u8) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }

        let offset = ((y as u32 * self.width + x as u32) * 4) as usize;
        let a = alpha as u16;
        let inv = 255 - a;

        for (index, source) in [b, g, r].into_iter().enumerate() {
            let destination = self.pixels[offset + index] as u16;
            self.pixels[offset + index] = ((source as u16 * a + destination * inv) / 255) as u8;
        }
        self.pixels[offset + 3] = 255;
    }

    fn write_ppm(&self, path: impl AsRef<std::path::Path>) {
        let mut out = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
        out.reserve((self.width * self.height * 3) as usize);

        for pixel in self.pixels.chunks_exact(4) {
            out.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }

        fs::write(path, out).expect("write ppm");
    }
}

fn peak_rss_kb() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .and_then(|line| line.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

/// 5x7 bitmap glyphs copied from `src/main.rs` for a fair baseline.
fn bitmap_glyph(character: char) -> [u8; 7] {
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
        ' ' => [0; 7],
        _ => [0; 7],
    }
}
