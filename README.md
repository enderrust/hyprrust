# Hyprrust

[![CI](https://github.com/enderrust/hyprrust/actions/workflows/ci.yml/badge.svg)](https://github.com/enderrust/hyprrust/actions/workflows/ci.yml)

A small, resource-conscious Wayland status bar for Hyprland. It uses a
`zwlr_layer_shell_v1` layer surface, direct shared-memory rendering,
`swash` for shaped text, and a single-threaded event loop. No GPU renderer,
no D-Bus, no shell features — just the bar: one TOML file controls geometry,
typography, colors, and module order. A small Google Sans Flex subset
is bundled in `assets/fonts/` and embedded in the binary.

This branch is the **pure bar skeleton**: the starting point to build on.
The full desktop shell built on top of it (notifications, tray, media,
popups, wallpapers) lives on the `shell` branch.

Hyprrust values idle cost over feature count: if something is not being used,
it should not wake, poll, or hold memory.

## Documentation

- [Goals](docs/goals.md)
- [Architecture](docs/architecture.md)
- [Blueprint](docs/blueprint.md)
- [Roadmap](docs/roadmap.md)
- [Configuration](docs/configuration.md)
- [Prototype history](docs/history.md)

## Features

- Configurable layer-shell bar with workspace, focused window, clock, CPU,
  RAM, temperature, storage, and battery modules.
- One TOML file with live reload: invalid edits are rejected and the last
  working bar keeps running.
- Single-threaded event loop: Wayland events, Hyprland IPC events, and a
  once-per-second tick. No rendering unless content changed.
- Bundled font subset, so plain Latin text never scans system fonts.

## Configuration

Copy `config.example.toml` to `~/.config/hyprrust/config.toml`
(`$HYPRRUST_CONFIG`, `$XDG_CONFIG_HOME`, and `$HOME/.config` are honored in
that order). The full key reference is in [docs/configuration.md](docs/configuration.md).

The file is checked on every event-loop tick, once per second with the default
modules. Valid edits apply live, including bar size, edge, alignment, font,
colors, and module order. An invalid file is rejected: the last good bar keeps
running and a centered `CONFIG ERROR` message appears until the file is fixed.
Changing `bar.layer` needs a restart because the protocol layer is fixed when
the surface is created.

Modules are `[[module]]` blocks. Their file order is render order inside the
`left`, `center`, and `right` zones. Available types are `workspace`, `window`,
`clock`, `cpu`, `ram`, `temp`, `storage`, `battery`, `text`, and `separator`.
Each accepts its own `format`, `color`, `size`, `weight`, `max_width`, `gap`,
and `hide_if_missing`.

## Layout

The defaults reproduce the original bar:

- A `1000x32` pill anchored to the top edge, centered horizontally, with a 6px
  top margin and 16px corner radius.
- The exclusive zone is `38` pixels (`32 + 6`), so tiled windows start below
  the pill instead of under it.
- The surface is transparent outside the drawn shape.
- The bar uses the `Overlay` layer by default because the `Top` layer was
  click-through on the tested Hyprland version.

## What is displayed

The default modules, all configurable:

- Left: active workspace and focused-window title, for example
  `WS 3 GEOMETRY DASH`. The title is uppercased, control characters are
  removed, non-ASCII text is kept, and the measured result is truncated to
  `max_width`.
- Center: local wall-clock time in `HH:MM:SS`, using any `strftime` pattern.
- Right: four compact metrics, for example `C43 R59 T54 S37`, plus `B` when a
  system battery exists, for example `C43 R59 T54 S37 B86`.
  - `C`: busy CPU percentage from the `/proc/stat` delta since the last tick.
  - `R`: used RAM percentage, `MemTotal - MemAvailable` from `/proc/meminfo`.
  - `T`: CPU temperature in degrees Celsius from
    `/sys/class/thermal/thermal_zone*/temp`.
  - `S`: used space on `/` as a percentage, read with `libc::statvfs`.
  - `B`: system battery percentage from `/sys/class/power_supply`. Only
    supplies with `type=Battery` and `scope=System` count, so peripheral
    batteries are ignored. The slot is omitted on a desktop without a system
    battery.

All values are sampled once per wall-clock second. The first tick is aligned to
the next second boundary so the clock does not drift from startup. CPU shows
`--` on the first sample because a delta needs a previous reading. Any metric
that cannot be read also shows `--` and never stops the bar.

## Data sources

| Metric | Source | Cost per tick |
| --- | --- | --- |
| Workspace, window title | Hyprland IPC sockets | two queries per relevant event |
| Clock | `libc::localtime_r` | none |
| CPU | `/proc/stat` | one file read |
| RAM | `/proc/meminfo` | one file read |
| Temperature | `/sys/class/thermal` | a few small file reads |
| Storage | `libc::statvfs("/")` | one syscall |
| Battery | `/sys/class/power_supply` | a few small file reads |

No process is spawned for workspace or metrics while running; `hyprctl` is not
required. Outside Hyprland the left label falls back to `WS ?`.

## How it works

1. **Load config.** `main` reads TOML from the first configured path, or uses
   defaults, then validates and resolves colors and the optional font file.
2. **Connect and discover.** It connects to the Wayland display (retrying in
   process while absent), binds `wl_compositor`, `wl_shm`, and
   `zwlr_layer_shell_v1`, and verifies that the compositor advertises
   `ARGB8888`.
3. **Create the bar surface.** It creates a `wl_surface`, gives it a
   `zwlr_layer_surface_v1` role, and applies configured size, anchor, margins,
   layer, and exclusive zone.
4. **Configure.** The layer-shell handler acknowledges the serial, checks for
   a nonzero size, and allocates or replaces its shared-memory buffer.
5. **Event loop.** Each iteration dispatches pending Wayland events, checks the
   config modification time, advances the clock and metrics on the tick, and
   picks up workspace updates from the Hyprland event socket. It redraws only
   when content changed, flushes requests, and polls the Wayland fd and the
   Hyprland event fd until the next event or tick.
6. **Render.** `draw_bar` resolves configured modules, measures them, places
   the three zones, and paints text and separators. `maybe_render` attaches
   the buffer, damages the surface, and commits only when the compositor
   released the previous frame.
7. **Shut down.** `SIGTERM` and `SIGINT` set a flag, the loop exits normally,
   surfaces and buffers are destroyed, and the final requests are flushed
   before exit.

## Idle behavior

- No continuous rendering. The clock causes at most one redraw per second.
- The loop sleeps in `poll` until a Wayland event, a Hyprland IPC event, or
  the next tick.
- Local benchmark on the tested machine: a 1.9MB stripped release binary,
  about 5.1MB idle RSS, and one idle thread. A CJK or emoji title scans system
  fonts once and raises RSS further for the rest of the process.

## Tests

```sh
cargo fmt --check
cargo test
cargo build --release
```

CI runs the same checks on every push and pull request.

Tests cover config defaults, the example file, partial overrides, unknown
fields, color parsing, value clamping, per-module style, module placement,
template filling, text blending and clipping, `/proc/meminfo` parsing,
percentage rounding, CPU deltas, targeted JSON string extraction, Unicode
label cleaning, Hyprland event application, and clock formatting.

## Current limitations

- One output only; multi-output per-bar handling is not implemented.
- No HiDPI buffer scale.
- Battery expects a system-scope battery; device-scope batteries such as a
  wireless mouse are ignored.
- Window titles are capped at 64 characters, then truncated to a module's
  `max_width` when one is set.
- The bundled font is a Latin subset at weight 600. A glyph outside it
  scans system fonts once, which covers CJK and emoji but adds roughly 4.5MB
  RSS for the rest of the process. The raster and fitted-label caches are
  capped by entry count and cleared periodically, not LRU-bounded.
- `fontdb` parses fonts through `ttf-parser`, while `swash` uses
  `skrifa`/`read-fonts`. Both readers stay in the binary because each library
  exposes a different part of the font pipeline.
- One thread runs at idle: the main event loop.
- Font discovery no longer reads `fonts.conf`, so extra font directories added
  there are not scanned. The standard font directories still are.
- A clock change reshapes bar text. Measured cost stays about 5 CPU ticks per
  minute with the default seconds clock.
- The JSON lookup is targeted, not a full parser.
- Clock uses local time.

## License

Hyprrust is available under either the [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE) license, at your option. The bundled Google Sans
Flex subset keeps its [SIL Open Font License](assets/fonts/OFL.txt).
