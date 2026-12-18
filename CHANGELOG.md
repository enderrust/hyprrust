# Changelog

## [Unreleased]

- Launcher rows now show each entry's app icon (from `.desktop`
  `Icon=`) in the panel thumbnail column. Full-color app icons keep
  their palette; achromatic/symbolic art is tinted with the panel
  item color.

- Module icons can now be files: `icon = "/path/to/icon.svg"` (or
  `~/icon.png`) or a themed name (`icon = "folder"`) renders as a
  tinted alpha-mask raster instead of a glyph. SVG files are
  rasterized at runtime by a built-in subset parser (path commands,
  rounded rect/circle/ellipse/polygon, viewBox, nested group
  transforms and style inheritance, fractional opacity, fill-rule,
  approximated strokes, basic `<use>`) at 4× supersampling, cached
  per pixel size; PNGs use their alpha channel. Definition-only
  subtrees are never painted; gradients paint flat, and text,
  filters, and dash patterns are ignored. Unresolved specs fall back
  to text glyphs.

- Panel reveal and toast/OSD entrances now animate with an easing
  curve (new `[panel]`/`[[popup]]` key `easing`: `linear`,
  `ease-out` default, `ease-in`, `ease-in-out`): panels ease their
  reveal clip; toasts/OSDs slide down and fade in over `animation_ms`.
  `animation_ms = 0` disables all of it (instant).

- Fix: `GetServerInformation` replies are now encoded as `ssss`
  (four separate strings). The previous array-encoded body did not
  match the signature, so dbus-broker dropped the session connection
  whenever a libnotify client called it first — notifications from
  such clients never arrived (and the bus reconnect-looped).
- Fix: transient Wayland IO classification now unwraps
  `WaylandError`/`DispatchError` directly. `WaylandError` exposes its
  io error via legacy `cause()`, not `source()`, so flush/dispatch
  `WouldBlock` under load was treated as fatal (restart loop).

- Notification toasts and volume/brightness OSDs now render on a
  dedicated transient surface (top-right, click to dismiss, destroyed
  on expiry) instead of the popup panel: they no longer open/close or
  get suppressed by popups. New `[panel]` key `toast_ms` (default
  5000) controls toast lifetime; toasts respect notification DND.
- New `dashboard` popup source: a fullscreen overview (date/time,
  calendar, recent notifications, now-playing, system status, and
  clickable control rows incl. delegated `power:lock`). Open with
  `hyprrust toggle-popup dashboard`; any popup can opt into
  fullscreen sizing with `fullscreen = true`.

- Fullscreen auto-hide now also covers games that fake fullscreen
  with a borderless floating window covering the output: the bar
  stays hidden through mode-switch resizes that drop Hyprland's
  fullscreen flag, and returns when the window is tiled again.
- `hyprrust toggle-popup` now retries for up to 3s waiting for
  the IPC socket, so keybinds pressed in the first seconds after
  boot (before the service binds) queue instead of failing.
- Startup no longer exits when the compositor socket is absent:
  the Wayland connect retries in-process (throttled logging,
  prompt SIGTERM exit), and transient WouldBlock errors from
  dispatch/flush/read under load no longer kill the bar — both
  previously turned session switching into a systemd restart
  loop burning CPU. Thumbnail decode worker runs at SCHED_IDLE.

- Wallpaper chooser gains clickable color swatch buttons
  (filter by average-color category, ring = all) above the list,
  and the panel scrolls with the mouse wheel / arrow keys when
  a list exceeds `max_rows`.

- PNG wallpaper decode now cover-crops during decode (fused
  unfilter+expand, no full-image intermediate copies), and
  chooser thumbnails decode visible entries first with retained
  pixels capped outside the current view.

- Fix: a second hyprrust instance no longer unlinks the running
  bar's IPC socket on bind (which silently killed every
  `toggle-popup` keybind until restart); bind now probes for a
  live owner and only replaces stale socket files.

