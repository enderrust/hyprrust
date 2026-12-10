# Hyprrust

[![CI](https://github.com/enderrust/hyprrust/actions/workflows/ci.yml/badge.svg)](https://github.com/enderrust/hyprrust/actions/workflows/ci.yml)

A small, resource-conscious Wayland status bar for Hyprland. It uses a
`zwlr_layer_surface_v1` layer surface, direct shared-memory rendering,
`swash` for shaped text, and a single-threaded event loop. No GPU renderer or
render thread. One TOML file controls geometry, typography,
colors, module order, and the Bluetooth panel. A small Google Sans Flex subset
is bundled in `assets/fonts/` and embedded in the binary.

Hyprrust is a daily-usable Wayland bar (v0.2). The
project values idle cost over feature count: if something is not being used,
it should not wake, poll, or hold memory.

![Hyprrust bar with the Bluetooth panel open](assets/screenshot.png)

## Documentation

- [Goals](docs/goals.md)
- [Architecture](docs/architecture.md)
- [Blueprint](docs/blueprint.md)
- [Roadmap](docs/roadmap.md)
- [Configuration](docs/configuration.md)
- [Prototype history](docs/history.md)

## Features

- Configurable layer-shell bar with workspace, focused window, clock, CPU,
  RAM, temperature, storage, battery, Bluetooth, and notification modules.
- TOML geometry, typography, colors, module order, separators, and per-module
  overrides.
- Per-module pills with icons, padding, radius, borders, hover colors, and
  shared or nested group containers.
- Workspace pills with active/occupied/empty/urgent states, custom labels, and
  persistent workspace ranges.
- Multi-output bars with per-output workspace filtering and integer HiDPI
  scaling; optional `bar.outputs` name filter.
- Native `brightness` (sysfs, scroll to adjust), `network`
  (NetworkManager via D-Bus), and `audio`/`mic` (libpulse worker, also
  PipeWire) modules; Hyprland `submap` and `keyboard` layout modules, and
  an `idle` module toggling the Wayland idle inhibitor.
- Real notification state (hyprrust can own the notification server name,
  with a monitor-count fallback), MPRIS `media` module with `media:*`
  actions, and a StatusNotifier tray (`tray` module, IconPixmap icons).
- Generic `source` data (`sys.*`, `wm.*`, `exec:`, `static:`) drawn as labels,
  bars, or sparkline graphs, plus `custom` command modules.
- Pointer actions (`exec:`, `reload_config`, panel toggle, workspace switch) and
  `[[module.state]]` predicate styling.
- Theme variables via `[vars]`, and generic per-module popups (`bluetooth`,
  `exec:` command output, or static rows) with configurable shape, border,
  shadow, and animation. The Bluetooth device panel is the built-in default.
- Live config reload; a broken file keeps the last good bar.
- Event-driven Hyprland and D-Bus updates; no subprocesses for status.
- Single shared-memory renderer with no GPU stack.
- About `3.5MB` RSS, one idle thread, and no render loop while idle.

## Source layout

- `main.rs`: startup, config load, surface creation, teardown.
- `config.rs`: TOML schema, defaults, color parsing, validation.
- `actions.rs`: pointer action parsing and shell command execution.
- `runtime.rs`: event loop, periodic tick, config reload.
- `state.rs`: shared runtime state and shutdown signal.
- `wayland.rs`: registry, seat, pointer, layer, buffer dispatch.
- `panel.rs`: Bluetooth panel size, placement, open/close transitions.
- `render.rs`: frame commit gates and module data.
- `draw.rs`: bar/panel layout and pixel drawing.
- `content.rs`: module text formatting, metric values, icons, state rules.
- `text.rs`: swash shaping, styles, and raster cache.
- `dbus.rs`: nonblocking session-bus monitor and system-bus BlueZ client.
- `wire.rs`: minimal D-Bus message encoder and bounds-checked parser.
- `metrics.rs`: clock and system metrics from `/proc` and `/sys`.
- `hypr.rs`: Hyprland IPC workspace/window state.
- `bus.rs`: D-Bus transport (auth, framing, non-blocking I/O).
- `audio.rs`: libpulse worker thread for the audio module.
- `shm.rs`: shared-memory buffers.
- `layout.rs` constants (`BTN_LEFT` etc.) live in `state.rs`.

## Requirements

- A compositor with `zwlr_layer_shell_v1` support, such as Hyprland.
- Rust 1.89 or newer.
- A D-Bus session bus and BlueZ on the system bus for notifications and
  Bluetooth status.
- `libpulse.so.0` at runtime for the `audio` module (present on
  PulseAudio/PipeWire systems; the binary will not start without it).
- Cargo dependencies `fontdb`, `swash`, `libc`, `serde`, `toml`,
  `wayland-client`, and `wayland-protocols-wlr`. D-Bus is spoken directly over
  the bus sockets; there is no D-Bus crate.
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

## Configuration

Copy [`config.example.toml`](config.example.toml) to
`~/.config/hyprrust/config.toml` and edit it. `$HYPRRUST_CONFIG` and
`$XDG_CONFIG_HOME` are also honored. The full key reference is in
[docs/configuration.md](docs/configuration.md).

The file is checked on every event-loop tick, once per second with the default
modules. Valid edits apply live, including bar
size, edge, alignment, font, colors, module order, and panel layout. An invalid
file is rejected: the last good bar keeps running and a centered
`CONFIG ERROR` message appears until the file is fixed. Changing `bar.layer` needs a
restart because the protocol layer is fixed when the surface is created.

Modules are `[[module]]` blocks. Their file order is render order inside the
`left`, `center`, and `right` zones. Available types are `workspace`, `window`,
`clock`, `cpu`, `ram`, `temp`, `storage`, `battery`, `brightness`,
`bluetooth`, `notifications`, `network`, `audio`, `mic`, `media`, `tray`,
`submap`, `keyboard`, `idle`, `text`, `separator`, and `custom`. Each accepts its own
`format`, `color`, `size`, `weight`, `max_width`, `gap`, and `hide_if_missing`.

Modules can also style themselves as pills (`background`, `padding_x`,
`radius`, `border_*`, `icon`, `hover_*`), respond to pointer actions
(`on_click`, `on_right_click`, `on_middle_click`, `on_scroll_*`, `on_hover`),
and override styling with `[[module.state]]` predicates. A module can use a
generic `source` instead of a `type` and draw it as a `label`, `bar`, or
`graph`. Named `[[popup]]` tables can be attached to any module and show
Bluetooth devices, command output, or static rows. See
[the configuration guide](docs/configuration.md#modules) for the full schema.

## Layout

The defaults reproduce the original bar:

- A `1000x32` pill anchored to the top edge, centered horizontally, with a 6px
  top margin and 16px corner radius.
- The exclusive zone is `38` pixels (`32 + 6`), so tiled windows start below
  the pill instead of under it.
- The Bluetooth panel is a separate `Overlay` layer surface. Its height grows
  with the visible rows and its width follows the longest label, capped by
  `panel.max_width`.
- Both surfaces are transparent outside the drawn shapes.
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
- Far right: Bluetooth status (`BT ON`, `BT OFF`, or `BT --`) and notification
  count (`N 0`, `N 1`, etc.).
- Hover or click the rendered Bluetooth module to reveal connected device
  names. The panel follows that module when the layout changes; hiding all
  Bluetooth modules also hides the panel trigger.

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

1. **Load config.** `main` reads TOML from the first configured path, or uses
   defaults, then validates and resolves colors and the optional font file.
2. **Connect and discover.** It connects to the Wayland display, binds
   `wl_compositor`, `wl_shm`, `wl_seat`, and `zwlr_layer_shell_v1`, and verifies
   that the compositor advertises `ARGB8888`.
3. **Create the bar surface.** It creates a `wl_surface`, gives it a
   `zwlr_layer_surface_v1` role, and applies configured size, anchor, margins,
   layer, and exclusive zone.
4. **Create the panel surface.** A second `Overlay` layer surface is created
   and aligned with the first rendered Bluetooth module. It starts with the
   size needed for its text and is resized when the device list or config
   changes.
5. **Configure.** Each layer-shell handler acknowledges the serial, checks for
   a nonzero size, and allocates or replaces its shared-memory buffer.
6. **Event loop.** Each iteration dispatches pending Wayland events, checks the
   config modification time, advances the clock, metrics, and the cached
   Bluetooth snapshot on the tick, and picks up workspace updates from the
   Hyprland event socket. It redraws only when content changed, flushes
   requests, and polls the Wayland fd, both bus fds, and the Hyprland event fd
   until the next event or tick. Notification, BlueZ, and workspace traffic is
   read nonblocking on the main thread, bounded per wake.
7. **Render.** `draw_bar` resolves configured modules, measures them, places
   the three zones, paints text and separators, and records Bluetooth hit
   boxes. `draw_panel` paints configured rows. `maybe_render` attaches each
   buffer, damages the surface, and commits only when the compositor released
   the previous frame.
8. **Shut down.** `SIGTERM` and `SIGINT` set a flag, the loop exits normally,
   surfaces and buffers are destroyed, and the final requests are flushed
   before exit.

## Idle behavior

- No continuous rendering. The clock causes at most one redraw per second.
- The loop sleeps in `poll` until a Wayland event, a D-Bus message, or the next
  tick. Notifications and relevant BlueZ property changes wake it directly.
- Local benchmark on the tested machine: a 1.9MB stripped release binary,
  about 3.5MB idle RSS, and one idle thread. A CJK or emoji title scans system
  fonts once and raises RSS further for the rest of the process. CPU ticks per
  minute were not re-measured after these changes.

## Tests

```sh
cargo fmt --check
cargo test
cargo build --release
```

CI runs the same checks on every push and pull request.

Tests cover config defaults, the example file, partial overrides, unknown
fields, color parsing, value clamping, per-module style, module placement,
template filling, Bluetooth hit boxes, measured panel sizing, `/proc/meminfo`
parsing, percentage rounding, CPU deltas, targeted JSON string extraction,
Unicode label cleaning, Hyprland event application, clock formatting,
notification `replaces_id` parsing, text blending and clipping, BlueZ object
parsing, the D-Bus wire codec against captured reference messages, truncated
and hostile input, and split-message reassembly. One ignored test drives the
client against a private `dbus-daemon`; see `src/dbus.rs`.

## Current limitations

- Fractional scaling uses `wp_fractional_scale_v1` when the compositor
  offers it, otherwise integer `wl_output.scale`.
- Tray menus are a basic dbusmenu fetch (flat visible items, click to
  activate); nested/submenu layouts are flattened. Blur behind the bar
  is a Hyprland layerrule in your Hyprland config, not something hyprrust
  requests at runtime.
- Notifications: hyprrust becomes the notification server when it can own
  `org.freedesktop.Notifications` (tracked entries with expiry and close
  reasons); if another daemon owns the name it falls back to counting
  `Notify` calls in monitor mode.
- Bluetooth hover is a convenience behavior: hovering the Bluetooth module opens
  the panel and click and hover share the same open state.
- Groups share one pill between consecutive modules in the same zone, or wrap
  nested modules in a `type = "group"` container (up to 16 levels).
- One popup is open at a time. Popup `exec:` rows and `custom` commands run
  on worker threads with a 5 second deadline and a 64KiB output cap, so a
  slow or hanging command cannot freeze the bar.
- Battery expects a system-scope battery; device-scope batteries such as a
  wireless mouse are ignored.
- Window titles are capped at 64 characters, then truncated to a module's
  `max_width` when one is set.
- The bundled font is a 91KB Latin subset at weight 600. A glyph outside it
  scans system fonts once, which covers CJK and emoji but adds roughly 4.5MB
  RSS for the rest of the process. The raster and fitted-label caches are
  capped by entry count; when full they evict half their entries, not LRU-bounded.
- `fontdb` discovers and indexes system fonts; `swash` shapes and rasterizes
  them. Both stay in the binary because each library exposes a different
  part of the font pipeline.
- One thread runs at idle: the main event loop.
  D-Bus is handled by a purpose-built client in `wire.rs`/`dbus.rs`. It supports
  only SASL EXTERNAL over Unix sockets and the handful of calls the bar needs;
  it is tested against reference messages captured from libdbus, sd-bus and
  dbus-daemon, plus a hostile-input test, but it is not a general D-Bus library.
- Font discovery no longer reads `fonts.conf`, so extra font directories added
  there are not scanned. The standard font directories still are.
- A clock change reshapes bar text. Measured cost stays about 5 CPU ticks per
  minute with the default seconds clock.
- The JSON lookup is targeted, not a full parser.
- Clock uses local time.
- Bluetooth and notifications need a running session bus; Bluetooth also needs
  BlueZ on the system bus.

## License

Hyprrust is available under either the [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE) license, at your option. The bundled Google Sans
Flex subset keeps its [SIL Open Font License](assets/fonts/OFL.txt).
