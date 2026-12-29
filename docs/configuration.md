# Configuration

Hyprrust reads one TOML file. Missing fields keep their defaults. A missing
file or a field absent from it leaves the default bar unchanged.

## File location

The first path that is set wins:

1. `$HYPRRUST_CONFIG`
2. `$XDG_CONFIG_HOME/hyprrust/config.toml`
3. `~/.config/hyprrust/config.toml`

Start from [`config.example.toml`](../config.example.toml), which shows
every default value (this document is the complete key reference).

## Reloading

The file is checked once per second while the bar runs.

- A valid change is applied without a restart.
- A broken file is rejected. The last working config keeps running and a centered
  `CONFIG ERROR` message appears until the file is fixed.
- `bar.layer` is selected when the layer surface is created, so changing it
  needs a restart. Every other value reloads live.
- A resized bar waits for the compositor's configure before drawing again.

## Bar

`[bar]` controls the surface and its default spacing.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `width` | integer | `1000` | Bar width in pixels (thickness on vertical bars) |
| `height` | integer | `32` | Bar height in pixels (length on vertical bars) |
| `position` | `top` / `bottom` / `left` / `right` | `top` | Screen edge; `left`/`right` render a native vertical bar |
| `align` | `left` / `center` / `right` | `center` | Placement along that edge (along the bar on vertical bars) |
| `outputs` | array | all | Output names to draw on (e.g. `["HDMI-A-1"]`); unset means every output |
| `margin_x` | integer | `0` | Horizontal gap from the aligned edge |
| `margin_y` | integer | `6` | Gap from the screen edge |
| `padding` | integer | `12` | Inset before the first and after the last module |
| `gap` | integer | `8` | Default space between modules |
| `radius` | integer | `16` | Corner radius, clamped to half the height |
| `layer` | `background` / `bottom` / `top` / `overlay` | `overlay` | Layer-shell layer; restart needed |
| `exclusive_zone` | integer | `38` | Reserved screen space; `0` reserves nothing |
| `background` | color | `#1b1f25` | Bar fill |
| `border_width` | integer | `0` | Border thickness |
| `border_color` | color | `#00000000` | Border color |
| `supersample` | integer (1-4) | `1` | Rasterize bar buffers at this multiple of the output scale; the compositor downscales, which smooths edges on 1x displays. Costs more per redraw, nothing at idle |
| `auto_hide_fullscreen` | bool | `false` | Hide the bar (and release its exclusive zone) while a fullscreen window is active on its output. Floating windows covering the whole output (games faking fullscreen) count too, and stay hidden through resize/mode wobbles until tiled again |

The tested Hyprland version needs `overlay` for the bar to receive pointer
input.

## Wallpaper

`[wallpaper]` draws one static background image per output on a
background layer (namespace `hyprrust-wallpaper`, no exclusive zone,
no input). PNG and JPEG are supported; the image is center-cropped
to fill the output at load time and one frame per output is kept.
Changing the path swaps frames live on reload. An animated
Wallpaper Engine scene can be picked in the chooser (below): it is
stored in `engine`, (re)launched via `linux-wallpaperengine` as a
transient user unit that survives bar restarts and relaunches at
bar startup, while `path` remains the static fallback drawn
underneath it. Picking a static image clears `engine` and stops
the engine, so the two never fight over the screen. The engine is
launched muted with particles/parallax/mouse interaction disabled
(cost trimming; scenes built around those features fall back to
their base layer), and hyprrust SIGSTOP-pauses it while every
output is covered by a fullscreen or maximized window, resuming
automatically when uncovered.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `path` | string | unset | Static image file; relative to the config directory, `~/` expands. A missing file is a config error. |
| `engine` | string | empty | Moving wallpaper last picked in the chooser: a Wallpaper Engine workshop directory (played by `linux-wallpaperengine`) or a media file (`.mp4`/`.webm`/`.mov`/`.mkv`/`.gif`, played by `mpvpaper`); empty means no moving wallpaper. Managed by the chooser, but manual edits apply on reload too (set = launch, empty = stop). A nonexistent path is a config error. |

Per-output overrides use `wallpaper =` inside `[[output]]` (empty
string disables wallpaper on that output).

```toml
[wallpaper]
path = "~/Pictures/Wallpapers/photo.jpg"
```

## Font

