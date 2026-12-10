# Achievement: Full-freedom sweep (2026-12-10)

## De-hardcoded
- `[sensors]` config for thermal/power/backlight/drm/proc/cpufreq paths.
- Battery scope/device selection; brightness/gpu device selection.
- Clock fallback text configurable; window-title 64-char cap removed
  (`max_chars` only when set).

## Dependencies
- Hand-rolled PNG decoder on `miniz_oxide` (bounded inflate) replaces
  the `png` crate: 72 -> 64 crates, duplicate miniz gone. `syn` 2/3
  remain build-time-only via libpulse-binding/serde-derive.
  `libpulse-binding` kept deliberately (dynamic link only; a raw
  PulseAudio-protocol client was judged higher-risk than the dep).

## Structure
- `State` sub-structs: PanelState, InputState (+ Workspace/Command).
- `dbus.rs` split: `system.rs` (BlueZ/NM), `session.rs` (notif/media/tray).
- `draw.rs` split: `layout.rs` (group tree), `paint.rs` (primitives),
  `content.rs` (formatting) from the earlier refactor.

## Gaps closed
- Per-output `[[output]]` bar overrides (merged config per bar).
- Keyboard-focusable popups with selection highlight.
- Tray dbusmenu nesting (fetch submenus, `..` back row).
- Notification action keys (digits) + click-dismiss with `default`.
- Privacy (camera-in-use /proc scan + mic snapshot), GPU busy %,
  CPU frequency modules.
