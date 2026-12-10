//! Text shaping, measurement, and rasterization on the bar's pixel slice.
//!
//! `swash` shapes one run per font; `fontdb` finds the configured family and
//! fallback faces. System fonts are scanned only when a glyph outside the
//! bundled subset appears, so CJK and emoji still render without paying for
//! font discovery at startup. Rasterized glyphs and fitted labels are cached with entry caps (half the
//! cache is evicted at the cap) to bound memory from changing window titles.
//!
//! shortcut: no bidi reordering or complex-script itemization; add a shaping
//! library such as cosmic-text if Arabic/Indic shaping is needed.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::Arc,
};

use swash::{
    CacheKey, Charmap, FontRef,
    scale::{ScaleContext, Source, StrikeWith},
    shape::{Direction, ShapeContext},
    text::{Codepoint, Script},
};

use crate::{
    config::{FontConfig, TextStyle},
    paint::blend_pixel,
};

/// Bundled UI font, so every checkout renders the same thick, neutral text.
///
/// Subset to Latin, punctuation, and symbols at weight 600 and optical size 20
/// to keep it under 100 KB. Missing glyphs trigger a one-time system scan.
const FONT: &[u8] = include_bytes!("../assets/fonts/GoogleSansFlex-SemiBold.ttf");
/// Upper bound for cached raster images.
const MAX_GLYPHS: usize = 4096;
/// Byte ceiling for cached glyph bitmaps (count cap alone lets large
/// color glyphs dominate memory).
const MAX_GLYPH_BYTES: usize = 8 * 1024 * 1024;
/// Upper bound for fitted labels.
const MAX_FITS: usize = 512;

/// One font face kept alive by shared bytes.
#[derive(Clone)]
struct Face {
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    offset: u32,
    key: CacheKey,
}

impl Face {
    fn new(data: Arc<dyn AsRef<[u8]> + Send + Sync>, offset: u32) -> Option<Self> {
        let key = FontRef::from_offset(data.as_ref().as_ref(), offset)?.key;
        Some(Self { data, offset, key })
    }

    fn as_swash(&self) -> FontRef<'_> {
        FontRef {
            data: self.data.as_ref().as_ref(),
            offset: self.offset,
            key: self.key,
        }
    }
}

/// Cache key for a fitted string: text hash, maximum width, size, weight, and
/// optional family hash.
type FitKey = (u64, u32, u32, u16, Option<u64>);

/// Owns the font database and the raster cache for all bar surfaces.
pub struct TextRenderer {
    db: fontdb::Database,
    primary: Option<Face>,
    fallbacks: Arc<[Face]>,
    /// Family name resolved from configuration.
    family: String,
    /// Faces resolved by family name, for per-module overrides.
    named: HashMap<String, Option<Face>>,
    /// Per-face char coverage, so shaping a char does not rebuild the font's
    /// charmap from its tables on every frame.
    coverage: HashMap<(CacheKey, char), bool>,
    shape: ShapeContext,
    scale: ScaleContext,
    glyphs: HashMap<(CacheKey, u32, u16), swash::scale::image::Image>,
    glyph_bytes: usize,
    /// Last shaped line, reused by `measure` and `draw` in the same frame.
    layout: Option<(u64, u32, u16, Option<u64>, Layout)>,
    /// Fitted strings keyed by a text hash, maximum width, size, and weight.
    /// The value keeps the source text so a hash collision cannot return the
    /// wrong label.
    fits: HashMap<FitKey, (String, String)>,
}

impl TextRenderer {
    /// Loads the configured font. A broken custom path falls back to bundled.
    pub fn new(font: &FontConfig) -> Self {
        let mut renderer = Self {
            db: fontdb::Database::new(),
            primary: None,
            fallbacks: Arc::<[Face]>::from(Vec::new()),
            family: String::new(),
            named: HashMap::new(),
            coverage: HashMap::new(),
            shape: ShapeContext::new(),
            scale: ScaleContext::new(),
            glyphs: HashMap::new(),
            glyph_bytes: 0,
            layout: None,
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
                Ok(bytes) => Some(Arc::new(bytes) as Arc<dyn AsRef<[u8]> + Send + Sync>),
                Err(error) => {
                    eprintln!("Cannot read font file {}: {error}", path.display());
                    None
                }
            });