`[font]` sets the base style. Modules can override size and weight.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `family` | string | `Google Sans Flex` | Font family used for shaping |
| `path` | string | empty | Optional font file loaded directly; `~/` is expanded |
| `size` | float | `20.0` | Text size in pixels |
| `line_height` | float | `24.0` | Line box in pixels |
| `weight` | integer | `600` | Font weight, `1..1000` |
| `clock_fallback` | string | `"--:--:--"` | Shown when the clock format fails to produce output |

A custom `path` avoids loading system fonts at startup. Missing glyphs still
trigger one system font scan, so CJK and emoji keep working. The `family` must
match the name inside the font file.

## Modules

`[[module]]` blocks are rendered in file order inside their zone. Delete a
block to remove the module.

| Key | Type | Meaning |
| --- | --- | --- |
| `zone` | `left` / `center` / `right` | Required at top level; nested modules inherit it |
| `type` | module type | Optional when `source` is set |
| `format` | string | Text template; keys depend on the type |
| `color` | color | Text or separator color |
| `size` | float | Size override |
| `weight` | integer | Weight override |
| `family` | string | Font family override |
| `uppercase` | bool | Uppercase the rendered text (default depends on the type) |
| `max_chars` | integer | Cap rendered text length |
| `device` | string | Hardware device for battery/brightness/gpu modules |
| `battery_scope` | `system` / `device` / `any` | Battery scope filter |
| `max_width` | integer | Truncate with `…` at this width |
| `hide_if_missing` | bool | Omit the module when its data is unavailable |
| `gap` | integer | Space before this module; defaults to `bar.gap` |
| `width` | integer | Separator width, or bar/graph width |
| `height` | integer | Separator height |
| `text` | string | Literal text for the `text` type |
| `source` | string | Generic data source; see below |
| `render` | `label` / `bar` / `graph` / `circle` | How the value is drawn |
| `bar_height` | integer | Minimum pill height |
| `group` | string | Consecutive modules with the same group share one pill |
| `inner_gap` | integer | Spacing between nested modules in a group container |
| `modules` | array of tables | Nested modules of a `group` container |
| `popup` | string | Named popup opened by clicking this module |
| `popup_hover` | bool | Open the popup on hover; defaults to true for Bluetooth |
| `hover_delay_ms` | integer | Delay before a hover-opened popup opens |
| `step` | integer | Scroll adjustment step (percent) for audio/mic/brightness |

### Pill styling

Each module can draw its own pill behind its text:

| Key | Type | Meaning |
| --- | --- | --- |
| `background` | color | Pill fill |
| `hover_background` | color | Fill while the pointer is over the module |
| `hover_color` | color | Text/icon color while hovered |
| `padding_x`, `padding_y` | integer | Inner spacing inside the pill |
| `radius` | integer | Pill corner radius |
| `border_width` | integer | Pill border thickness |
| `border_color` | color | Pill border color |
| `icon` | string | Icon prefix drawn before the text; `{value}` is substituted. A file path (`/path/icon.svg`, `~/icon.png`) or themed icon name (`folder`, `network-wifi-symbolic`) renders as a tinted raster icon instead of text (see below) |
| `icon_color` | color | Icon color; defaults to the text color |
| `icon_levels` | array | Icon ramp selected by `value / 10`, for example 11 battery glyphs |

Icon files: `icon` (and state-rule icon swaps) may name an SVG/PNG file
by path, or an icon-theme name. Names search the usual icon roots
(`$XDG_DATA_HOME/icons`, `$XDG_DATA_DIRS/icons`, `~/.icons`, pixmaps),
preferring `-symbolic.svg`, then `.svg` (scalable and fixed-size dirs,
Papirus layout included), then `.png`. Files become monochrome alpha
masks cached per pixel size and tinted with `icon_color` - recoloring
and state swaps apply. SVG support is a fill-only subset (`<path>`
commands, `<rect>`, `<circle>`, `<ellipse>`, `viewBox`, element
`transform`, `fill-rule`; no strokes/gradients/text), rasterized at 4×
supersampling. Anything unresolved falls back to drawing the string as
text, so glyph icons are unaffected. Single-character icons are always
treated as glyphs.

### Data sources and renderers

Instead of a built-in `type`, a module can name a `source` and leave `type`
out:

| Source | Value |
| --- | --- |
| `sys.cpu`, `sys.ram`, `sys.temp`, `sys.storage`, `sys.battery`, `sys.brightness`, `sys.gpu`, `sys.cpu_freq` | Live system metric |
| `wm.workspace`, `wm.title`, `wm.class` | Hyprland workspace and focused window |
| `clock` | Formatted with the module's `strftime` format |
| `audio.volume`, `audio.muted`, `mic.volume`, `mic.muted` | Audio state (`{value}`/`{volume}`, `{muted}`, `{state}`) |
| `network.state`, `network.interface`, `network.ssid`, `network.strength`, `network.vpn` | NetworkManager state |
| `media.title`, `media.artist`, `media.status`, `media.position` | MPRIS player state |
| `notifications.count`, `notifications.latest` | Notification state |
| `keyboard.layout` | Active keyboard layout (`{layout}`) |
| `bluetooth.state` | Adapter power state |
| `privacy.camera`, `privacy.microphone` | Privacy indicators |
| `exec:<command>` | First non-empty line of a shell command, refreshed every `interval` seconds |
| `static:<text>` | Fixed text |

Bus-backed sources (`audio.*`, `media.*`, `network.*`, ...) also start
their worker when used via `source` alone - no matching `type` needed.

`render` chooses the presentation:

- `label` (default) draws the formatted text.
- `bar` draws a horizontal fill at `value%` across `width` pixels.
- `graph` draws a sparkline of the recent history for system metrics.
- `circle` draws a progress ring sized to the run box with the icon centered.

```toml
[[module]]
zone = "right"
source = "sys.cpu"
render = "bar"
width = 80
icon = ""
```

### Custom command modules

`type = "custom"` (or any module with `command`) runs a shell command and
shows its first output line. `interval` sets the refresh period in seconds
(default `30`). Commands run through `sh -c` on the main process.

```toml
[[module]]
zone = "right"
type = "custom"
command = "date +%H:%M"
interval = 10
```

### Workspace pills

A `workspace` module switches to one pill per workspace when any of the
workspace-specific fields below are present. This gives per-workspace colors
and labels:

| Key | Type | Meaning |
| --- | --- | --- |
| `persistent` | bool | Always show `1..workspace_count`, even while empty |
| `workspace_count` | integer | Number of persistent workspaces |
| `labels` | table | Map a workspace name to a display label, e.g. `{ "1" = "一" }` |
| `active_color` / `active_background` | color | Focused workspace |
| `occupied_color` / `occupied_background` | color | Workspace with windows |
| `empty_color` / `empty_background` | color | Existing but empty workspace |
| `urgent_color` / `urgent_background` | color | Workspace that signalled urgency |
| `active_width` | integer | Extra width added to the active pill |

```toml
[[module]]
zone = "left"
type = "workspace"
format = "{name}"
persistent = true
workspace_count = 5
labels = { "1" = "", "2" = "" }
active_background = "#cba6f7"
active_color = "#1e1e2e"
radius = 8
padding_x = 8
```

### Pointer actions

| Key | Runs when |
| --- | --- |
| `on_click` | Left click |
| `on_right_click` | Right click |
| `on_middle_click` | Middle click |
| `on_scroll_up` / `on_scroll_down` | Scroll wheel over the module |
| `on_hover` | Pointer first enters the module |

An action is one of:

- `exec:<command>` or a raw shell command, run through `sh -c`.
- `reload_config` re-reads the config file.
- `toggle_popup:<name>` opens or closes the named popup.
- `workspace:next` / `workspace:prev` dispatch through `hyprctl`.
- `media:play|pause|playpause|toggle|stop|next|previous|prev` control the MPRIS player.
- `audio:up` / `audio:down` / `audio:mute` and `mic:up` / `mic:down` /
  `mic:mute` adjust volume via the audio worker. Scrolling on `audio`,
  `mic`, and `brightness` modules adjusts them natively (module `step`
  percent at a time). Adjustments clamp at the top-level `max_volume`
  percent (default `100`, range 100-150).
- `wifi:toggle`, `bluetooth:toggle`, `notifications:dnd` toggle radios
  and notification silent mode (used by the control center popup).
- `brightness:up` / `brightness:down` adjust backlight via sysfs, falling
  back to logind `SetBrightness` when the sysfs file is not writable. If
  neither works (typical with a systemd user service, which is outside any
  logind session scope), install `packaging/90-hyprrust-backlight.rules`
  to `/etc/udev/rules.d/` once and reload udev rules - it grants the
  backlight file to the `video` group (`chgrp video`, `0664`; uaccess
  ACLs do not apply to sysfs files), so add yourself to `video` and
  re-login.
