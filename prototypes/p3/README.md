# Hyprrust P3

Small top-centered Wayland status bar prototype. It uses a
`zwlr_layer_surface_v1` layer surface, direct shared-memory rendering, and a
single-threaded event loop. No GPU renderer, font library, or background
threads.

## Requirements

- A compositor with `zwlr_layer_shell_v1` support, such as Hyprland.
- A Rust toolchain compatible with edition 2024.
- `libc`, `wayland-client`, and `wayland-protocols-wlr` from Cargo.
- `dbus-monitor` and `bluetoothctl` for notifications and Bluetooth status.

## Build and run

```sh
cargo build
cargo run
```

The bar creates a 1000x152 surface (32px bar + 120px panel area), anchors it to
the top edge only, and lets the compositor center it horizontally. It requests
a 32-pixel exclusive zone so normal windows avoid the top strip.

## What is displayed

- Left: active workspace and focused-window title, for example
  `WS 3 GEOMETRY DASH`. The title is uppercased, stripped to drawable
  characters, and truncated to 18 characters.
- Center: local wall-clock time in `HH:MM:SS`.
- Right: five compact metrics, for example `C43 R59 T54 S37 B--`.
  - `C`: busy CPU percentage from the `/proc/stat` delta since the last tick.
  - `R`: used RAM percentage, `MemTotal - MemAvailable` from `/proc/meminfo`.
  - `T`: CPU temperature in degrees Celsius from
    `/sys/class/thermal/thermal_zone*/temp`.
  - `S`: used space on `/` as a percentage, read with `libc::statvfs`.
  - `B`: system battery percentage from `/sys/class/power_supply`. Only
    supplies with `type=Battery` and `scope=System` count, so peripheral
    batteries are ignored. A desktop without a system battery shows `B--`.
- Far right: Bluetooth status (`BT ON`, `BT OFF`, or `BT --`) and notification
  count (`N 0`, `N 1`, etc.).
- Two thin vertical separators.
- Click `BT ON`/`BT OFF` to expand an animated panel listing connected
  Bluetooth devices.

All values are sampled once per wall-clock second. The first tick is aligned to
the next second boundary so the clock does not drift from startup. CPU shows
`--` on the first sample because a delta needs a previous reading. Any metric
that cannot be read also shows `--` and never stops the bar.

## Data sources

| Metric | Source | Cost per tick |
| --- | --- | --- |
| Workspace, window title | Hyprland IPC `.socket.sock` | two Unix socket connections |
| Clock | `libc::localtime_r` | none |
| CPU | `/proc/stat` | one file read |
| RAM | `/proc/meminfo` | one file read |
| Temperature | `/sys/class/thermal` | a few small file reads |
| Storage | `libc::statvfs("/")` | one syscall |
| Battery | `/sys/class/power_supply` | a few small file reads |
| Bluetooth | `bluetoothctl show` | one subprocess per tick |
| Notifications | `dbus-monitor` | one persistent subprocess, non-blocking pipe |

No process is spawned on the tick for workspace/metrics. `hyprctl` is not
required while running; the code talks to Hyprland's existing Unix socket.
Outside Hyprland the left label falls back to `WS ?`.

## How it works

`src/main.rs` is the whole program.

1. **Connect and discover.** `main` connects to the Wayland display, binds
   `wl_compositor`, `wl_shm`, `wl_seat`, and `zwlr_layer_shell_v1`, and verifies
   that the compositor advertises `ARGB8888`.
2. **Create the layer surface.** It creates a `wl_surface`, gives it a
   `zwlr_layer_surface_v1` role on the top layer, sets size `1000x152`, anchors
   only the top edge, reserves a 32-pixel exclusive zone, and disables keyboard
   interactivity. The initial commit has no buffer, so the compositor responds
   with a configure event.
3. **Configure.** The layer-shell handler acknowledges the configure serial,
   checks for a nonzero size, and allocates one shared-memory buffer. It marks
   the frame dirty and ready to render.
4. **Event loop.** Each iteration dispatches pending Wayland events, advances
   the clock, workspace/window label, and metric text on the one-second tick,
   redraws only when `dirty` and the compositor has released the previous
   buffer, flushes requests, and polls the Wayland fd until the next event or
   tick. The notification monitor's stdout is also polled.
5. **Render.** `draw_bar` fills an ARGB8888 buffer, writes BGRA bytes on
   little-endian systems, and draws text with a 5x7 bitmap font scaled 2x.
   `maybe_render` attaches the buffer, damages the full surface, and commits.
6. **Shut down.** On layer-surface close, it destroys the buffer, layer
   surface, `wl_surface`, and layer shell, then drops the remaining globals.
   Early setup errors return before this teardown; process exit releases the
   OS resources.

## Shared-memory lifecycle

`create_shm_buffer` creates a temporary file, sizes it, maps it with
`libc::mmap`, gives the file descriptor to `wl_shm`, creates one ARGB8888
buffer, destroys the pool, and unlinks the temporary name. The open file and
mapping keep the pixels alive. `ShmBuffer` owns the proxy, file, and mapping.

`wl_buffer.release` sets `buffer_released`, which prevents drawing into a
buffer that the compositor still owns. One buffer is reused for every frame.

## Tests

```sh
cargo test
```

The unit tests cover `/proc/meminfo` parsing, percentage rounding, CPU delta
calculation, targeted JSON string extraction, label sanitizing, metric
formatting, and notification counting.

## Current limitations

- Fixed 1000-pixel width and 152-pixel height (32px bar + 120px panel).
- One layer surface, with `output = None`; multi-output per-bar handling is not
  implemented.
- No HiDPI buffer scale.
- Later layer-shell configure events do not reallocate a different buffer size.
- Long window titles are truncated to 18 characters.
- The JSON lookup is targeted, not a full parser.
- Clock uses local time.
- Bluetooth and notifications require `bluetoothctl` and `dbus-monitor` in PATH.