        self.db = fontdb::Database::new();
        load_primary_font(&mut self.db, custom.as_ref());
        self.family = font.family.clone();
        self.primary = self.resolve_primary();
        if self.fallbacks.is_empty() {
            self.fallbacks = self.load_fallbacks().into();
        }
        self.glyphs.clear();
        self.glyph_bytes = 0;
        self.fits.clear();
        self.named.clear();
        self.coverage.clear();
        self.layout = None;
    }

    /// Returns the shaped width of one line in pixels.
    pub fn measure(&mut self, text: &str, style: TextStyle, family: Option<&str>) -> u32 {
        self.ensure_fallback(text);
        self.ensure_layout(text, style, family);
        self.layout.as_ref().unwrap().4.width as u32
    }

    /// Keeps as much of `text` as fits in `max_width`, ending with an ellipsis.
    ///
    /// Returns the original text when it already fits. Per-character fits are
    /// fine here: labels are short and measured at most once per redraw.
    pub fn fit(
        &mut self,
        text: &str,
        max_width: u32,
        style: TextStyle,
        family: Option<&str>,
    ) -> String {
        let key = (
            text_hash(text),
            max_width,
            style.size.to_bits(),
            style.weight,
            family.map(text_hash),
        );
        if let Some((source, cached)) = self.fits.get(&key)
            && source == text
        {
            return cached.clone();
        }

        let fitted = if self.measure(text, style, family) <= max_width {
            text.to_string()
        } else if self.measure("…", style, family) > max_width {
            String::new()
        } else {
            // Binary-search the longest fitting prefix instead of measuring
            // every suffix: O(n log n) shaping instead of O(n²).
            let chars: Vec<char> = text.chars().collect();
            let (mut lo, mut hi) = (0usize, chars.len());
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                let mut candidate: String = chars[..mid].iter().collect();
                candidate.push('…');
                if self.measure(&candidate, style, family) <= max_width {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            let mut candidate: String = chars[..lo].iter().collect();
            candidate.push('…');
            candidate
        };

        // Evict half, not all: clearing everything forces a re-rasterization
        // storm on the next frame.
        if self.fits.len() >= MAX_FITS {
            self.fits.retain({
                let mut kept = 0;
                move |_, _| {
                    kept += 1;
                    kept % 2 == 0
                }
            });
        }
        self.fits.insert(key, (text.to_string(), fitted.clone()));
        fitted
    }

    /// Draws one line at surface-local `(x, y)`.
    ///
    /// The callback writes one blended pixel at a time, matching the direct
    /// ARGB8888 renderer. Out-of-bounds pixels are clipped.
    #[allow(clippy::too_many_arguments)]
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
        family: Option<&str>,
    ) {
        self.ensure_fallback(text);
        self.ensure_layout(text, style, family);
        let layout = &self.layout.as_ref().unwrap().4;
        let glyphs = &self.glyphs;
        let alpha = color.a as u32;

        for glyph in &layout.glyphs {
            let Some(image) = glyphs.get(&(glyph.key, style.size.to_bits(), glyph.id)) else {
                continue;
            };
            let gx = x as i32 + glyph.x + image.placement.left;
            let gy = y as i32 + glyph.y - image.placement.top;
            match image.content {
                swash::scale::image::Content::Mask => {
                    for row in 0..image.placement.height as i32 {
                        for column in 0..image.placement.width as i32 {
                            let i = (row * image.placement.width as i32 + column) as usize;
                            let a = ((image.data[i] as u32 * alpha + 127) / 255) as u8;
                            blend_pixel(
                                pixels,
                                buffer_width,
                                buffer_height,
                                gx + column,
                                gy + row,
                                crate::config::Color::new(color.r, color.g, color.b, a),
                            );
                        }
                    }
                }
                swash::scale::image::Content::Color => {
                    for row in 0..image.placement.height as i32 {
                        for column in 0..image.placement.width as i32 {
                            let i = (row * image.placement.width as i32 + column) as usize * 4;
                            blend_pixel(
                                pixels,
                                buffer_width,
                                buffer_height,
                                gx + column,
                                gy + row,
                                crate::config::Color::new(
                                    image.data[i],
                                    image.data[i + 1],
                                    image.data[i + 2],
                                    image.data[i + 3],
                                ),
                            );
                        }
                    }
                }
                swash::scale::image::Content::SubpixelMask => {}
            }
        }
    }

    /// Scans system fonts once, when text leaves the bundled subset.
    fn ensure_fallback(&mut self, text: &str) {
        if !self.fallbacks.is_empty() || text.chars().all(bundled) {
            return;
        }
        let slow_started = std::time::Instant::now();
        self.db.load_system_fonts();
        if let Ok(ms) = std::env::var("HYPRRUST_SLOW_MS")
            && let Ok(ms) = ms.parse::<u64>()
            && slow_started.elapsed().as_millis() as u64 > ms
        {
            eprintln!(
                "Hyprrust slow font scan: {}ms (budget {ms}ms)",
                slow_started.elapsed().as_millis()
            );
        }
        self.fallbacks = self.load_fallbacks().into();
        self.glyphs.clear();
        self.glyph_bytes = 0;
        self.fits.clear();
        self.named.clear();
        self.coverage.clear();
        self.layout = None;
    }

    fn resolve_primary(&mut self) -> Option<Face> {
        let id = self
            .db
            .faces()
            .find(|face| face.families.iter().any(|(name, _)| name == &self.family))
            .map(|face| face.id);
        if let Some(id) = id
            && let Some(face) = self.face_for_id(id)
        {
            return Some(face);
        }
        let query = fontdb::Query {
            families: &[fontdb::Family::Name(&self.family)],
            ..fontdb::Query::default()
        };
        let id = self.db.query(&query).or_else(|| {
            // A custom path whose internal family differs from `family` still
            // renders: fall back to the only face the database holds.
            self.db.faces().next().map(|face| face.id)
        })?;
        self.face_for_id(id)
    }

    fn face_for_family(&mut self, family: &str) -> Option<Face> {
        if let Some(face) = self.named.get(family) {
            return face.clone();
        }
        let id = self
            .db
            .faces()
            .find(|face| face.families.iter().any(|(name, _)| name == family))
            .map(|face| face.id);
        let face = id.and_then(|id| self.face_for_id(id));
        self.named.insert(family.to_string(), face.clone());
        face
    }

    fn face_for_id(&mut self, id: fontdb::ID) -> Option<Face> {
        // SAFETY: the database outlives every Face built from it.
        let (data, offset) = unsafe { self.db.make_shared_face_data(id)? };
        Face::new(data, offset)
    }

    fn load_fallbacks(&mut self) -> Vec<Face> {
        let mut ids: Vec<fontdb::ID> = self
            .db
            .faces()
            .filter(|face| {
                face.families.iter().any(|(name, _)| {
                    name.eq_ignore_ascii_case("Noto Sans")
                        || name.eq_ignore_ascii_case("Noto Sans CJK JP")
                        || name.eq_ignore_ascii_case("Noto Color Emoji")
                        || name.eq_ignore_ascii_case("DejaVu Sans")
                })
            })
            .map(|face| face.id)
            .collect();
        if ids.is_empty() {
            ids = self
                .db
                .faces()
                .filter(|face| !face.monospaced)
                .take(4)
                .map(|face| face.id)
                .collect();
        }
        ids.into_iter()
            .filter_map(|id| self.face_for_id(id))
            .collect()
    }

    /// Shapes the line once, reusing the last layout for the same inputs.
    fn ensure_layout(&mut self, text: &str, style: TextStyle, family: Option<&str>) {
        let key = (
            text_hash(text),
            style.size.to_bits(),
            style.weight,
            family.map(text_hash),
        );
        let reuse = self
            .layout
            .as_ref()
            .is_some_and(|(hash, size, weight, fam, _)| {
                *hash == key.0 && *size == key.1 && *weight == key.2 && *fam == key.3
            });
        if !reuse {
            let layout = self.layout(text, style, family);
            self.layout = Some((key.0, key.1, key.2, key.3, layout));
        }
    }

    fn layout(&mut self, text: &str, style: TextStyle, family: Option<&str>) -> Layout {
        let mut layout = Layout::default();
        let primary: Option<Face> = match family {
            Some(family) => self
                .face_for_family(family)
                .or_else(|| self.primary.clone()),
            None => self.primary.clone(),
        };
        let fallbacks = Arc::clone(&self.fallbacks);
        let chars: Vec<char> = text.chars().collect();
        let mut run_start = 0;
        let mut run_font: Option<Face> = None;
        let mut index = 0;

        while index < chars.len() {
            let ch = chars[index];
            let font: Option<Face> = if primary.as_ref().is_some_and(|face| self.covers(face, ch)) {
                primary.clone()
            } else if let Some(face) = fallbacks.iter().find(|face| self.covers(face, ch)).cloned()
            {
                Some(face)
            } else {
                primary.clone()
            };

            match (&run_font, &font) {
                (Some(current), Some(next)) if current.key == next.key => {}
                (Some(current), _) => {
                    self.shape_run(&chars[run_start..index], current, style, &mut layout);
                    run_start = index;
                }
                (None, _) => run_start = index,
            }
            run_font = font;
            index += 1;
        }

        if run_start < chars.len()
            && let Some(font) = run_font
        {
            self.shape_run(&chars[run_start..], &font, style, &mut layout);
        }

        layout.width = layout.width.ceil();
        layout
    }

    fn shape_run(&mut self, chars: &[char], face: &Face, style: TextStyle, layout: &mut Layout) {
        let font = face.as_swash();
        let script = first_script(chars);
        let mut shaper = self
            .shape
            .builder(font)
            .script(script)
            .direction(Direction::LeftToRight)
            .size(style.size)
            .build();
        shaper.add_str(&chars.iter().collect::<String>());
        let metrics = shaper.metrics();
        let baseline =
            (style.line_height - (metrics.ascent + metrics.descent)) / 2.0 + metrics.ascent;
        let mut pen_x = layout.width;
        let mut ids: Vec<u16> = Vec::new();
        shaper.shape_with(|cluster| {
            for glyph in cluster.glyphs {
                let x = pen_x + glyph.x;
                let y = baseline - glyph.y;
                pen_x += glyph.advance;
                layout.width = layout.width.max(pen_x);
                layout.glyphs.push(PlacedGlyph {
                    key: font.key,
                    id: glyph.id,
                    x: x as i32,
                    y: y as i32,
                });
                ids.push(glyph.id);
            }
        });
        for id in ids {
            self.rasterize(font.key, style.size, id, font);
        }
    }

    fn rasterize(&mut self, key: CacheKey, size: f32, glyph_id: u16, font: FontRef) {
        let entry = (key, size.to_bits(), glyph_id);
        if self.glyphs.contains_key(&entry) {
            return;
        }
        let mut scaler = self.scale.builder(font).size(size).hint(true).build();
        let image = swash::scale::Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ])
        .format(swash::zeno::Format::Alpha)
        .render(&mut scaler, glyph_id)
        .unwrap_or_default();
        let image_bytes = image.data.len();
        if self.glyphs.len() >= MAX_GLYPHS || self.glyph_bytes + image_bytes > MAX_GLYPH_BYTES {
            let mut kept = 0usize;
            let before = self.glyph_bytes;
            self.glyphs.retain(|_, _held| {
                let keep = kept % 2 == 1;
                kept += 1;
                keep
            });
            let _ = before;
            self.glyph_bytes = self.glyphs.values().map(|g| g.data.len()).sum();
        }
        self.glyph_bytes += image_bytes;
        self.glyphs.insert(entry, image);
    }
}

