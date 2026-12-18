# Hyprrust (skeleton edition)

A stdin-driven Wayland status bar — lemonbar for Wayland. It reads lines on
stdin and draws them. No config file, no D-Bus, no threads, no metrics
sampling: your producer owns all state, this only renders.

The full desktop shell built on this foundation (notifications, tray,
popups, wallpapers, Hyprland/MinRustWM backends) lives on the `shell`
branch. This branch is the bare skeleton to build from.

## Usage

```sh
while true; do
  printf '%lWS 1%ccpu %s%%r%s\n' "$(date +%H:%M)" "mem OK"
  sleep 1
done | hyprrust -g 0x32+0+0 -F #d8dee9 -B #111111 -f 16
```

The bar exits when stdin reaches EOF, like lemonbar. Run it from your
compositor autostart behind whatever producer loop you like.

## Line protocol

Each line replaces the whole bar. `%l`, `%c`, and `%r` switch to the
left/center/right segment; `%%` is a literal percent.

- `%{F#rrggbb}` — foreground for following text (`%{F-}` = default `-F`)
- `%{B#rrggbb}` — background behind following text (`%{B-}` = bar background)
- `#RGB`, `#RRGGBB`, and `#AARRGGBB` colors are accepted. Other `%{...}`
  forms are parsed and ignored. There are no clickable areas.

Example: `%lWS 1 %c%{F#ff0000}ALERT%{F-} ok%r%{B#224466}12:00`

## Flags

| Flag | Meaning |
| --- | --- |
| `-g WxH+X+Y` | Geometry. `W=0` spans the full width; `X`/`Y` are left/top margins. Default `0x32+0+0`. |
| `-F #color` | Default foreground (default `#f5f5f5`) |
| `-B #color` | Bar background (default `#111111`) |
| `-f px` | Font size in pixels (default `16`) |
| `-l layer` | `background` \| `bottom` \| `top` \| `overlay` (default `overlay`) |

## Build

```sh
cargo build --release
cargo test
```

Dependencies: `wayland-client`, `wayland-protocols-wlr`, `swash`, `libc`.
Text uses the bundled Google Sans Flex subset (`assets/fonts/`, SIL OFL);
glyphs outside it render as the font's `.notdef` box. There is no system
font scan.

## Limitations (by design)

- Top edge only, one surface. No clicks, no keyboard.
- No config file, no live reload — restart with new flags.
- The exclusive zone reserves the bar height plus top margin, so tiled
  windows start below the bar.
- If the compositor socket is absent at startup, the bar waits and retries
  (throttled logging) instead of exiting into a respawn loop.

## License

Hyprrust is available under either the [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE) license, at your option. The bundled Google Sans
Flex subset keeps its [SIL Open Font License](assets/fonts/OFL.txt).
