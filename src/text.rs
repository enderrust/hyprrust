//! Text shaping, measurement, and rasterization on the bar's pixel slice.
//!
//! `fontdb` finds the configured family and fallback faces; FreeType rasterizes
//! and HarfBuzz shapes (direct FFI, no binding crates). System fonts are
//! scanned only when a glyph outside the bundled subset appears, so CJK
//! and emoji still render without paying for font discovery at startup.
//! Rasterized glyphs are cached with entry and byte caps (8 MiB; half the
//! cache is evicted at the cap) and fitted labels with an entry cap, to
//! bound memory from changing window titles.
//!
//! shortcut: no bidi reordering or complex-script itemization; add a shaping
//! library such as cosmic-text if Arabic/Indic shaping is needed.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::Arc,
};

use std::{
    ffi::{c_char, c_int},
    rc::Rc,
    sync::OnceLock,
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
/// Upper bound for shaped-line layouts kept for measure/draw reuse.
const MAX_LAYOUTS: usize = 256;

/// Minimal FreeType/HarfBuzz FFI surface (ABI-stable layouts only).
mod ffi {
    use std::ffi::{c_char, c_int, c_void};
    pub enum FtLibrary {}
    pub enum FtFace {}
    pub enum HbFont {}
    pub enum HbBuffer {}
    #[repr(C)]
    pub struct FtVector {
        pub x: i64,
        pub y: i64,
    }
    #[repr(C)]
    pub struct FtGeneric {
        pub data: *mut c_void,
        pub finalizer: Option<unsafe extern "C" fn(*mut c_void)>,
    }
    #[repr(C)]
    pub struct FtGlyphMetrics {
        pub width: i64,
        pub height: i64,
        pub hori_bearing_x: i64,
        pub hori_bearing_y: i64,
        pub hori_advance: i64,
        pub vert_bearing_x: i64,
        pub vert_bearing_y: i64,
        pub vert_advance: i64,
    }
    #[repr(C)]
    pub struct FtBitmap {
        pub rows: u32,
        pub width: u32,
        pub pitch: i32,
        pub buffer: *mut u8,
        pub num_grays: u16,
        pub pixel_mode: u8,
        pub palette_mode: u8,
        pub palette: *mut c_void,
    }
    #[repr(C)]
    pub struct FtGlyphSlotRec {
        pub library: *mut FtLibrary,
        pub face: *mut FtFace,
        pub next: *mut FtGlyphSlotRec,
        pub glyph_index: u32,
        pub generic: FtGeneric,
        pub metrics: FtGlyphMetrics,
        pub linear_hori_advance: i64,
        pub linear_vert_advance: i64,
        pub advance: FtVector,
        pub format: u32,
        pub bitmap: FtBitmap,
        pub bitmap_left: i32,
        pub bitmap_top: i32,
    }
    #[repr(C)]
    pub struct FtFaceRec {
        pub num_faces: i64,
        pub face_index: i64,
        pub face_flags: i64,
        pub style_flags: i64,
        pub num_glyphs: i64,
        pub family_name: *const c_char,
        pub style_name: *const c_char,
        pub num_fixed_sizes: i32,
        pub available_sizes: *mut c_void,
        pub num_charmaps: i32,
        pub charmaps: *mut *mut c_void,
        pub generic: FtGeneric,
        pub bbox: [i64; 4],
        pub units_per_em: u16,
        pub ascender: i16,
        pub descender: i16,
        pub height: i16,
        pub max_advance_width: i16,
        pub max_advance_height: i16,
        pub underline_position: i16,
        pub underline_thickness: i16,
        pub glyph: *mut FtGlyphSlotRec,
    }
    #[repr(C)]
    pub struct HbGlyphInfo {
        pub codepoint: u32,
        pub mask: u32,
        pub cluster: u32,
        pub var1: u32,
        pub var2: u32,
    }
    #[repr(C)]
    pub struct HbGlyphPos {
        pub x_advance: i32,
        pub y_advance: i32,
        pub x_offset: i32,
        pub y_offset: i32,
        pub var: i32,
    }
    #[link(name = "freetype")]
    unsafe extern "C" {
        pub fn FT_Init_FreeType(library: *mut *mut FtLibrary) -> c_int;
        pub fn FT_New_Face(
            library: *mut FtLibrary,
            path: *const c_char,
            index: i64,
            face: *mut *mut FtFace,
        ) -> c_int;
        pub fn FT_New_Memory_Face(
            library: *mut FtLibrary,
            data: *const u8,
            size: i64,
            index: i64,
            face: *mut *mut FtFace,
        ) -> c_int;
        pub fn FT_Done_Face(face: *mut FtFace) -> c_int;
        pub fn FT_Set_Char_Size(face: *mut FtFace, w: i64, h: i64, horz: u32, vert: u32) -> c_int;
        pub fn FT_Set_Pixel_Sizes(face: *mut FtFace, w: u32, h: u32) -> c_int;
        pub fn FT_Get_Char_Index(face: *mut FtFace, code: u32) -> u32;
        pub fn FT_Load_Glyph(face: *mut FtFace, idx: u32, flags: i32) -> c_int;
        pub fn FT_Render_Glyph(slot: *mut FtGlyphSlotRec, mode: c_int) -> c_int;
    }
    #[link(name = "harfbuzz")]
    unsafe extern "C" {
        pub fn hb_ft_font_create_referenced(face: *mut FtFace) -> *mut HbFont;
        pub fn hb_font_destroy(font: *mut HbFont);
        pub fn hb_buffer_create() -> *mut HbBuffer;
        pub fn hb_buffer_destroy(buf: *mut HbBuffer);
        pub fn hb_buffer_add_utf8(
            buf: *mut HbBuffer,
            text: *const c_char,
            len: c_int,
            off: u32,
            cluster: c_int,
        );
        pub fn hb_buffer_guess_segment_properties(buf: *mut HbBuffer);
        pub fn hb_shape(font: *mut HbFont, buf: *mut HbBuffer, features: *const c_void, n: u32);
        pub fn hb_buffer_get_glyph_infos(buf: *mut HbBuffer, len: *mut u32) -> *const HbGlyphInfo;
        pub fn hb_buffer_get_glyph_positions(
            buf: *mut HbBuffer,
            len: *mut u32,
        ) -> *const HbGlyphPos;
    }
}

fn ft_library() -> *mut ffi::FtLibrary {
    static LIB: OnceLock<usize> = OnceLock::new();
    let v = LIB.get_or_init(|| unsafe {
        let mut lib: *mut ffi::FtLibrary = std::ptr::null_mut();
        if ffi::FT_Init_FreeType(&mut lib) != 0 {
            0
        } else {
            lib as usize
        }
    });
    *v as *mut ffi::FtLibrary
}

struct FaceInner {
    face: *mut ffi::FtFace,
    // Keeps memory-loaded face data alive for FT_New_Memory_Face.
    _keep: Option<Arc<dyn AsRef<[u8]> + Send + Sync>>,
}

impl Drop for FaceInner {
    fn drop(&mut self) {
        if !self.face.is_null() {
            unsafe {
                ffi::FT_Done_Face(self.face);
            }
        }
    }
}

/// One font face (FreeType handle + cache key).
#[derive(Clone)]
struct Face {
    inner: Rc<FaceInner>,
    key: u64,
}

impl Face {
    fn ptr(&self) -> *mut ffi::FtFace {
        self.inner.face
    }

    fn from_info(info: &fontdb::FaceInfo) -> Option<Self> {
        let lib = ft_library();
        if lib.is_null() {
            return None;
        }
        let (face, keep) = unsafe {
            let mut face: *mut ffi::FtFace = std::ptr::null_mut();
            let ok = match &info.source {
                fontdb::Source::Binary(data) => {
                    let slice = data.as_ref().as_ref();
                    ffi::FT_New_Memory_Face(
                        lib,
                        slice.as_ptr(),
                        slice.len() as i64,
                        info.index as i64,
                        &mut face,
                    ) == 0
                }
                fontdb::Source::File(path) => {
                    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
                    ffi::FT_New_Face(lib, cpath.as_ptr(), info.index as i64, &mut face) == 0
                }
                fontdb::Source::SharedFile(path, _data) => {
                    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
                    ffi::FT_New_Face(lib, cpath.as_ptr(), info.index as i64, &mut face) == 0
                }
            };
            if !ok || face.is_null() {
                return None;
            }
            let keep = match &info.source {
                fontdb::Source::Binary(data) => Some(data.clone()),
                _ => None,
            };
            (face, keep)
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        info.post_script_name.hash(&mut hasher);
        info.index.hash(&mut hasher);
        Some(Self {
            inner: Rc::new(FaceInner { face, _keep: keep }),
            key: hasher.finish(),
        })
    }
}

/// One rasterized glyph: alpha mask (`color=false`) or RGBA pixels.
#[derive(Clone, Default)]
struct GlyphImage {
    width: u32,
    height: u32,
    left: i32,
    top: i32,
    color: bool,
    data: Vec<u8>,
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
    sys_scanned: bool,
    /// Per-face char coverage, so shaping a char does not rebuild the font's
    /// charmap from its tables on every frame.
    coverage: HashMap<(u64, char), bool>,
    glyphs: HashMap<(u64, u32, u32), (GlyphImage, u64)>,
    glyph_bytes: usize,
    glyph_seq: u64,
    /// Shaped lines reused by `measure` and `draw` across frames, keyed
    /// by text hash, size bits, weight, and optional family hash.
    layouts: HashMap<(u64, u32, u16, Option<u64>), Layout>,
    /// Fitted strings keyed by a text hash, maximum width, size, and weight.
    /// The value keeps the source text so a hash collision cannot return the
    /// wrong label.
    fits: HashMap<FitKey, (String, String)>,
    /// Tintable icon masks (PNG/SVG files), keyed by path + pixel size.
    /// Lives here because every icon draw path already holds the
    /// `&mut TextRenderer`.
    icons: crate::icon::IconCache,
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
            sys_scanned: false,
            coverage: HashMap::new(),
            glyphs: HashMap::new(),
            glyph_bytes: 0,
            glyph_seq: 0,
            layouts: HashMap::new(),
            fits: HashMap::new(),
            icons: crate::icon::IconCache::default(),
        };
        renderer.set_font(font);
        renderer
    }

    /// Resolves an icon spec (file path or themed name) to a tintable
    /// alpha mask fitted to `pixel_size`, from cache when possible.
    pub(crate) fn icon_mask(
        &mut self,
        spec: &str,
        pixel_size: u32,
    ) -> Option<std::rc::Rc<crate::icon::IconMask>> {
        self.icons.resolve(spec, pixel_size)
    }

    /// Sets the directory relative icon paths resolve against.
    pub(crate) fn set_icon_base_dir(&mut self, dir: &std::path::Path) {
        self.icons.set_base_dir(dir);
    }

    /// Resolves an icon spec to a full-color premultiplied RGBA image
    /// fitted to `pixel_size`, from cache when possible.
    pub(crate) fn icon_image(
        &mut self,
        spec: &str,
        pixel_size: u32,
    ) -> Option<std::rc::Rc<crate::icon::IconImage>> {
        self.icons.resolve_image(spec, pixel_size)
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
        self.sys_scanned = false;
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
        self.layouts.clear();
    }

    /// Returns the shaped width of one line in pixels.
    pub fn measure(&mut self, text: &str, style: TextStyle, family: Option<&str>) -> u32 {
        self.ensure_fallback(text);
        self.cached_layout(text, style, family).width as u32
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
                let mut kept: usize = 0;
                move |_, _| {
                    kept += 1;
                    kept.is_multiple_of(2)
                }
            });
        }
        self.fits.insert(key, (text.to_string(), fitted.clone()));
        fitted
    }

    /// Center and half-diagonal of the first glyph's ink box when drawn
    /// at `(origin_x, origin_y)`, for ring-around-icon rendering. Glyph
    /// ink routinely over/undershoots its advance box, so centering on
    /// the advance (the naive approach) visibly misaligns rings.
    pub(crate) fn glyph_ink_center(
        &mut self,
        text: &str,
        style: TextStyle,
        family: Option<&str>,
        origin_x: u32,
        origin_y: u32,
    ) -> Option<(i32, i32, i32)> {
        self.ensure_fallback(text);
        let layout = self.cached_layout(text, style, family);
        let glyph = layout.glyphs.first()?;
        let image = self
            .glyphs
            .get(&(glyph.key, style.size.to_bits(), glyph.id))
            .map(|(img, _)| img)?;
        let cx = origin_x as i32 + glyph.x + image.left + image.width as i32 / 2;
        let cy = origin_y as i32 + glyph.y - image.top + image.height as i32 / 2;
        let hw = (image.width / 2) as i32;
        let hh = (image.height / 2) as i32;
        let half_diag = ((hw * hw + hh * hh) as f32).sqrt().ceil() as i32;
        Some((cx, cy, half_diag))
    }

    /// `(left, width)` of the first glyph's ink box relative to the draw
    /// origin, for centering icons by their ink rather than advance —
    /// nerd-font glyphs routinely ink far wider than their advance.
    pub(crate) fn glyph_ink_box(
        &mut self,
        text: &str,
        style: TextStyle,
        family: Option<&str>,
    ) -> Option<(i32, i32)> {
        self.ensure_fallback(text);
        let layout = self.cached_layout(text, style, family);
        let glyph = layout.glyphs.first()?;
        let image = self
            .glyphs
            .get(&(glyph.key, style.size.to_bits(), glyph.id))
            .map(|(img, _)| img)?;
        Some((glyph.x + image.left, image.width as i32))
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
        let layout = self.cached_layout(text, style, family);
        let glyphs = &self.glyphs;
        let alpha = color.a as u32;

        for glyph in &layout.glyphs {
            let Some((image, _)) = glyphs.get(&(glyph.key, style.size.to_bits(), glyph.id)) else {
                continue;
            };
            let gx = x as i32 + glyph.x + image.left;
            let gy = y as i32 + glyph.y - image.top;
            if image.color {
                for row in 0..image.height as i32 {
                    for column in 0..image.width as i32 {
                        let i = (row * image.width as i32 + column) as usize * 4;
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
            } else {
                for row in 0..image.height as i32 {
                    for column in 0..image.width as i32 {
                        let i = (row * image.width as i32 + column) as usize;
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
        }
    }

    /// Scans system fonts once, when text leaves the bundled subset.
    fn ensure_fallback(&mut self, text: &str) {
        if self.sys_scanned || text.chars().all(bundled) {
            return;
        }
        self.scan_system_fonts();
    }

    /// Scans system fonts once and refreshes fallbacks/caches. Called when
    /// text leaves the bundled subset or a named family misses, so
    /// per-module `family =` overrides to system fonts resolve.
    fn scan_system_fonts(&mut self) {
        if self.sys_scanned {
            return;
        }
        self.sys_scanned = true;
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
        // Glyph images and fits stay valid across a scan (face keys are
        // stable post-script-name hashes); only face resolution and
        // shaped placements can change with the newly loaded faces.
        // Clearing everything forced a full re-rasterization hitch.
        self.named.clear();
        self.coverage.clear();
        self.layouts.clear();
        self.release_font_pages();
    }

    /// Drops the resident pages of fontdb's memory-mapped font files.
    /// `load_system_fonts` maps every system font (memmap feature) and
    /// parsing touches pages in each — easily 15-25MB of RSS on a
    /// typical desktop, all clean/file-backed. FreeType opens faces by
    /// path independently, and fontdb queries after the scan only use
    /// in-memory metadata, so the pages can go; if fontdb ever reads
    /// them again the kernel simply refaults them.
    fn release_font_pages(&self) {
        // Drop resident pages of any shared-file font mappings the
        // database may hold (fontdb 0.24 loads system fonts by path,
        // so this is usually a no-op) and return heap top pages the
        // scan's allocations grew into.
        for face in self.db.faces() {
            if let fontdb::Source::SharedFile(_, data) = &face.source {
                let bytes: &[u8] = AsRef::<[u8]>::as_ref(&**data);
                // SAFETY: data is a live memmap owned by the database;
                // MADV_DONTNEED on a private file mapping just drops
                // resident pages, subsequent accesses refault them.
                unsafe {
                    libc::madvise(
                        bytes.as_ptr().cast_mut().cast::<libc::c_void>(),
                        bytes.len(),
                        libc::MADV_DONTNEED,
                    );
                }
            }
        }
        unsafe {
            libc::malloc_trim(0);
        }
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
        if face.is_none() && !self.sys_scanned {
            self.scan_system_fonts();
            let id = self
                .db
                .faces()
                .find(|face| face.families.iter().any(|(name, _)| name == family))
                .map(|face| face.id);
            let face = id.and_then(|id| self.face_for_id(id));
            self.named.insert(family.to_string(), face.clone());
            return face;
        }
        self.named.insert(family.to_string(), face.clone());
        face
    }

    fn face_for_id(&mut self, id: fontdb::ID) -> Option<Face> {
        let info = self.db.face(id)?.clone();
        Face::from_info(&info)
    }

    fn load_fallbacks(&mut self) -> Vec<Face> {
        // One face per fallback family (regular weight preferred).
        // Opening every matching weight would keep dozens of font
        // files mapped by FreeType (the Noto CJK family alone has
        // nine), costing megabytes of RSS for coverage we rarely use.
        const WANTED: [&str; 4] = [
            "Noto Sans",
            "Noto Sans CJK JP",
            "Noto Color Emoji",
            "DejaVu Sans",
        ];
        let mut ids: Vec<fontdb::ID> = Vec::new();
        for fam in WANTED {
            let best = self
                .db
                .faces()
                .filter(|face| {
                    face.families
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case(fam))
                })
                .min_by_key(|face| {
                    (
                        face.style != fontdb::Style::Normal,
                        (i32::from(face.weight.0) - 400).abs(),
                    )
                });
            if let Some(face) = best {
                ids.push(face.id);
            }
        }
        if ids.is_empty() {
            let mut seen: Vec<String> = Vec::new();
            for face in self.db.faces().filter(|face| !face.monospaced) {
                let name = face
                    .families
                    .first()
                    .map(|(name, _)| name.clone())
                    .unwrap_or_default();
                if seen.contains(&name) {
                    continue;
                }
                seen.push(name);
                ids.push(face.id);
                if ids.len() >= 4 {
                    break;
                }
            }
        }
        ids.into_iter()
            .filter_map(|id| self.face_for_id(id))
            .collect()
    }

    /// Shapes the line once and caches it for measure/draw reuse across
    /// frames (measure-then-draw previously re-shaped every string).
    fn cached_layout(&mut self, text: &str, style: TextStyle, family: Option<&str>) -> Layout {
        let key = (
            text_hash(text),
            style.size.to_bits(),
            style.weight,
            family.map(text_hash),
        );
        if let Some(layout) = self.layouts.get(&key) {
            return layout.clone();
        }
        let layout = self.layout(text, style, family);
        if self.layouts.len() >= MAX_LAYOUTS {
            // Evict half, not all (same policy as fits).
            let mut kept = 0usize;
            self.layouts.retain(|_, _| {
                kept += 1;
                kept.is_multiple_of(2)
            });
        }
        self.layouts.insert(key, layout.clone());
        layout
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
        let text: String = chars.iter().collect();
        let ft_face = face.ptr();
        let mut ids: Vec<u32> = Vec::new();
        unsafe {
            if ffi::FT_Set_Char_Size(ft_face, 0, (style.size * 64.0) as i64, 72, 72) != 0 {
                let _ = ffi::FT_Set_Pixel_Sizes(ft_face, 0, style.size.round().max(1.0) as u32);
            }
            let font = ffi::hb_ft_font_create_referenced(ft_face);
            if font.is_null() {
                return;
            }
            let buf = ffi::hb_buffer_create();
            ffi::hb_buffer_add_utf8(
                buf,
                text.as_ptr().cast::<c_char>(),
                text.len() as c_int,
                0,
                -1,
            );
            ffi::hb_buffer_guess_segment_properties(buf);
            ffi::hb_shape(font, buf, std::ptr::null(), 0);
            let mut n: u32 = 0;
            let infos = ffi::hb_buffer_get_glyph_infos(buf, &mut n);
            let poss = ffi::hb_buffer_get_glyph_positions(buf, &mut n);
            let rec = &*ft_face.cast::<ffi::FtFaceRec>();
            let upem = rec.units_per_em.max(1) as f32;
            let ascent = rec.ascender as f32 * style.size / upem;
            let descent = rec.descender as f32 * style.size / upem;
            let baseline = (style.line_height - (ascent + descent)) / 2.0 + ascent;
            let mut pen_x = layout.width;
            if !infos.is_null() && !poss.is_null() {
                for i in 0..n as usize {
                    let info = &*infos.add(i);
                    let pos = &*poss.add(i);
                    let x = pen_x + pos.x_offset as f32 / 64.0;
                    let y = baseline - pos.y_offset as f32 / 64.0;
                    pen_x += pos.x_advance as f32 / 64.0;
                    layout.width = layout.width.max(pen_x);
                    layout.glyphs.push(PlacedGlyph {
                        key: face.key,
                        id: info.codepoint,
                        x: x as i32,
                        y: y as i32,
                    });
                    ids.push(info.codepoint);
                }
            }
            ffi::hb_buffer_destroy(buf);
            ffi::hb_font_destroy(font);
        }
        for id in ids {
            self.rasterize(face.key, style.size, id, face);
        }
    }

    fn rasterize(&mut self, key: u64, size: f32, glyph_id: u32, face: &Face) {
        let entry = (key, size.to_bits(), glyph_id);
        self.glyph_seq += 1;
        if let Some((_, seq)) = self.glyphs.get_mut(&entry) {
            *seq = self.glyph_seq;
            return;
        }
        let image = render_glyph(face, size, glyph_id).unwrap_or_default();
        let image_bytes = image.data.len();
        if self.glyphs.len() >= MAX_GLYPHS || self.glyph_bytes + image_bytes > MAX_GLYPH_BYTES {
            // Evict the least-recently-used quarter (by sequence stamp)
            // instead of an arbitrary half, so hot glyphs survive.
            let mut by_age: Vec<(u64, (u64, u32, u32))> =
                self.glyphs.iter().map(|(k, (_, seq))| (*seq, *k)).collect();
            by_age.sort_by_key(|(seq, _)| *seq);
            let evict = (by_age.len() / 4).max(1);
            for (_, old) in by_age.into_iter().take(evict) {
                if let Some((img, _)) = self.glyphs.remove(&old) {
                    self.glyph_bytes = self.glyph_bytes.saturating_sub(img.data.len());
                }
            }
        }
        self.glyph_bytes += image_bytes;
        self.glyphs.insert(entry, (image, self.glyph_seq));
    }
}

#[derive(Clone)]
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
    key: u64,
    id: u32,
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
        let present = unsafe { ffi::FT_Get_Char_Index(face.ptr(), ch as u32) } != 0;
        if self.coverage.len() >= 16_384 {
            self.coverage.clear();
        }
        self.coverage.insert(key, present);
        present
    }
}

/// Registers the configured font, or the bundled one, without copying it.
///
/// The database keeps a reference to the bytes instead of an owned `Vec`, so
/// the bundled font stays in the binary's read-only data.
/// Rasterizes one glyph with FreeType (gray mask or BGRA color bitmap,
/// un-premultiplied to RGBA). Empty image on any failure.
fn render_glyph(face: &Face, size: f32, glyph_id: u32) -> Option<GlyphImage> {
    const FT_LOAD_COLOR: i32 = 1 << 20;
    unsafe {
        let ft_face = face.ptr();
        if ffi::FT_Set_Char_Size(ft_face, 0, (size * 64.0) as i64, 72, 72) != 0
            && ffi::FT_Set_Pixel_Sizes(ft_face, 0, size.round().max(1.0) as u32) != 0
        {
            return None;
        }
        if ffi::FT_Load_Glyph(ft_face, glyph_id, FT_LOAD_COLOR) != 0
            && ffi::FT_Load_Glyph(ft_face, glyph_id, 0) != 0
        {
            return None;
        }
        let slot = (*ft_face.cast::<ffi::FtFaceRec>()).glyph;
        if slot.is_null() || ffi::FT_Render_Glyph(slot, 0) != 0 {
            return None;
        }
        let slot = &*slot;
        let bmp = &slot.bitmap;
        if bmp.width == 0 || bmp.rows == 0 || bmp.buffer.is_null() {
            return Some(GlyphImage::default());
        }
        let pitch_abs = bmp.pitch.unsigned_abs() as usize;
        let mut data: Vec<u8> = Vec::new();
        let color = match bmp.pixel_mode {
            7 => {
                // BGRA, premultiplied.
                data.reserve((bmp.width * bmp.rows * 4) as usize);
                for row in 0..bmp.rows as usize {
                    let src_row = if bmp.pitch < 0 {
                        bmp.rows as usize - 1 - row
                    } else {
                        row
                    };
                    let base = bmp.buffer.add(src_row * pitch_abs);
                    for col in 0..bmp.width as usize {
                        let px = std::slice::from_raw_parts(base.add(col * 4), 4);
                        let a = px[3] as u32;
                        if a == 0 {
                            data.extend_from_slice(&[0, 0, 0, 0]);
                        } else if a == 255 {
                            data.extend_from_slice(&[px[2], px[1], px[0], 255]);
                        } else {
                            let un = |c: u8| ((c as u32 * 255) / a).min(255) as u8;
                            data.extend_from_slice(&[un(px[2]), un(px[1]), un(px[0]), px[3]]);
                        }
                    }
                }
                true
            }
            2 => {
                // GRAY alpha mask.
                data.reserve((bmp.width * bmp.rows) as usize);
                for row in 0..bmp.rows as usize {
                    let src_row = if bmp.pitch < 0 {
                        bmp.rows as usize - 1 - row
                    } else {
                        row
                    };
                    let base = bmp.buffer.add(src_row * pitch_abs);
                    data.extend_from_slice(std::slice::from_raw_parts(base, bmp.width as usize));
                }
                false
            }
            _ => return None,
        };
        Some(GlyphImage {
            width: bmp.width,
            height: bmp.rows,
            left: slot.bitmap_left,
            top: slot.bitmap_top,
            color,
            data,
        })
    }
}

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

    #[test]
    #[ignore = "benchmark: run with cargo test --release -- --ignored"]
    fn bench_measure_warm_vs_cold() {
        let mut text = TextRenderer::new(&FontConfig::default());
        let style = TextStyle {
            size: 20.0,
            line_height: 24.0,
            weight: 600,
        };
        let start = std::time::Instant::now();
        for _ in 0..2000 {
            text.measure("Workspace 3 — some window title", style, None);
        }
        let warm = start.elapsed().as_secs_f64() * 1e3 / 2000.0;
        let start = std::time::Instant::now();
        for i in 0..2000 {
            text.measure(&format!("unique title {i}"), style, None);
        }
        let cold = start.elapsed().as_secs_f64() * 1e3 / 2000.0;
        eprintln!("bench measure: warm={warm:.4}ms cold={cold:.4}ms per call");
    }
}