- MinRustWM backend: on compositors without Hyprland IPC, workspace
  state comes from MinRustWM's socket (subscribe + queries) and
  workspace actions route through `minrustwm msg`. Per-output
  active-workspace queries and the layers query drive per-monitor
  maps and the wallpaper overlap-switch poll; the keyboard-layout
  query feeds layout modules. Wallpaper surfaces now use exclusive
  zone -1 (DontCare) so they cover the full output on
  Smithay-based compositors too.

- Wallpaper chooser gains `[video]` rows for video-type workshop
  items, played via mpvpaper (hardware decode) with the same
  overlap-switch mechanics as scenes; `[wallpaper] engine` now
  accepts a media file path as well as a workshop directory.

- Switching animated wallpapers no longer flashes the static
  fallback: the new engine launches on an alternate transient
  unit and the old one stops only after the new surface maps.
- Fix: fullscreen/maximized client-state mapping now matches
  Hyprland 0.57.2 (1 = maximized, 2 = fullscreen; previously
  inverted, which broke bar auto-hide), animated wallpaper pause
  evaluation no longer waits for Hyprland events (also evaluated
  on tick/config apply and cleared synchronously at startup),
  stopping a paused engine continues it before terminating so it
  cannot freeze on screen, and window move/pin/special-workspace
  events now resync the fullscreen maps.
- Animated wallpaper engine now launches with cost-trimming flags
  (`--silent --disable-particles --disable-parallax
  --disable-mouse --no-fullscreen-pause`; hyprrust is the only
  pauser) and is SIGSTOP-paused while every output is covered by
  a fullscreen/maximized window, resuming on uncover.

- Wallpaper chooser: type to search (query shown in the panel
  title), matching file/scene names, average-color categories
  (`red`, `blue`, `green`, ...), and kind (`live` / `static`).
  Thumbnails now decode incrementally for every entry on a worker
  thread and are cached across opens.
- Fix: picking an animated wallpaper no longer starts the engine
  twice (the chooser's own config write triggered a second
  stop+start on reload). Manual `[wallpaper] engine` edits now
  apply on reload; a bad engine path is a config error.
- Fix fullscreen auto-hide: maximized windows no longer count as
  fullscreen, fullscreen state resyncs when windows open/close/
  move workspaces, and per-monitor detection no longer misses a
  fullscreen window when another workspace's window is found
  first.
- Wallpaper chooser lists Wallpaper Engine workshop scenes
  (Steam app 431960, `[live]` rows with workshop titles)
  alongside static images. Picking one persists `[wallpaper]
  engine` and (re)launches `linux-wallpaperengine` as a transient
  user unit that survives bar restarts; picking a static image
  persists `[wallpaper] path`, clears `engine`, and stops the
  engine — switching no longer depends on whichever process
  happened to be running.

- Control center gains power rows: `lock`, `suspend`, `restart`,
  `shutdown`, `logoff` (new `power:*` actions; lock goes through
  `hyprlock`, the rest through logind/systemctl). They join
  `CONTROL_ROW_KEYS`, so configs can subset/reorder them via `rows`.
- New `hyprrust reload` CLI: asks the running bar over IPC to re-read
  its config (for a manual reload keybind; live reload otherwise).
- Wallpaper chooser rows now carry thumbnail previews (first 32
  entries decoded on a worker thread; placeholders until ready).
- Fix: popups opened from the keyboard/IPC no longer auto-close when
  pointer motion crosses the bar (pointer-leave deadline only applies
  to click/hover-opened popups).
- Fix: full-resolution image decode buffers (wallpaper frames and
  chooser thumbnails) are mmap-backed via `M_MMAP_THRESHOLD`, so a
  chooser open no longer strands ~100 MB in the glibc arena
  (measured 154 MB → 34 MB RSS over one open/close cycle).

## [0.5.0] - 2026-12-11

- New `clipboard` popup source: `cliphist` history populated on open
  (bounded by `max_clips`, default 50); Enter/click restores the entry
  via `cliphist decode | wl-copy`. Works from `hyprrust toggle-popup
  clipboard` with no trigger module.
- New `network` popup source: NetworkManager access points (strongest
  per SSID); open networks join directly, secured networks prompt for
  a password and join via `AddAndActivateConnection`.
