# Changelog

## [Unreleased]

### Added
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

## [0.2.0] - 2026-12-10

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

### Notes / limitations
- Fractional HiDPI scaling is not implemented (integer scales only).
- The popup panel surface stays on the first output.
- Tray `IconName` theming and dbusmenu popups are deferred; blur is a
  Hyprland layerrule (see config.example.toml), not a protocol.
