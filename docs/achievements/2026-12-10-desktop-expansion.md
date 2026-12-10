# Achievement: Desktop expansion (2026-12-10)

One branch, six commits on top of the audit/maintainability work.
See CHANGELOG.md "Unreleased" for the user-facing list.

## What shipped

- **Refactors first:** `config/` directory (color/theme split),
  `bus.rs` transport split, generalized D-Bus pending-reply routing,
  richer `wire.rs` (method replies/signals, `a{sv}` reader, `Basic`
  extensions, pixmap arrays), demand-driven bus startup.
- **Hyprland:** submap + keyboard-layout tracking/modules,
  per-monitor workspace maps feeding per-output workspace pills.
- **Outputs:** `Vec<BarSurface>` — every `wl_output` gets its own
  bar/buffer/layout/hover; stable output ids survive hotplug;
  config `bar.outputs` filter; integer HiDPI via buffer scale with
  geometry scaled at measure time.
- **D-Bus features:** notification server (own name, tracked entries,
  expiry, `NotificationClosed`, monitor fallback), MPRIS media +
  `media:*` actions, NetworkManager network module, SNI tray host
  (IconPixmap, activate/scroll) — all signal-driven, no polling.
- **Brightness** from sysfs backlight; **audio** via libpulse on one
  worker thread (started only with an `audio` module).

## Cost

- Binary: 2.1 → 2.2 MB; dynamically links `libpulse.so.0` (present
  with PipeWire/PulseAudio). Dependency graph: 52 → 61 crates
  (libpulse-binding + build-time syn/num-traits).
- Idle: unchanged when new modules are unused (buses, matches, and
  the pulse thread start only on demand; audio thread exists only
  with an `audio` module).
- Tests: 75 → 79 passing, clippy/fmt clean, `cargo audit` clean
  before the libpulse addition.

## Deliberately deferred

- Fractional HiDPI (wp-fractional-scale/viewporter).
- Panel surface on the trigger's output (stays on the first output).
- Tray `IconName` theming (needs a PNG decoder) and dbusmenu popups.
- Blur is a Hyprland layerrule snippet, not runtime code.

## Process note

Per the new convention, every big achievement adds a CHANGELOG entry
and one of these docs in the same commit series.