- New `screenshot` pointer action and `hyprrust screenshot [--edit]
  [--full]` CLI: grim (+ slurp region), optional satty edit, saved to
  `$XDG_PICTURES_DIR/Screenshots` and copied to the clipboard.
- `[wallpaper] path`: static background layer per output (PNG via the
  hand-rolled decoder, JPEG via `zune-jpeg`), fill-cropped at decode,
  one frame per output, swapped live on reload; `[[output]] wallpaper`
  overrides per output.
- New `wallpaper` popup source: chooser over PNG/JPEG files
  (newest first, `wallpaper_dirs` configurable); picking one persists
  it to `[wallpaper] path` (validated before writing) and applies
  live. Keybind example: `hyprrust toggle-popup wallpaper`.
- `[bar] auto_hide_fullscreen`: hide the bar (releasing its exclusive
  zone) while a fullscreen window is active on its output.
- Notification/watcher ownership handoff: queued well-known-name
  grants (`NameAcquired`) claim `org.freedesktop.Notifications` and
  the StatusNotifierWatcher when the previous owner exits; the
  watcher is served when owned (item registration, properties,
  broadcasts). `GetServerInformation` spec_version is now a string,
  and `CloseNotification` replies properly.

## [0.4.0] - 2026-12-11

- Launcher typing is layout-correct: text comes from the compositor
  keymap via libxkbcommon (hand-written FFI, like libpulse), so DE
  and other layouts type what the keycap says. The hardcoded US
  table remains only as a no-keymap fallback.
- Fix clicks/panel anchoring at output scale > 1 (fractional or
  integer): hitboxes are now normalized by the full buffer scale,
  not just the supersample factor.
- Tray: items registered before the bar starts now appear (watcher
  enumeration at startup/reconnect); context menus parse correctly
  against real Qt/Steam replies.
- Fix malformed two-string D-Bus bodies (misaligned second string
  made the broker drop the connection): tray enumeration and the
  logind `SetBrightness` fallback both used concatenations.
- Notifications: when another daemon owns
  `org.freedesktop.Notifications`, no passive count is shown (it
  could not be backed by listable notifications and never decremented).
- `hyprrust --version` prints the version instead of launching the bar.
- Vertical bars wrap CONFIG ERROR text instead of truncating it.

## [0.3.1] - 2026-12-11

- Fix launcher/panel keyboard: wl_keyboard delivers raw evdev
  keycodes, but the handler assumed evdev+8 — every key typed the
  wrong character (a→u, s→i, d→o) and several keys did nothing.
  Digit keys 1–9 also never reached launcher search (shadowed by
  the notification-action arm).

## [0.3.0] - 2026-12-11

- Application launcher popup (`source = "launcher"`): scans XDG
  `.desktop` files, type-to-filter with ranked substring matching
  plus a fuzzy subsequence fallback, Enter/click launches directly.
  Rice gains a grid icon at the top of the bar.
- IPC keybinds: `hyprrust toggle-popup <name>` opens/closes a popup
  on the running bar via `$XDG_RUNTIME_DIR/hyprrust.sock`.
- Bluetooth toggle from the control center verified working (the
  earlier failure was a wrong ObjectManager path plus stale click
  calibration). Async property-set errors are now logged.
- Launcher usability: visible search header, hover-to-highlight,
  exclusive keyboard focus while open.
- Everything riceable: launcher prompt/placeholder/terminal/limits,
  OSD duration/bar/labels/titles, control-center row order and
  labels, and calendar month names are all config keys now.
- Service unit: dropped hardening directives that persist across
  execve and silently killed launched applications.
- Backlight udev rule now grants the `video` group (`chgrp video`,
  `0664`) instead of relying on uaccess, which cannot ACL sysfs files;
  join `video` and re-login for sysfs brightness writes.

## [0.2.1] - 2026-12-10
- Media hover card with clickable Previous/Play-Pause/Next rows;
  playback position from MPRIS Position/mpris:length.