struct Layout {
    width: f32,
    glyphs: Vec<PlacedGlyph>,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            width: 0.0,
            glyphs: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct PlacedGlyph {
    key: CacheKey,
    id: u16,
    x: i32,
    y: i32,
}

impl TextRenderer {
    /// True when `face` has a glyph for `ch`, cached per face so repeated
    /// shaping does not rebuild the font's charmap for every character.
    fn covers(&mut self, face: &Face, ch: char) -> bool {
        let key = (face.key, ch);
        if let Some(cached) = self.coverage.get(&key) {
            return *cached;
        }
        let font = face.as_swash();
        let present = Charmap::from_font(&font).map(ch as u32) != 0;
        if self.coverage.len() >= 16_384 {
            self.coverage.clear();
        }
        self.coverage.insert(key, present);
        present
    }
}

fn first_script(chars: &[char]) -> Script {
    chars
        .iter()
        .find_map(|ch| {
            let script = ch.script();
            if script.is_real() { Some(script) } else { None }
        })
        .unwrap_or(Script::Latin)
}

/// Registers the configured font, or the bundled one, without copying it.
///
/// The database keeps a reference to the bytes instead of an owned `Vec`, so
/// the bundled font stays in the binary's read-only data.
fn load_primary_font(
    db: &mut fontdb::Database,
    custom: Option<&Arc<dyn AsRef<[u8]> + Send + Sync>>,
) {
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

    #[test]
    fn measures_and_draws_bundled_text() {
        let mut text = TextRenderer::new(&FontConfig::default());
        let style = TextStyle {
            size: 20.0,
            line_height: 24.0,
            weight: 600,
        };
        assert!(text.measure("Hello", style, None) > 0);
        let mut pixels = vec![0u8; 64 * 16 * 4];
        text.draw(
            &mut pixels,
            64,
            16,
            0,
            0,
            "Hi",
            style,
            crate::config::Color::new(255, 255, 255, 255),
            None,
        );
        assert!(pixels.iter().any(|&b| b != 0));
    }

    #[test]
    fn layout_cache_reuses_and_custom_family_falls_back() {
        let mut text = TextRenderer::new(&FontConfig::default());
        let style = TextStyle {
            size: 20.0,
            line_height: 24.0,
            weight: 600,
        };
        assert_eq!(
            text.measure("Hi", style, None),
            text.measure("Hi", style, None)
        );
        // A family that the bundled font does not declare still renders.
        assert!(text.measure("Hi", style, Some("Missing Family")) > 0);
    }
}
