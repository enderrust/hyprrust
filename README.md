# hyprrust

A small status bar for Hyprland and MinRustWM. Written in Rust, draws its own pixels,
no GUI toolkit. Horizontal or vertical, any number of monitors.

![hyprrust vertical bar](assets/screenshot.png)

## Install

Build it:

```sh
git clone https://github.com/enderrust/hyprrust.git
cd hyprrust
cargo build --release
```

Copy the binary and the service file:

```sh
install -Dm755 target/release/hyprrust ~/.local/bin/hyprrust
install -Dm644 packaging/hyprrust.service ~/.config/systemd/user/hyprrust.service
systemctl --user daemon-reload
systemctl --user enable --now hyprrust.service
```

Or grab the tarball from the [releases page](https://github.com/enderrust/hyprrust/releases) and skip the build.

## Requirements

- A Wayland compositor with `zwlr_layer_shell_v1` (Hyprland works; MinRustWM works via its IPC backend).
- At runtime: `libpulse`, `libfreetype`, `libharfbuzz` and
  `libxkbcommon` — any normal desktop already has these.
- To build: Rust 1.89+ and those same libraries' dev packages
  (`libpulse-dev libfreetype-dev libharfbuzz-dev libxkbcommon-dev` on
  Debian/Ubuntu, equivalents elsewhere).

## Config

One TOML file. Start from the example:

```sh
mkdir -p ~/.config/hyprrust
cp config.example.toml ~/.config/hyprrust/config.toml
```

Edits reload live; a broken file is rejected and the old bar keeps running.
Check a config without starting the bar:

```sh
hyprrust check
hyprrust --preview bar.png   # render the bar to a PNG
```

There's also a ready-made rice in `examples/rice.toml` (copy it together
with `examples/widgets/`) if you want something that looks finished on
day one.

## What's in it

Workspaces and window title, clock, CPU/RAM/temp/storage/battery,
brightness, NetworkManager network, audio (also PipeWire), microphone,
media controls, Bluetooth panel, real notification server with
click-to-dismiss, system tray, idle inhibitor, keyboard layout,
submaps, GPU and CPU frequency, privacy indicators. Popups for
Bluetooth, notifications, media, calendar, a control-center dashboard,
volume/brightness OSDs, and an application launcher you can bind to a
key (`hyprrust toggle-popup launcher`). Horizontal or vertical bars,
multi-output, fractional scaling. Modules can be grouped into pills,
styled per state (`value < 20` turns red, that sort of thing), and
wired to clicks/scrolls.

Custom widgets are plain TOML files — rows of bindings with formats
and actions, no compiling:

```sh
hyprrust widget init scaffold ~/my-widget.toml
```

Then point a module at it with `widget = "my-widget.toml"`.

Anything else can be an `exec:` command module or action.

## Docs

- [Configuration reference](docs/configuration.md) — every key, module
  type, action and popup source.
- [Architecture](docs/architecture.md) — how it's put together and the
  resource budgets it tries to keep.
- [Examples](examples/) — a full rice config and widget templates.
- [Changelog](CHANGELOG.md)

## License

MIT or Apache-2.0, your choice. The bundled Google Sans Flex subset
(assets/fonts/) is under the SIL Open Font License (assets/fonts/OFL.txt).