- Transient volume and brightness OSDs on change.
- Calendar popup (hover the clock) with today highlighted.
- Control-center popup (dashboard source = control): volume,
  brightness, Wi-Fi, Bluetooth, idle inhibitor and notification
  DND toggles with live rows.
- Network icon reflects reality: wifi/ethernet/disconnected by
  NetworkManager state, plus a VPN lock indicator from tunnel
  device state.
- Brightness actions fall back to logind SetBrightness when sysfs
  is not user-writable (plus a uaccess udev rule in packaging/).
- Memory: fallback fonts open one face per family instead of every
  weight (32MB -> 16MB RSS in btop), heap trimmed after font scan.
- Fixes: widget rows infer kind from source (media/audio/network
  discovery), players enumerated at startup, vertical panel top
  clamped to screen, D-Bus dict parsing tolerates godbus array
  layout, audio worker refreshes snapshot on subscription events,
  xesam:title as plain string accepted.


## [0.2.0] - 2026-12-10
- Fractional HiDPI scaling via `wp_fractional_scale_v1` + viewporter when
  advertised (integer `wl_output.scale` otherwise).
- Popup panel now binds to the trigger module's output.
- `mic` audio-source module, `idle` inhibitor module, and brightness
  adjustment on scroll / via `brightness:up|down` actions.
- Notification actions: `ActionInvoked` for the default action on
  click-dismiss, plus a `source = "notifications"` popup list.
- Tray `IconName` PNG fallback and dbusmenu context menus
  (right-click a tray icon) with submenu navigation.
- Dependency slimming: hand-written libpulse/FreeType/HarfBuzz FFI
  and PNG decoding replace the binding/font crates (72 -> 37 crates,
  binary 2.4MB -> 1.5MB). See docs/achievements/2026-12-10-slim-benchmarks.md.
- D-Bus buses reconnect automatically after daemon restarts.
- Per-output `[[output]]` bar overrides, keyboard-focusable popups
  (arrows/Enter/Esc, digits for notification actions), `mic`, `idle`,
  `privacy`, `gpu`, and `cpufreq` modules.
- Configurable `[sensors]` paths, battery scope/device selection,
  and clock fallback text; window-title length is uncapped unless
  `max_chars` is set.


### Added
- Multi-output bars: one bar per `wl_output`, optional `bar.outputs`
  name filter, per-output workspace filtering, integer HiDPI scaling
  via `wl_output.scale` + `set_buffer_scale`.
- Hyprland submap and keyboard-layout modules (`submap`, `keyboard`,
  `source = "wm.submap"` / `"wm.layout"`).
- Brightness module from `/sys/class/backlight` (+ `sys.brightness`).
- Real notification state: hyprrust owns
  `org.freedesktop.Notifications` when available (tracked entries,
  expiry, `NotificationClosed`), monitor-count fallback otherwise;
  `{latest}` placeholder.
- MPRIS media module + `media:*` actions.
- NetworkManager network module (event-driven over the system bus).
- Audio module via libpulse on a worker thread (also serves
  PipeWire's `pipewire-pulse`); `audio:up|down|mute` actions and
  scroll control. Binary now dynamically links `libpulse.so.0`.
- System tray host (StatusNotifierItem): `IconPixmap` icons,
  click-to-activate, scroll forwarding.
- Demand-driven D-Bus: buses/match rules start only when a configured
  module needs them.

### Changed
- `config.rs` split into `config/{mod,color,theme}.rs`; D-Bus
  transport split into `bus.rs`; Hyprland IPC split into `hypr.rs`;
  module text formatting split into `content.rs`.
- `State` groups workspace/command fields into sub-structs.
- `toml` downgraded 0.9 → 0.8 (single `winnow`).

### Notes / limitations (as of 0.2.0 — superseded since)
- Fractional HiDPI scaling measured not implemented then; fractional
  scales shipped later and hitbox normalization completed in 0.4.0.
- The popup panel surface stayed on the first output then; it now
  binds to the trigger module's output.
- Tray `IconName` theming was deferred then (pixmap icons shipped);
  dbusmenu popups shipped later. Blur is a Hyprland layerrule (see
  config.example.toml), not a protocol.
