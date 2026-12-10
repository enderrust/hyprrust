# Media controls, OSDs, calendar, control center, VPN (v0.2.1)

Live-verified 2026-12-10 on the dev machine (single 1080p output).

## Shipped in 0.2.1

- **Media hover controls**: the media popup rows are now
  `[title, artist, status, "", Previous, Play/Pause, Next]`;
  `panel::popup_row_action` dispatches clicks and Enter.
  Verified: Play click resumed goosemusic.
- **Volume/brightness OSDs**: transient popups (1.4s deadline) on
  change, detected in the runtime tick. Required fixing the audio
  worker: subscription refreshes re-asked server info but never
  sink info (same-name guard), so external volume changes never
  reached the snapshot.
- **Calendar popup**: `source = "calendar"`, month grid with today
  bracketed, generated from localtime. Clock hover opens it;
  clicking the clock still toggles the dashboard.
- **Control center**: `source = "control"` popup with live rows
  (volume ±/mute, brightness ±, Wi-Fi, Bluetooth, idle inhibitor,
  notification DND). New actions `wifi:toggle` (NM
  WirelessEnabled), `bluetooth:toggle` (BlueZ Adapter1 Powered),
  `notifications:dnd` (monitor silent flag; count reads zero).
- **VPN indicator**: NetworkInfo.vpn from activated TUN/WireGuard
  devices (Mullvad reports Vpn=false in NM); lock row in the pill
  via the `network.vpn` source gate.
- **Brightness without sysfs write access**: falls back to logind
  `SetBrightness` (ssu). Session path resolves via
  $XDG_SESSION_ID, GetSessionByPID, then /run/systemd/sessions
  scan (user services sit outside session scope). Logind polkit
  still denies user-service callers; `packaging/90-hyprrust-
  backlight.rules` (uaccess) is the documented one-time install
  that makes direct sysfs writes work.

## Release

v0.2.1 tagged, GitHub release built on ubuntu-24.04 (glibc 2.39
baseline verified in the tarball), published to crates.io as
hyprrust-bar 0.2.1. AUR PKGBUILD/.SRCINFO bumped to 0.2.1;
the AUR push itself still waits on upstream account registration
being reopened.