- `idle:toggle` toggles the Wayland idle inhibitor (also the default
  left-click behavior of the `idle` module).
- `screenshot`, `screenshot:edit`, `screenshot:full`,
  `screenshot:full-edit` capture with `grim` (region via `slurp`, or
  full screen), optionally open the result in `satty`, save to
  `$XDG_PICTURES_DIR/Screenshots` (default `~/Pictures/Screenshots`),
  and copy it to the clipboard. Also reachable from keybinds via
  `hyprrust screenshot [--edit] [--full]`.
- `power:lock` runs `hyprlock` (no-op when already locked),
  `power:suspend` / `power:restart` / `power:shutdown` call
  `systemctl suspend` / `reboot` / `poweroff`, and `power:logoff`
  runs `loginctl terminate-user $USER`. These are fixed commands
  with no user input; the control center's `lock` / `suspend` /
  `restart` / `shutdown` / `logoff` rows invoke them. Locking
  before suspend is hypridle's job when it runs (`before_sleep_cmd`),
  not the bar's.

Built-in module types include `brightness`, `network`, `audio`, `mic`,
`media`, `tray`, `submap`, `keyboard`, `idle`, `privacy`, `gpu`, and
`cpufreq` alongside the original set. A popup can use
`source = "notifications"` to list live notification entries (click
dismisses); right-clicking a `tray` icon opens its menu. Popups are
keyboard-focusable: arrows move, Enter activates, digits 1-9 invoke
notification actions, Esc closes.

Per-output overrides use `[[output]]` blocks with `name` plus any of:
`width`, `height`, `position`, `align`, `margin_x`, `margin_y`, `padding`,
`gap`, `radius`, `exclusive_zone`, `background`, `border_width`,
`border_color`, `wallpaper` (other `[bar]` keys such as `layer`/`supersample` are not
per-output and are rejected). Sensor roots live in `[sensors]`
(`thermal_dir`, `power_supply_dir`, `backlight_dir`, `drm_dir`,
`proc_stat`, `proc_meminfo`, `cpu_freq_path`). Battery modules accept
`device =` (power-supply name, e.g. `BAT1`) and
`battery_scope = "system"|"device"|"any"`; brightness and gpu modules
accept `device =` too (backlight or DRM card name), and backlight
actions (`brightness:up/down`, scroll) honor it.

```toml
[[module]]
zone = "right"
type = "clock"
on_click = "toggle_popup:bluetooth"
on_right_click = "exec:notify-send hello"
on_scroll_up = "workspace:prev"
on_scroll_down = "workspace:next"
```

### State rules

`[[module.state]]` overrides styling when a predicate matches. Rules apply in
file order and the last match wins.

```toml
[[module]]
zone = "right"
type = "battery"
format = "B{value}"

[[module.state]]
when = "value < 15"
color = "#f38ba8"

[[module.state]]
when = "value >= 95"
color = "#a6e3a1"
```

Predicates compare `value` (`<`, `<=`, `>`, `>=`, `==`, `!=`) or named values
with `==`, `!=`, and `*=` (contains): Bluetooth `state` (`on`/`off`),
network `state`/`interface`/`ssid`/`strength`, and media
`state`/`title`/`artist`/`player`. Rules may set `color`, `background`,
`border_color`, and `icon` - the last swaps the module's icon glyph while
the rule matches (the example rice uses it for wifi/ethernet/disconnected
network icons).

### Popups

Any module can open a named popup. A popup reuses every `[panel]` key for
layout and colors (`title`, `format`, `padding_x`, `max_rows`, `radius`,
`shadow_*`, `animation_ms`, and so on), plus these keys:

