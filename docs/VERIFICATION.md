# Manual verification checklist (performed per release)

Run against the release binary with a config exercising each feature;
record results in the release notes or achievement doc.

- [ ] Single output, scale 1: bar renders, clock ticks, no CPU spin
      (`top` shows ~0% between ticks).
- [ ] Second output attached: bar appears on both, workspace pills are
      filtered per output, focus follows `focusedmon`.
- [ ] Scale 1.5 / 2 (integer and fractional): text crisp, panel sized
      correctly on the trigger output, and clicks land on the hovered
      module (hitboxes normalized by the full buffer scale).
- [ ] Bus kill: kill the session bus daemon; bar logs the disconnect,
      restart the daemon on the same address; bar reconnects within
      ~5 s without restart (notifications/media/tray resume).
- [ ] System bus kill: same for BlueZ/NetworkManager.
- [ ] Notifications: send via `notify-send`; count/details update;
      dismiss from the notifications popup; duplicate `replaces_id`
      updates in place. When another daemon owns
      `org.freedesktop.Notifications`, the bell count must read 0 (no
      passive badge for notifications we cannot list).
- [ ] Media: play media in a real player; title/artist/status update;
      `media:next` / `media:playpause` control it.
- [ ] Tray: a real StatusNotifier app shows its icon; left-click
      activates; right-click opens the menu; scroll forwards. Items
      registered before the bar started appear after a bar restart
      (watcher enumeration), including Qt/ayatana menus (e.g. Steam).
- [ ] Launcher: open via icon/IPC keybind; type with the physical
      keyboard (letters, digits, backspace); hover highlights; Enter
      and click launch; `Terminal=true` apps open in `$TERMINAL`.
- [ ] Vertical bar: panels clamp on-screen at the bottom; CONFIG
      ERROR wraps readably instead of truncating.
- [ ] Control center / calendar / OSD popups open from their modules
      and via `hyprrust toggle-popup <name>`.
- [ ] Network: toggle Wi-Fi via nmcli/NetworkManager UI; state/SSID/
      strength update without polling spikes.
- [ ] Audio: volume/mute scroll and clicks change the real sink;
      `pactl get-sink-volume` agrees.
- [ ] Hyprland extras: submap switch, layout switch, create/rename/
      destroy workspaces, monitor hotplug.
- [ ] Hostile inputs: `exec:sleep 60` and `exec:yes` modules time out
      at 5 s without freezing the bar; a malformed config shows
      `CONFIG ERROR` and keeps the last good bar running.
- [ ] Idle soak: leave running 24 h; RSS stable within ~1 MB of start,
      no zombie `sh` children (`ps` check).
