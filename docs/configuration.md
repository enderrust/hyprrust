# Configuration

Hyprrust reads one TOML file. Missing fields keep their defaults. A missing
file or a field absent from it leaves the default bar unchanged.

## File location

The first path that is set wins:

1. `$HYPRRUST_CONFIG`
2. `$XDG_CONFIG_HOME/hyprrust/config.toml`
3. `~/.config/hyprrust/config.toml`

Start from [`config.example.toml`](../config.example.toml), which documents
every default value.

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
| `width` | integer | `1000` | Bar width in pixels |
| `height` | integer | `32` | Bar height in pixels |
| `position` | `top` / `bottom` | `top` | Screen edge |
| `align` | `left` / `center` / `right` | `center` | Placement along that edge |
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

The tested Hyprland version needs `overlay` for the bar to receive pointer
input.

## Font

`[font]` sets the base style. Modules can override size and weight.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `family` | string | `Google Sans Flex` | Font family used for shaping |
| `path` | string | empty | Optional font file loaded directly; `~/` is expanded |
| `size` | float | `20.0` | Text size in pixels |
| `line_height` | float | `24.0` | Line box in pixels |
| `weight` | integer | `600` | Font weight, `1..1000` |

A custom `path` avoids loading system fonts at startup. Missing glyphs still
trigger one system font scan, so CJK and emoji keep working. The `family` must
match the name inside the font file.

## Modules

`[[module]]` blocks are rendered in file order inside their zone. Delete a
block to remove the module.

| Key | Type | Meaning |
| --- | --- | --- |
| `zone` | `left` / `center` / `right` | Required zone |
| `type` | module type | Required type |
| `format` | string | Text template; keys depend on the type |
| `color` | color | Text or separator color |
| `size` | float | Size override |
| `weight` | integer | Weight override |
| `max_width` | integer | Truncate with `…` at this width |
| `hide_if_missing` | bool | Omit the module when its data is unavailable |
| `gap` | integer | Space before this module; defaults to `bar.gap` |
| `width` | integer | Separator width |
| `height` | integer | Separator height |
| `text` | string | Literal text for the `text` type |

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

A missing metric renders `--`, or disappears when `hide_if_missing = true`.
The Bluetooth module is also the panel trigger. If no Bluetooth module is
rendered, the panel cannot open.

Clock modules are formatted independently, so several clocks with different
patterns are allowed.

## Panel

`[panel]` controls the Bluetooth device panel.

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

The panel width follows its longest visible line, capped by `max_width`. The
panel follows the first rendered Bluetooth module when the bar is resized,
re-aligned, or reordered.

## Colors

Colors accept:

- `#RGB`
- `#RRGGBB`
- `#RRGGBBAA`
- `transparent`

Alpha is non-premultiplied. Text uses the color's RGB and multiplies its alpha
into glyph coverage.

## Limits

- Horizontal bars only, on the top or bottom edge.
- One output.
- No command, script, image, or click-action modules.
- Unknown keys and module types are rejected, so a typo cannot silently change
  the bar.