| Key | Type | Meaning |
| --- | --- | --- |
| `name` | string | Name referenced by a module's `popup` or `toggle_popup:<name>` |
| `source` | string | `bluetooth`, `exec:<command>`, `static`, `notifications`, `media` (now-playing card), `volume`/`brightness` (OSDs), `calendar`, `control` (toggles), `launcher` (application search), `clipboard` (cliphist history), `network` (Wi-Fi access points), `wallpaper` (image chooser), or `dashboard` (fullscreen overview) |
| `interval` | integer | `exec:` refresh period in seconds; default `30` |
| `lines` | array | Rows for `source = "static"`; label templates (aligned with `rows`, `{value}` = live value) for `control`; 12 month names + optional weekday header for `calendar` |
| `rows` | array | `control` only: row keys in display order (any subset/order): `volume`, `volume-down`, `volume-up`, `brightness`, `brightness-down`, `brightness-up`, `wifi`, `bluetooth`, `idle`, `notifications`, `lock`, `suspend`, `restart`, `shutdown`, `logoff` (the last five run the matching `power:*` actions) |
| `terminal` | string | `launcher` only: program for `Terminal=true` entries (e.g. `"kitty -e"`); unset uses `$TERMINAL`, then the first terminal on PATH |
| `search_prompt` | string | `launcher` only: search-header prefix; default `"> "` |
| `search_placeholder` | string | `launcher` only: header text when the query is empty; default `"type to search"` |
| `max_apps` | integer | `launcher` only: catalogue cap; default `512` |
| `rescan_secs` | integer | `launcher` only: catalogue rescan age in seconds; default `30` |
| `max_query_chars` | integer | `launcher` only: query length cap; default `64` |
| `terminal_template` | string | `launcher` only: shell template for `Terminal=true` entries; `{cmd}` is the quoted argv (e.g. `"wezterm start {cmd}"`) |
| `max_clips` | integer | `clipboard` only: history entries kept; default `50`, clamped 1-500 |
| `week_start` | string | `calendar` only: `"monday"` (default) or `"sunday"` |
| `today_format` | string | `calendar` only: today marker template; `{day}` is the day number (default `"[{day}]"`) |

`format` supports `{name}`, `{line}`, and the 1-based `{index}`. `exec:` output
is split into one row per non-empty line. One popup is open at a time and it
follows the module that opened it. The built-in `bluetooth` popup falls back to
the `[panel]` table, so existing configs are unchanged.

```toml
[[popup]]
name = "calendar"
source = "exec:cal"
title = "CALENDAR"
format = "{line}"
interval = 60
max_rows = 8
animation_ms = 120

[[module]]
zone = "center"
type = "clock"
popup = "calendar"
```

The `launcher` source scans XDG `applications` directories (first directory
wins per `.desktop` filename, `NoDisplay`/`Hidden` skipped). It opens with
exclusive keyboard focus: just start typing. The first row is the search
header (`search_prompt` + query, or the placeholder when empty); typing
filters by name prefix, then word prefix, then substring over
name/GenericName/Keywords. Hovering a row highlights it; Enter or a click
launches it directly (field codes stripped, `Terminal=true` goes through
the `terminal` key, `$TERMINAL`, or the first terminal on PATH). Arrow
keys move the selection, Backspace edits, Esc closes. Give it `max_rows`
of 12 or more. The built-in name `launcher` works without defining a popup.
Rows show each entry's `.desktop` `Icon=` (themed name or path) as a
monochrome thumbnail tinted with the panel item color when it resolves
through the icon mask cache; unresolved icons leave the column blank.

The `clipboard` source lists `cliphist` history (populated on open,
`max_clips` rows). Enter or click restores that entry to the
clipboard (`cliphist decode <id> | wl-copy`) and closes. Ingest is
external: run `wl-paste --watch cliphist store` yourself (one-shot
watchers, e.g. a session service). The built-in name `clipboard`
works without defining a popup and needs no trigger module, so
`hyprrust toggle-popup clipboard` works from a keybind alone. Give
it `max_rows` of 12 or more if you want more than the default rows.

The `network` source lists NetworkManager access points (strongest
per SSID). Enter or click on an open network joins it; on a secured
network it opens a masked password prompt (type, Enter submits,
Esc cancels). The built-in name `network` works without defining a
popup and needs no trigger module.

