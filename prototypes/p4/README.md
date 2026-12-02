# P4 — Text shaping and font handling

Status: experiment complete, stack selected, bar integration not started.

## Question

Which text stack gives legible bar text, correct shaping and fallback, bounded
resource use, and viable integration with the existing ARGB8888 renderer?

## Environment

- Linux, Rust 1.99.0, Cargo 1.99.0.
- 1390 installed font faces. `fc-match sans-serif` resolves to Noto Sans.
  Noto Sans CJK and Noto Color Emoji are installed.
- Renderer target: the bar's existing ARGB8888 shared-memory slice.

## Candidates

| Stack | Version | Capabilities |
|---|---|---|
| 5x7 bitmap (current) | in-tree | fixed advance, ASCII only, no shaping or fallback |
| `fontdue` + `fontdb` | 0.9.5 / 0.24.0 | font parsing and rasterization, no shaping or fallback |
| `cosmic-text` | 0.19.0 | font discovery, shaping, fallback, layout, Swash raster cache |

## Method

`src/main.rs` renders the same seven-line sheet with each stack into a
1000px-wide dark canvas at 14px:

```
WS 3 HYPRRUST P3 20:31:02 BT ON N 2
C43 R59 T54 S37 B86
Grüße, naïve café — Ωμέγα
日本語のテキスト
é combining acute
🔥 emoji fallback
WWW iii 111 ill 0O
```

Run:

```sh
cd prototypes/p4
cargo build --release
for s in bitmap fontdue cosmic; do ./target/release/p4-text-probe "$s"; done
for s in bitmap fontdue cosmic; do magick /tmp/p4-$s.ppm /tmp/p4-$s.png; done
```

Each run prints font-system init time, first render, mean of 100 warm renders,
glyph count, and peak RSS (`VmHWM`). The probe binary is stripped.

## Result

Single run on the test machine:

| Stack | Init ms | Cold ms | Warm ms | Peak RSS KB | Correct text |
|---|---:|---:|---:|---:|---|
| bitmap | 0.00 | 0.20 | 0.025 | 4,424 | ASCII only |
| fontdue | 33.16 | 0.33 | 0.102 | 15,232 | Latin and Greek; CJK and emoji render as tofu |
| cosmic-text | 15.89 | 12.05 | 0.233 | 10,484 | Latin, Greek, CJK, and color emoji |

Warm cost is per full sheet of 138–139 glyphs. At one redraw per second this
is below measurement noise in the bar's idle CPU. Peak RSS includes the
process and, for fontdue, a full `fontdb` load so it has a font path. The
probe binary with all three stacks is 3,386,160 bytes. Dependency trees:
`cosmic-text` 47 crates, `fontdue` 8 crates, whole probe 58 crates.

Observed output:

- Bitmap: uppercase fixed-width text. Accents, CJK, and emoji are replaced by
  spaces; the combining line loses the accent.
- fontdue: proportional, legible Latin and Greek. CJK and emoji become tofu
  boxes because there is no fallback.
- cosmic-text: all lines render correctly, including CJK and the color emoji.
  Combining accent, em dash, and Greek are shaped correctly.

## Problems and limitations

- `cosmic-text` pulls in shaping, font discovery, and raster dependencies.
  Startup pays about 16ms for font-system init and the first shape costs about
  12ms.
- `cosmic-text`'s `SwashCache` is not bounded by the probe. Its size follows
  the number of distinct rasterized glyphs, not frames. A long-running bar
  with changing titles needs a bound or a documented justification.
- The probe draws through a per-pixel callback. This is fine for a 1000x32 bar
  but would be the wrong shape for large surfaces.
- `fontdue` is lean and fast on covered text, but shaping and fallback would
  have to be built around it. Its CJK and emoji gaps are visible immediately.
- Measurements are one machine, one run, release profile. Treat them as
  direction, not budgets.

## Decision

Select `cosmic-text` for real text. Keep the 5x7 bitmap path until the bar
integration slice lands.

Why: the bar already shows arbitrary window titles. Bitmap stripping loses
user data; fontdue cannot render CJK or emoji without a fallback layer that
would approach the work cosmic-text already does. The measured warm cost is
negligible for a once-per-second bar, and the memory increase is about 6MB
over the bitmap baseline.

## Cleanup verified

- `src/main.rs`, `README.md`, and the service are untouched by this experiment.
- The probe is isolated in `prototypes/p4/` with its own manifest and lockfile.
- No daemon, service, or background work was added.

## Next experiment

P5 — shared service and resource lifecycle proof. Bar integration of
`cosmic-text` is a separate slice: introduce a small text module, replace the
fixed 12px advance with measured widths, and bound or justify the glyph cache.
