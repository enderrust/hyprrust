# Hyprrust

[![CI](https://github.com/enderrust/hyprrust/actions/workflows/ci.yml/badge.svg)](https://github.com/enderrust/hyprrust/actions/workflows/ci.yml)

A small, resource-conscious Wayland status bar for Hyprland. It uses a
`zwlr_layer_surface_v1` layer surface, direct shared-memory rendering,
`cosmic-text` for shaped text, and a single-threaded event loop. No GPU
renderer, config parser, or render thread. A small Google Sans Flex subset is
bundled in `assets/fonts/` and embedded in the binary.

Hyprrust is an early prototype, but it is already usable as a daily bar. The
project values idle cost over feature count: if something is not being used,
it should not wake, poll, or hold memory.

![Hyprrust bar with the Bluetooth panel open](assets/screenshot.png)

## Documentation

- [Goals](docs/goals.md)
- [Architecture](docs/architecture.md)
- [Blueprint](docs/blueprint.md)
- [Roadmap](docs/roadmap.md)
- [Prototype history](docs/history.md)

## Features

- Layer-shell bar with workspace, focused window, clock, CPU, RAM,
  temperature, storage, battery, Bluetooth, and notification count.
- Bluetooth panel with connected device names.
- Event-driven Hyprland and D-Bus updates; no subprocesses for status.
- Single shared-memory renderer with no GPU stack.
- About `6.3MB` RSS and `5` CPU ticks per minute while idle.

## Source layout

- `main.rs`: startup, surface creation, teardown.
- `runtime.rs`: event loop and one-second tick.
- `state.rs`: shared runtime state and shutdown signal.
- `wayland.rs`: registry, seat, pointer, layer, buffer dispatch.
- `panel.rs`: Bluetooth panel size and open/close transitions.
- `render.rs`: frame commit gates.
- `draw.rs`: bar and panel pixel drawing.
- `text.rs`: cosmic-text shaping and raster cache.
- `dbus.rs`: notification and BlueZ workers.
- `metrics.rs`: clock, system metrics, Hyprland label.
- `shm.rs`: shared-memory buffers.
- `layout.rs`: fixed layout constants.

## Requirements

- A compositor with `zwlr_layer_shell_v1` support, such as Hyprland.
- Rust 1.89 or newer.
- A D-Bus session bus and BlueZ on the system bus for notifications and
  Bluetooth status.
- Cargo dependencies `cosmic-text`, `libc`, `wayland-client`,
  `wayland-protocols-wlr`, and `zbus`.
- The bundled Google Sans Flex subset (`assets/fonts/`, SIL Open Font License).
  System fallback fonts are scanned on demand for CJK and emoji titles.

## Build and run from source

```sh
cargo build --release
cargo run --release
```

Running from a terminal is only for development. For normal use, install the
user service below.

## Install as a user service

The bar is a session application. A systemd user service starts it with the
Hyprland session and stops it with the session.

```sh
git clone https://github.com/enderrust/hyprrust.git
cd hyprrust
cargo build --release
install -Dm755 target/release/hyprrust ~/.local/bin/hyprrust
install -Dm644 packaging/hyprrust.service ~/.config/systemd/user/hyprrust.service
systemctl --user daemon-reload
systemctl --user enable --now hyprrust.service
```

It starts now and on every graphical login. The unit is `PartOf` and
`WantedBy=graphical-session.target`, has `Restart=on-failure`, and runs only
when `WAYLAND_DISPLAY` exists.

Useful commands:

```sh
systemctl --user status hyprrust.service
systemctl --user restart hyprrust.service
journalctl --user -u hyprrust.service -f
```

After changing the source, rebuild, reinstall, and restart:

```sh
cargo build --release
install -Dm755 target/release/hyprrust ~/.local/bin/hyprrust
systemctl --user restart hyprrust.service
```

Uninstall:

```sh
systemctl --user disable --now hyprrust.service
rm ~/.local/bin/hyprrust ~/.config/systemd/user/hyprrust.service
systemctl --user daemon-reload
```

## Layout

- The bar is a `1000x32` pill anchored to the top edge, centered
  horizontally, with a 6px top margin and 16px corner radius.
- The exclusive zone is `38` pixels (`32 + 6`), so tiled windows start below
  the pill instead of under it.
- The Bluetooth panel is a separate `Overlay` layer surface. Its height grows
  with the visible rows (title plus up to four connected devices) and its
  width follows the longest label.
- Both surfaces are transparent outside the drawn shapes.
- The bar uses the `Overlay` layer because the `Top` layer was click-through
  on the tested Hyprland version.

## What is displayed

- Left: active workspace and focused-window title, for example
  `WS 3 GEOMETRY DASH`. The title is uppercased, control characters are
  removed, non-ASCII text is kept, and the measured result is truncated to fit
  the left region.
- Center: local wall-clock time in `HH:MM:SS`.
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
- Far right: Bluetooth status (`BT ON`, `BT OFF`, or `BT --`) and notification
  count (`N 0`, `N 1`, etc.).
- Hover or click the Bluetooth status to reveal connected device names.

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
| Bluetooth | BlueZ `GetManagedObjects` on the system bus | one call, then event-driven updates |
| Bluetooth devices | BlueZ `Device1.Connected` objects | included in the same snapshot |
| Notifications | new `org.freedesktop.Notifications.Notify` calls on the session bus | event-driven D-Bus monitor, no subprocess |

No process is spawned for workspace, metrics, Bluetooth, or notifications.
`hyprctl`, `bluetoothctl`, and `dbus-monitor` are not required while running;
the code talks to Hyprland's existing Unix socket and to D-Bus directly.
Outside Hyprland the left label falls back to `WS ?`.

## How it works

1. **Connect and discover.** `main` connects to the Wayland display, binds
   `wl_compositor`, `wl_shm`, `wl_seat`, and `zwlr_layer_shell_v1`, and verifies
   that the compositor advertises `ARGB8888`.
2. **Create the bar surface.** It creates a `wl_surface`, gives it a
   `zwlr_layer_surface_v1` role, sets `1000x32`, anchors only the top edge,
   sets the 6px margin and 38px exclusive zone, and disables keyboard
   interactivity.
3. **Create the panel surface.** A second `Overlay` layer surface is created
   below the bar and aligned with the Bluetooth label. It starts with the size
   needed for its text and is resized when the device list changes.
4. **Configure.** Each layer-shell handler acknowledges the serial, checks for
   a nonzero size, and allocates or replaces its shared-memory buffer.
5. **Event loop.** Each iteration dispatches pending Wayland events, advances
   the clock, metrics, and the cached Bluetooth snapshot on the one-second tick,
   and picks up workspace updates from a worker following Hyprland events. It
   redraws only when content changed, flushes requests, and polls the Wayland fd
   plus one notification pipe until the next event or tick. Workspace, BlueZ,
   and notification listeners run on worker threads and never block the UI.
6. **Render.** `draw_bar` paints the pill and bar text. `draw_panel` paints the
   panel and device rows. `maybe_render` attaches each buffer, damages the
   surface, and commits only when the compositor released the previous frame.
7. **Shut down.** `SIGTERM` and `SIGINT` set a flag, the loop exits normally,
   surfaces and buffers are destroyed, and the final requests are flushed
   before exit. Worker threads end with the process.

## Idle behavior

- No continuous rendering. The clock causes at most one redraw per second.
- The loop sleeps in `poll` until a Wayland event, a notification, or the next
  tick. Bluetooth changes wake it through the shared snapshot on the next tick.
- Local benchmark on the tested machine: about 6.3MB RSS while idle, 5 CPU
  ticks per minute (under 0.1% of one core), and a 3.4MB stripped release
  binary. A CJK or emoji title scans system fonts once and raises RSS to about
  11MB for the rest of the process. Measure again before making release claims.

## Tests

```sh
cargo fmt --check
cargo test
cargo build --release
```

CI runs the same checks on every push and pull request.

Tests cover `/proc/meminfo` parsing, percentage rounding, CPU delta
calculation, targeted JSON string extraction, Unicode label cleaning, Hyprland
event filtering, metric formatting, the omitted desktop battery slot,
notification `replaces_id` parsing, text blending and clipping, BlueZ object
parsing, Bluetooth hit-test bounds, and measured panel sizing.

## Current limitations

- One output only; multi-output per-bar handling is not implemented.
- No HiDPI buffer scale.
- No config file. Widths, margins, colors, and metrics are compiled in.
- Notification count watches new `org.freedesktop.Notifications.Notify` method
  calls in D-Bus monitor mode. Calls with a non-zero `replaces_id` update an
  existing notification and are not counted. Expiry and dismissal are not
  tracked, so the count is a session total, not an unread count.
- Bluetooth hover is currently a debug behavior. Click and hover share the
  same open state.
- Battery expects a system-scope battery; device-scope batteries such as a
  wireless mouse are ignored.
- Long window titles are capped at 23 characters, then truncated to the
  measured left-region width.
- The bundled font is a 91KB Latin subset at weight 600. A glyph outside it
  scans system fonts once, which covers CJK and emoji but adds roughly 4.5MB
  RSS for the rest of the process. The glyph cache is cleared every 4096 draws
  instead of being LRU-bounded; profile before changing that policy.
- `cosmic-text` 0.19 links two font-reader generations (`read-fonts`
  0.37/0.41, `skrifa` 0.40/0.44) through `harfrust` and `swash`. No current
  release unifies them, and forcing a lockfile override would break an API.
- Eight threads run at idle: the main loop, workspace, notification, and
  Bluetooth workers, plus zbus executors for the session and system buses. The
  zbus threads cannot be merged safely across two bus connections.
- The clock reshapes all bar text once per second. Measured cost is about 5 CPU
  ticks per minute, so it is left alone.
- The JSON lookup is targeted, not a full parser.
- Clock uses local time.
- Bluetooth and notifications need a running session bus; Bluetooth also needs
  BlueZ on the system bus.

## License

Hyprrust is available under either the [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE) license, at your option. The bundled Google Sans
Flex subset keeps its [SIL Open Font License](assets/fonts/OFL.txt).