The `wallpaper` source is a wallpaper chooser: it lists animated
Wallpaper Engine workshop scenes first (`~/.local/share/Steam/steamapps/workshop/content/431960`,
shown with a `[live]` prefix and their workshop title; video-type
workshop items appear as `[video]` rows pointing at their media
file and play through `mpvpaper` when picked - install `mpvpaper`
(AUR `mpvpaper-git`) for those), then
PNG/JPEG files from `wallpaper_dirs` (default: the current
wallpaper's directory, else `~/Pictures/Wallpapers`), newest first.
Color swatch buttons above the list filter by average-color
category (ring = all). Just start typing to search - the panel title shows the query and
matching is case-insensitive over the file/scene name, the entry's
average-color category (`red`, `orange`, `yellow`, `green`,
`cyan`, `blue`, `purple`, `pink`, `brown`, `grey`, `white`,
`black`), and the kind (`live`/`animated`/`moving` vs `static`).
Each row carries a thumbnail preview decoded on a worker thread
after open (large images take a few seconds, shown as a muted
placeholder until ready; decoded thumbnails are cached across
opens). Enter or click applies the choice immediately (validated
before writing): a static image is persisted to `[wallpaper] path`
and stops any running moving-wallpaper player; a `[live]` scene
or `[video]` file is persisted to `[wallpaper] engine` and
(re)launched (overlap switch on the alternate transient unit, so
the static fallback never flashes through), surviving
bar restarts. Mouse wheel over the panel scrolls long lists
(arrow keys move the selection and scroll to follow). The built-in name `wallpaper`
works without defining a popup and needs no trigger module, e.g.
`hyprctl dispatch`/`bind = SUPER, W, exec, hyprrust toggle-popup wallpaper`.

The `control` source builds toggle rows from live state. Its display
order and labels are configuration: `rows` picks keys in any order, and
`lines` templates (aligned with `rows`) replace labels, with `{value}`
holding the live value (`50%`, `On`, `muted`, ...). Defaults without
either key reproduce the canonical layout.

The `dashboard` source is a fullscreen overview surface: date/time,
the calendar month, recent notifications, now-playing, system status
(CPU/RAM/temp/disk/battery/brightness/network/volume), and the
canonical control rows (clickable/Enter-activatable like `control`,
including the delegated `power:lock` → `hyprlock` row - hyprrust never
implements its own lock/auth). It always opens fullscreen with
exclusive keyboard focus (Esc closes) and needs no trigger module:
`hyprrust toggle-popup dashboard` from a keybind works out of the box,
as does any `[[popup]]` with `source = "dashboard"` (its `lines`
supply calendar month names/weekday header like `calendar`).
Any popup can instead opt into fullscreen sizing with
`fullscreen = true`.

The `calendar` source accepts 12 month names in `lines` plus an optional
13th weekday-header line; English defaults otherwise.

Volume/brightness OSDs are popups named `volume`/`brightness` (built in
when undefined). Their duration, bar glyphs/cells, label formats, and
built-in titles come from the `[panel]` OSD keys below - or from a user
`[[popup]]` with the same name, like every other popup.

Notification toasts and volume/brightness OSDs share a dedicated
transient surface (top-right, below a horizontal bar), independent of
the popup panel: they appear without opening, closing, or being
blocked by a popup, take no keyboard focus, and are destroyed when
they expire (`toast_ms`, default 5000, for notifications; `osd_ms`
for OSDs) - click dismisses early. A toast shows for each newly
arrived notification (updates/replacements of an existing one do not
toast) unless notifications are muted (DND); the newest transient
replaces any showing one. Toast styling comes from the
`notifications` popup's panel when defined, else `[panel]`.

The `media` popup's first three rows (title/artist/status) can be
overridden with `lines` templates using `{title}`, `{artist}`,
`{status}`, `{player}`, `{position}`/`{percent}`; transport rows stay
fixed. The `notifications` popup's `format` accepts `{app}`,
`{summary}`, `{body}`, `{name}`/`{line}` (legacy combined label), and
`{index}`. The `calendar` popup accepts `week_start` and
`today_format` (see popup keys).

A module opens its popup on left click unless `on_click` is set. Bluetooth also
opens on hover by default; set `popup_hover = false` to require a click.
Any module can opt in with `popup_hover = true` (the media ring in the
example rice uses it for its now-playing card).

### Groups

Modules that are consecutive in the same zone and share a `group` name draw
behind one shared pill. Individual text and colors are kept.

```toml
[[module]]
zone = "left"
type = "workspace"
group = "left"

[[module]]
zone = "left"
type = "window"
group = "left"
```

For explicit styling, use a `group` container. It draws one pill around its
nested modules, which can themselves be group containers:

```toml
[[module]]
zone = "left"
type = "group"
background = "#232831"
radius = 10
padding_x = 8
padding_y = 2
inner_gap = 6

[[module.modules]]
type = "cpu"
format = "C{value}"

[[module.modules]]
type = "ram"
format = "R{value}"
```

Nested modules inherit the container's zone and do not draw their own pills.
The container accepts `background`, `hover_background`, `border_width`,
`border_color`, `radius`, `padding_x`, `padding_y`, and `inner_gap`. When a
style is omitted it falls back to the first nested module's pill. Nesting is
limited to 16 levels.

### Module types

| Type | Template keys | Notes |
| --- | --- | --- |
| `workspace` | `{name}`, `{title}`, `{class}` | Active workspace and focused window |
| `window` | `{title}`, `{class}` | Focused window only |
| `clock` | `strftime` pattern | For example `%H:%M:%S` or `%a %d %b` |
| `cpu` | `{value}` | Busy CPU percentage |
| `ram` | `{value}` | Used RAM percentage |
| `temp` | `{value}` | Hottest CPU temperature in °C |
| `storage` | `{value}` | Used space on `/` |
| `battery` | `{value}` | System battery percentage |
| `bluetooth` | `{state}` | `ON`, `OFF`, or `--` |
| `notifications` | `{count}` | Notifications seen this session |
| `text` | none | Literal `text` value |
| `separator` | none | A `width` × `height` rectangle |
| `custom` | `{output}` | First line of `command`, refreshed every `interval` seconds |
| `submap` | `{submap}` | Active Hyprland submap (hidden when none) |
| `keyboard` | `{layout}` | Active keyboard layout |
| `brightness` | `{value}` | Backlight brightness percentage |
| `network` | `{state}`, `{interface}`, `{ssid}`, `{strength}`, `{vpn}` | NetworkManager state and icon |
| `audio` / `mic` | `{value}`, `{muted}`, `{state}` | Sink/source volume and mute |
| `media` | `{title}`, `{artist}`, `{status}` | MPRIS player; hover popup with transport |
| `tray` | - | StatusNotifier icons; click activates, right-click opens menu |
| `idle` | `{state}` | Idle inhibitor state (click toggles) |
| `privacy` | `{camera}`, `{microphone}` | Camera/mic in-use indicators |
| `gpu` | `{value}` | AMD GPU busy percentage |
| `cpufreq` | `{value}` | CPU frequency in MHz |

A missing metric renders `--`, or disappears when `hide_if_missing = true`.
Any module can open a popup (`popup =`); the Bluetooth module is the
default trigger for the built-in `bluetooth` panel.

Clock modules are formatted independently, so several clocks with different
patterns are allowed.

## Panel

`[panel]` holds the shared popup panel defaults (also the legacy
Bluetooth panel when no `[[popup]]` redefines it). Every `[[popup]]`
accepts these keys individually.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `position` | `below` / `above` | `below` | Panel side |
| `offset_x` | integer | `0` | Horizontal offset from the Bluetooth module |
| `offset_y` | integer | `0` | Vertical offset from the edge |
| `padding_x` | integer | `12` | Horizontal text inset and outer padding |
| `padding_y` | integer | `8` | Vertical outer padding |
| `min_width` | integer | `228` | Smallest panel width |
| `max_width` | integer | `480` | Largest panel width |
| `max_rows` | integer | `4` | Maximum device rows |
| `title` | string | `BLUETOOTH DEVICES` | Heading; empty hides it |
| `empty` | string | `NO DEVICES` | Text when nothing is connected |
| `format` | string | `{name}` | Device row template |
| `title_gap` | integer | `2` | Space between title and rows |
| `row_gap` | integer | `2` | Space between rows |
| `background` | color | `#232830` | Panel fill |
| `title_color` | color | `#c8d2dc` | Heading color |
| `item_color` | color | `#b4bec8` | Device color |
| `muted_color` | color | `#8c96a0` | Empty text color |
| `radius` | integer | `0` | Panel corner radius |
| `border_width` | integer | `0` | Panel border thickness |
| `border_color` | color | `#00000000` | Panel border color |
| `shadow_size` | integer | `0` | Transparent margin used to paint a drop shadow |
| `shadow_color` | color | `#00000000` | Drop shadow color |
| `shadow_offset_y` | integer | `0` | Vertical shadow offset |
| `animation_ms` | integer | `320` | Open/close reveal duration; `0` disables it. Also the toast/OSD slide+fade-in duration |
| `easing` | string | `"ease-out"` | Reveal curve: `linear`, `ease-out`, `ease-in`, or `ease-in-out` (unknown values fall back to `ease-out`) |
| `osd_ms` | integer | `1400` | Volume/brightness OSD auto-close delay |
| `toast_ms` | integer | `5000` | Notification toast auto-close delay |
| `fullscreen` | boolean | `false` | Open this popup (or a `[[popup]]`) fullscreen; `dashboard` always does |
| `osd_bar` | string | `"█░"` | OSD bar glyphs: first char filled, second empty |
| `osd_bar_cells` | integer | `20` | OSD bar cell count |
| `osd_volume_format` | string | `"Volume {value}%"` | Volume OSD label template |
| `osd_muted_format` | string | `"Muted"` | Muted OSD label template |
| `osd_brightness_format` | string | `"Brightness {value}%"` | Brightness OSD label template |
| `volume_title` | string | `"Volume"` | Built-in volume OSD title |
| `brightness_title` | string | `"Brightness"` | Built-in brightness OSD title |
| `close_delay_ms` | integer | `180` | Pointer-leave grace before an open popup closes |
| `osd_anchor` | string | _empty_ | `"center"` centers built-in OSDs on the output |
| `font_size` | float | `0` (inherit) | Panel font size override in pixels |
| `selected_color` | color | `title_color` | Selected-row highlight color |

The panel width follows its longest visible line, capped by `max_width`. The
panel anchors to its trigger module (or the bar edge for built-in OSDs) and
follows it when the bar is resized, re-aligned, or reordered. On vertical
(left/right) bars the panel sits beside the bar; its top is clamped so the
whole panel stays on screen.

## Theme variables

`[vars]` defines named values that are substituted anywhere in the file as
`$name` before parsing. A token can stand in for a color, a number, or a
command. Unresolved tokens are left untouched so TOML reports a useful error.

```toml
[vars]
bg = "#1e1e2e"
accent = "#cba6f7"

[bar]
background = "$bg"

[[module]]
zone = "left"
type = "workspace"
active_background = "$accent"
```

## Colors

Colors accept:

- `#RGB`
- `#RRGGBB`
- `#RRGGBBAA`
- `transparent`

Alpha is non-premultiplied. Text uses the color's RGB and multiplies its alpha
into glyph coverage.

## Limits

- One bar per output on every attached output (filter with `outputs`).
  Fractional output scales are supported.
- Groups share a pill between consecutive modules or their own nested
  container. One named popup is open at a time.
- Unknown keys and module types are rejected, so a typo cannot silently change
  the bar.

## Widget files

A module can load a declarative widget file with `widget = "path.toml"`
(relative to the config file's directory). The host module becomes a
styled group pill; each `[[row]]` becomes a module inside it, reusing all
bindings (`sys.*`, `wm.*`, `clock`, `audio.*`, `mic.*`, `network.*`,
`media.*`, `notifications.*`, `keyboard.layout`, `bluetooth.state`,
`privacy.*`, `exec:`, `static:`), formats, state rules, and actions.
Rows accept the module keys above except container/command-specific ones
(`command`, `interval`, `labels`, `persistent`, workspace-pill colors,
`group`/`modules`/`inner_gap`) - unknown row keys are rejected.
With `hide_if_missing`, `audio.muted` / `mic.muted` rows only render
while muted, and `notifications.*` rows only while the count is
non-zero (the quickshell-style indicator behavior). Widget files share the
config's `[vars]` (their own `[vars]` wins on conflicts).

```toml
[[module]]
zone = "right"
type = "group"
widget = "widgets/system.toml"
background = "#17211b"
radius = 12
```

Starter templates live in `examples/widgets/` (`blank`, `scaffold`,
`prebuilt`). CLI helpers:

- `hyprrust widget init <blank|scaffold|prebuilt> <path>` - copy a template.
- `hyprrust check [config]` - validate config + widgets without Wayland.
- `hyprrust --version` - print the version.
- `hyprrust --preview <out.png> [config]` - render the bar offscreen to PNG.
- `hyprrust toggle-popup <name>` - tell the already-running bar to open
  a popup (or close it when already open) over a Unix socket in
  `$XDG_RUNTIME_DIR/hyprrust.sock` (override: `$HYPRRUST_IPC_SOCK`).
  For compositor keybinds, e.g. Hyprland:

  ```ini
  bind = SUPER, SPACE, exec, hyprrust toggle-popup launcher
  bind = SUPER, C, exec, hyprrust toggle-popup dashboard
  ```

- `hyprrust screenshot [--edit] [--full]` - run the screenshot action
  (grim/slurp/satty) in the running bar. Region captures prompt with
  `slurp`; the file lands in `$XDG_PICTURES_DIR/Screenshots` and on
  the clipboard.
- `hyprrust reload` - tell the running bar to re-read its config
  (same IPC socket, for a manual reload bind; config otherwise
  reloads live on file change as described above).
