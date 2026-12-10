# Font fallback memory: 32MB RSS → 16MB (PSS 24MB → 7.8MB)

Live-verified 2026-12-10 after the user spotted 31MB in btop.

## Where it went

`/proc/<pid>/smaps_rollup` before: RSS 32.4MB, PSS 24.1MB of which
Pss_File 14.7MB and Pss_Anon 8.9MB. The file-backed part was FreeType
keeping a mapping per *opened* face — and `load_fallbacks` opened a
face for every matching weight/style of each fallback family
(Noto Sans CJK JP alone has nine weights, each a ~19MB .ttc touched
to ~1MB resident by table parsing).

## Fixes

- `load_fallbacks` now picks one face per family (regular style,
  weight closest to 400). Fallback coverage is unaffected in practice:
  has_glyph checks still iterate the same families.
- `mallopt(M_ARENA_MAX, 2)` at startup and `malloc_trim` after the
  font scan, so scan-time allocations (1258 font faces parsed) don't
  linger in heap arenas.
- `release_font_pages` drops any shared-file font mappings after the
  scan (usually a no-op with fontdb 0.24 path sources, kept for
  safety).

## After

RSS 15.8MB, PSS 7.8MB (Pss_Anon 2.7MB, Pss_File 4.6MB), VSZ
320MB → 193MB. Remaining RSS is mostly shared libraries (libc,
FreeType, HarfBuzz, libpulse — counted in full by RSS/btop but
shared with every other process; PSS is the fairer number) plus the
few font files FreeType actually has open. Screenshot verified
unchanged.
