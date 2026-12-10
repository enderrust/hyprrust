# Quickshell media/bottom pill + bar supersampling

Live-verified 2026-12-10 (single 1080p output, scale 1).

## What

- **Media copied from quickshell `VerticalMedia`**: the center pill's
  title/artist text rows are gone. The media widget is now a single
  circular-progress ring (music-note icon in the middle) showing
  playback position/length, like the resources rings. Left/middle
  click toggles play/pause, right click skips next.
- **Position plumbing**: `MediaInfo` gained `position`/`length`
  (seconds). MPRIS `Position` (top-level GetAll) and `mpris:length`
  (metadata) are parsed through a new `Basic::Long` variant in the
  hand-written D-Bus wire reader. Players don't stream Position, so
  the metrics tick polls the playing player once per tick (~1s) —
  same cadence as the clock redraw.
- **Bottom pill copied from quickshell's vertical indicator column**:
  one fully-round pill: tray, then `volume_off` (only while muted),
  `mic_off` (only while mic muted), keyboard layout, notification
  count (only while unread), network, Bluetooth. Scrolling on the
  pill adjusts system volume (`audio:up/down`). Privacy-eye and
  idle-moon rows removed; battery moved into the clock group
  (quickshell's layout).
- **Conditional visibility bindings**: `audio.muted` / `mic.muted`
  sources return nothing under `hide_if_missing` unless muted;
  `notifications.*` sources/modules likewise when the count is 0.
  New `keyboard.layout` source binding.
- **`[bar] supersample`** (1–4, default 1): bar buffers are rasterized
  at `output_scale × supersample` and the viewport shrinks them to
  logical size, so edges anti-alias on 1x displays without any SVG
  renderer. Hitboxes are normalized back to the unsupersampled scale
  in `render.rs`, so pointer handling and panel anchoring are
  unchanged. The rice config uses `supersample = 2`.

## Verification

- Screenshots: media ring + note icon in center pill; bottom pill
  shows EN/Wi-Fi/Bluetooth only (muted icons and bell correctly
  hidden with nothing muted/unread); ring edges visibly smoother
  than the scale-1 rasterization.
- Extended the `parse_metadata` fixture test with a top-level
  `Position` long and `mpris:length`; all 85 tests pass, clippy clean.
- Caveat: the user's `goosemusic` player always reports Position 0,
  so the media ring fill could not be observed live with it (the
  parse path is fixture-tested; any spec-compliant player fills).
