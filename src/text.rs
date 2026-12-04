//! Text shaping, measurement, and rasterization on the bar's pixel slice.
//!
//! `cosmic-text` shapes a small bundled subset for Latin text. System fonts
//! are scanned only when a glyph outside that subset appears, so CJK and emoji
//! still render without paying for font discovery at startup. A `SwashCache`
//! keeps rasterized glyphs between frames; it is cleared periodically to bound
//! memory growth from changing window titles.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::Arc,
};

use cosmic_text::{
    Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight, fontdb,
};

use crate::{
    config::{FontConfig, TextStyle},
    draw::blend_pixel,
};

/// Bundled UI font, so every checkout renders the same thick, neutral text.
///
/// Subset to Latin, punctuation, and symbols at weight 600 and optical size 20
/// to keep it under 100 KB. Missing glyphs trigger a one-time system scan.
const FONT: &[u8] = include_bytes!("../assets/fonts/GoogleSansFlex-SemiBold.ttf");
/// Clear the glyph cache after this many draws.
///
/// shortcut: time-based bound, not an LRU; replace if profiling shows the
/// cache still grows too much within one window.
const CACHE_RESET_DRAWS: u64 = 4096;

/// Owns the font database and the raster cache for all bar surfaces.
pub struct TextRenderer {
    font_system: FontSystem,
    /// Family name resolved from configuration.
    family: String,
    /// Custom font bytes loaded directly, if any. Shared with the font
    /// database, so the file is held in memory once.
    custom: Option<Arc<Vec<u8>>>,
    /// True after system fonts were scanned for a missing glyph.
    system_fonts: bool,
    cache: SwashCache,
    draws: u64,
    /// Fitted strings keyed by a text hash, maximum width, size, and weight.
    /// The value keeps the source text so a hash collision cannot return the
    /// wrong label.
    fits: HashMap<(u64, u32, u32, u16), (String, String)>,
}

impl TextRenderer {
    /// Loads the configured font. A broken custom path falls back to bundled.
    pub fn new(font: &FontConfig) -> Self {
        let mut renderer = Self {
            font_system: FontSystem::new_with_locale_and_db(
                "en-US".to_string(),
                fontdb::Database::new(),
            ),
            family: String::new(),
            custom: None,
            system_fonts: false,
            cache: SwashCache::new(),
            draws: 0,
            fits: HashMap::new(),
        };
        renderer.set_font(font);
        renderer
    }

    /// Swaps the font without rebuilding an already scanned system database.
    pub fn set_font(&mut self, font: &FontConfig) {
        let custom = font
            .resolved_path()
            .and_then(|path| match std::fs::read(&path) {
                Ok(bytes) => Some(Arc::new(bytes)),
                Err(error) => {
                    eprintln!("Cannot read font file {}: {error}", path.display());
                    None
                }
            });

        if self.system_fonts {
            // Keep the system fallback after a font change; add only the new face.
            load_primary_font(self.font_system.db_mut(), custom.as_ref());
        } else {
            let mut db = fontdb::Database::new();
            load_primary_font(&mut db, custom.as_ref());
            self.font_system = FontSystem::new_with_locale_and_db("en-US".to_string(), db);
        }

        self.family = font.family.clone();
        self.custom = custom;
        self.cache = SwashCache::new();
        self.fits.clear();
    }

