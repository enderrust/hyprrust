# Achievement: Serpantinum replacement features (2026-12-11)

Hyprrust takes over the session from Serpantinum/Quickshell (see
`ShellsInMinimalistRust/handoff.md` in the glue repo). New popup
sources, a wallpaper layer, a screenshot action, and the ownership
handoffs that a shell actually needs at cutover.

## Clipboard popup (`src/clipboard.rs`)

- `source = "clipboard"`: `cliphist list` populated on open by a
  worker thread (bounded by `max_clips`, default 50); Enter/click
  restores via `cliphist decode <id> | wl-copy`.
- No ingest in the bar: `wl-paste --watch cliphist store` runs as
  systemd user units (glue repo). No trigger module needed, so
  `hyprrust toggle-popup clipboard` works from a keybind alone.

## Network popup (`src/system.rs`, `src/wire.rs`)

- `source = "network"`: NM `RequestScan` + `GetAccessPoints` on
  open, per-AP `GetAll` fan-out (bounded), strongest AP per SSID.
- Open APs join via `ActivateConnection`; secured APs prompt for a
  password (masked, raw-case typing) and join via
  `AddAndActivateConnection` with hand-rolled `a{sa{sv}}` encoding.
  Dict wire layout matches libdbus/GDBus (length excludes
  post-length padding; empty dict = 8 zero bytes) — captured from
  gdbus on the wire after a malformed dict dropped the bus connection.
- AP security from `Flags` bits (current NM has no `WPAFlags`).

## Screenshot action (`src/actions.rs`)

- `screenshot`, `screenshot:edit`, `screenshot:full`,
  `screenshot:full-edit` pointer actions plus
  `hyprrust screenshot [--edit] [--full]` over IPC: grim (+ slurp
  region), optional satty edit, saved to
  `$XDG_PICTURES_DIR/Screenshots`, copied to the clipboard.

## Wallpaper layer (`src/wallpaper.rs`)

- `[wallpaper] path` (PNG via the hand-rolled decoder, JPEG via
  `zune-jpeg` + `zune-core`, the only new dependency), per-output
  `[[output]] wallpaper` override.
- Background layer `hyprrust-wallpaper`, explicit full-output size
  with negative margin over the bar's exclusive zone (anchor-all
  size-0 shrinks to the unreserved area). Fill-crop at decode, one
  frame per output, no retained original, atomic swap on reload.

## Ownership handoff (`src/session.rs`, `src/dbus.rs`)

- Queued `RequestName` grants arrive later via `NameAcquired` when
  the previous owner exits: claim `org.freedesktop.Notifications`
  (dropping the monitor fallback) and `org.kde.StatusNotifierWatcher`
  then, not just at startup.
- Watcher serving when owned: `RegisterStatusNotifierItem/Host`,
  `Properties.Get/GetAll`, registration broadcasts, unregister on
  name loss.
- `GetServerInformation` returns spec_version as a string (`ssss`);
  libnotify rejects `(ssssu)` outright ("Unexpected reply type").
- `CloseNotification` replies (empty) instead of hanging clients.

## Verification

- Gates: fmt/clippy/test (145 passing) + `hyprrust check` on
  example, rice, and live configs.
- Live: clipboard open/populate/activate round-trip; network list
  with secure flags + password prompt render; screenshot
  file+clipboard; wallpaper pixel-matched against source;
  cutover test (reserved zone 48 0 44 0 -> 48 0 0 0, hyprrust
  claims notifications + watcher, notify-send round-trips);
  hyprlock renders; SIGKILL restart clean; idle CPU ~0.15%
  of one core over 60 s with the 1 s tick, RSS ~33 MB
  (wallpaper frame included), PSS ~20 MB.
