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
  printf '%%lWS 1 %%ccpu %s%%r%s\n' "$(date +%H:%M)" "mem OK"
  sleep 1
done | hyprrust -g 0x32+0+0 -F '#d8dee9' -B '#111111' -f 16
```

The bar exits when stdin reaches EOF or hangs up, or when the compositor
closes the surface / disconnects. SIGTERM, SIGINT, SIGQUIT and SIGHUP also
shut it down cleanly. Usage errors exit 2; fatal startup errors (a missing
required Wayland global or shared-memory format) exit non-zero with a
message. Run it from your compositor autostart
behind whatever producer loop you like.

## Line protocol

Each line replaces the whole bar. `%l`, `%c`, and `%r` (or the lemonbar
spellings `%{l}`, `%{c}`, `%{r}`) switch to the left/center/right segment;
`%%` is a literal percent. Lines longer than 64 KiB are discarded.

- `%{F#rrggbb}` — foreground for following text (`%{F-}` = default `-F`)
- `%{B#rrggbb}` — background behind following text (`%{B-}` = bar background)
- `#RGB`, `#RRGGBB`, and `#AARRGGBB` (alpha first) colors are accepted.
  Other `%{...}` forms are parsed and ignored. There are no clickable
  areas. Control and bidi/zero-width characters from the producer are
  filtered out.

Example: `%lWS 1 %c%{F#ff0000}ALERT%{F-} ok%r%{B#224466}12:00`

## Flags

| Flag | Meaning |
| --- | --- |
| `-g WxH+X+Y` | Geometry. `W=0` spans the full width; `X`/`Y` are left/top margins. Default `0x32+0+0`. |
| `-F #color` | Default foreground (default `#f5f5f5`) |
| `-B #color` | Bar background (default `#111111`) |
| `-f px` | Font size in pixels (default `16`) |
| `-l layer` | `background` \| `bottom` \| `top` \| `overlay` (default `overlay`) |
| `-h`, `--help` | Print usage to stdout and exit 0 |

## Build

```sh
cargo build --release
cargo test
```

Dependencies: `wayland-client`, `wayland-protocols-wlr`, `swash`, `libc`.
Text uses the bundled Google Sans Flex subset (`assets/fonts/`, SIL OFL);
glyphs outside it render as the font's `.notdef` box. There is no system
font scan and no complex shaping: advances are per character, so scripts
that need shaping/kerning/ligatures are rendered approximately.

Platform: Linux with a Wayland compositor exposing `zwlr_layer_shell_v1`
and either `ARGB8888` or `XRGB8888` shared memory.

## Limitations (by design)

- Top edge only, one surface. No clicks, no keyboard.
- No config file, no live reload — restart with new flags.
- Full-width bars reserve the bar height plus top margin as an exclusive
  zone; fixed-width bars reserve nothing (a corner anchor cannot reserve).
- HiDPI is handled via the compositor's buffer scale; fractional scaling
  is left to the compositor.
- If the compositor socket is absent at startup, the bar waits and retries
  (throttled logging) instead of exiting into a respawn loop.

## License

Hyprrust is available under either the [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE) license, at your option. The bundled Google Sans
Flex subset keeps its [SIL Open Font License](assets/fonts/OFL.txt).