    fn attrs(&self, weight: u16) -> Attrs<'_> {
        Attrs::new()
            .family(Family::Name(&self.family))
            .weight(Weight(weight))
    }

    /// Returns the shaped width of one line in pixels.
    pub fn measure(&mut self, text: &str, style: TextStyle) -> u32 {
        self.ensure_fallback(text);

        let mut buffer = Buffer::new(
            &mut self.font_system,
            Metrics::new(style.size, style.line_height),
        );
        buffer.set_size(None, None);
        buffer.set_text(text, &self.attrs(style.weight), Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        buffer
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0, f32::max)
            .ceil() as u32
    }

    /// Keeps as much of `text` as fits in `max_width`, ending with an ellipsis.
    ///
    /// Returns the original text when it already fits. Per-character fits are
    /// fine here: labels are short and measured at most once per redraw.
    pub fn fit(&mut self, text: &str, max_width: u32, style: TextStyle) -> String {
        let key = (
            text_hash(text),
            max_width,
            style.size.to_bits(),
            style.weight,
        );
        if let Some((source, cached)) = self.fits.get(&key)
            && source == text
        {
            return cached.clone();
        }

        let fitted = if self.measure(text, style) <= max_width {
            text.to_string()
        } else {
            let mut chars: Vec<char> = text.chars().collect();
            let mut result = String::new();

            while !chars.is_empty() {
                chars.pop();
                let mut candidate: String = chars.iter().collect();
                candidate.push('…');

                if self.measure(&candidate, style) <= max_width {
                    result = candidate;
                    break;
                }
            }

            result
        };

        self.fits.insert(key, (text.to_string(), fitted.clone()));
        fitted
    }

    /// Draws one line at surface-local `(x, y)`.
    ///
    /// The callback writes one blended pixel at a time, matching the direct
    /// ARGB8888 renderer. Out-of-bounds pixels are clipped.
    pub fn draw(
        &mut self,
        pixels: &mut [u8],
        buffer_width: u32,
        buffer_height: u32,
        x: u32,
        y: u32,
        text: &str,
        style: TextStyle,
        color: crate::config::Color,
    ) {
        self.ensure_fallback(text);

        let mut buffer = Buffer::new(
            &mut self.font_system,
            Metrics::new(style.size, style.line_height),
        );
        buffer.set_size(None, None);
        buffer.set_text(text, &self.attrs(style.weight), Shaping::Advanced, None);

        let alpha = color.a as u32;
        buffer.draw(
            &mut self.font_system,
            &mut self.cache,
            Color::rgb(color.r, color.g, color.b),
            |glyph_x, glyph_y, width, height, pixel| {
                let (r, g, b, a) = pixel.as_rgba_tuple();
                let a = ((a as u32 * alpha + 127) / 255) as u8;

                for row in 0..height as i32 {
                    for column in 0..width as i32 {
                        blend_pixel(
                            pixels,
                            buffer_width,
                            buffer_height,
                            x as i32 + glyph_x + column,
                            y as i32 + glyph_y + row,
                            crate::config::Color::new(r, g, b, a),
                        );
                    }
                }
            },
        );

        self.draws += 1;
        if self.draws % CACHE_RESET_DRAWS == 0 {
            self.cache = SwashCache::new();
            self.fits.clear();
        }
    }

    /// Scans system fonts once, when text leaves the bundled subset.
    fn ensure_fallback(&mut self, text: &str) {
        if self.system_fonts || text.chars().all(bundled) {
            return;
        }

        let mut font_system = FontSystem::new();
        load_primary_font(font_system.db_mut(), self.custom.as_ref());
        self.font_system = font_system;
        self.system_fonts = true;
        self.cache = SwashCache::new();
        self.fits.clear();
    }
}

/// Registers the configured font, or the bundled one, without copying it.
///
/// The database keeps a reference to the bytes instead of an owned `Vec`, so
/// the bundled font stays in the binary's read-only data.
fn load_primary_font(db: &mut fontdb::Database, custom: Option<&Arc<Vec<u8>>>) {
    let source: Arc<dyn AsRef<[u8]> + Send + Sync> = match custom {
        Some(bytes) => bytes.clone(),
        None => Arc::new(FONT),
    };
    db.load_font_source(fontdb::Source::Binary(source));
}

/// Returns true when the bundled subset covers `character`.
fn bundled(character: char) -> bool {
    matches!(
        character as u32,
        0x20..=0x7E | 0xA0..=0x17F | 0x2000..=0x206F | 0x20A0..=0x20CF | 0x2100..=0x214F
            | 0x2190..=0x21FF
    )
}

/// Hashes a label for the fit cache without allocating a key string.
fn text_hash(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_covers_latin_and_rejects_cjk() {
        assert!(bundled('A'));
        assert!(bundled('é'));
        assert!(bundled('…'));
        assert!(!bundled('你'));
        assert!(!bundled('😀'));
    }
}
