//! TOML configuration for bar geometry, typography, modules, and panel.
//!
//! Values are parsed once and reused every frame. A missing file yields the
//! built-in defaults; an invalid file returns an error so the caller can keep
//! the last working configuration.

use std::{
    collections::HashMap,
    fmt, fs,
    path::{Path, PathBuf},
    str::FromStr,
    time::SystemTime,
};

use serde::{Deserialize, Deserializer};

/// Where the bar sits on the output edge.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BarPosition {
    #[default]
    Top,
    Bottom,
}

/// How the bar is placed along its edge.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BarAlign {
    Left,
    #[default]
    Center,
    Right,
}

/// Layer-shell layer requested for the bar at startup.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LayerSetting {
    Background,
    Bottom,
    Top,
    #[default]
    Overlay,
}

/// Module zone. Order inside a zone follows the file order.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Zone {
    #[default]
    Left,
    Center,
    Right,
}

/// How a generic data module draws its value.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RenderKind {
    #[default]
    Label,
    Bar,
    Graph,
}

/// A state override such as `when = "value < 15"`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StateRule {
    pub when: String,
    pub color: Option<Color>,
    pub background: Option<Color>,
    pub border_color: Option<Color>,
}

/// Panel side relative to the bar.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PanelPosition {
    #[default]
    Below,
    Above,
}

/// Built-in module kinds.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ModuleKind {
    Workspace,
    Window,
    Clock,
    Cpu,
    Ram,
    Temp,
    Storage,
    Battery,
    Bluetooth,
    Notifications,
    #[default]
    Text,
    Separator,
    /// Runs a shell command and displays its first output line.
    Custom,
    /// A container that draws one shared pill around nested modules.
    Group,
}

impl ModuleKind {
    pub(crate) fn default_format(self) -> &'static str {
        match self {
            Self::Workspace => "WS {name} {title}",
            Self::Window => "{title}",
            Self::Clock => "%H:%M:%S",
            Self::Cpu => "C{value}",
            Self::Ram => "R{value}",
            Self::Temp => "T{value}",
            Self::Storage => "S{value}",
            Self::Battery => "B{value}",
            Self::Bluetooth => "BT {state}",
            Self::Notifications => "N {count}",
            Self::Text => "",
            Self::Separator => "",
            Self::Custom => "{output}",
            Self::Group => "",
        }
    }

    pub(crate) fn default_color(self) -> Color {
        match self {
            Self::Workspace | Self::Window | Self::Text | Self::Group => {
                Color::new(190, 198, 208, 255)
            }
            Self::Clock => Color::new(225, 229, 235, 255),
            Self::Cpu | Self::Ram | Self::Temp | Self::Storage | Self::Battery => {
                Color::new(150, 160, 172, 255)
            }
            Self::Bluetooth => Color::new(120, 200, 140, 255),
            Self::Notifications => Color::new(140, 180, 220, 255),
            Self::Separator => Color::new(65, 72, 82, 255),
            Self::Custom => Color::new(190, 198, 208, 255),
        }
    }

    pub(crate) fn is_separator(self) -> bool {
        matches!(self, Self::Separator)
    }
}

/// Non-premultiplied RGBA color parsed from a TOML string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub(crate) const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

impl fmt::Display for Color {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.a == 255 {
            write!(formatter, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            write!(
                formatter,
                "#{:02x}{:02x}{:02x}{:02x}",
                self.r, self.g, self.b, self.a
            )
        }
    }
}

impl FromStr for Color {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let value = raw.trim().trim_start_matches('#');

        if raw.trim().eq_ignore_ascii_case("transparent") {
            return Ok(Self::new(0, 0, 0, 0));
        }

        let digits = |index: usize| {
            let pair = value
                .get(index..index + 2)
                .ok_or_else(|| format!("invalid color {raw:?}"))?;
            u8::from_str_radix(pair, 16).map_err(|_| format!("invalid color {raw:?}"))
        };

        match value.len() {
            3 => {
                let expand = |index: usize| {
                    let digit = value.as_bytes()[index];
                    u8::from_str_radix(&format!("{}{}", digit as char, digit as char), 16)
                        .map_err(|_| format!("invalid color {raw:?}"))
                };
                Ok(Self::new(expand(0)?, expand(1)?, expand(2)?, 255))
            }
            6 => Ok(Self::new(digits(0)?, digits(2)?, digits(4)?, 255)),
            8 => Ok(Self::new(digits(0)?, digits(2)?, digits(4)?, digits(6)?)),
            _ => Err(format!(
                "invalid color {raw:?}: use #RGB, #RRGGBB, #RRGGBBAA, or transparent"
            )),
        }
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// Geometry, color, and placement of the bar surface.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BarConfig {
    pub width: u32,
    pub height: u32,
    pub position: BarPosition,
    pub align: BarAlign,
    pub margin_x: u32,
    pub margin_y: u32,
    pub padding: u32,
    pub gap: u32,
    pub radius: u32,
    pub layer: LayerSetting,
    pub exclusive_zone: u32,
    pub background: Color,
    pub border_width: u32,
    pub border_color: Color,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            width: 1000,
            height: 32,
            position: BarPosition::Top,
            align: BarAlign::Center,
            margin_x: 0,
            margin_y: 6,
            padding: 12,
            gap: 8,
            radius: 16,
            layer: LayerSetting::Overlay,
            exclusive_zone: 38,
            background: Color::new(27, 31, 37, 255),
            border_width: 0,
            border_color: Color::new(0, 0, 0, 0),
        }
    }
}

/// Font selection and base text metrics.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct FontConfig {
    pub family: String,
    /// Optional font file loaded directly. Empty means the bundled subset.
    pub path: String,
    pub size: f32,
    pub line_height: f32,
    pub weight: u16,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: "Google Sans Flex".to_string(),
            path: String::new(),
            size: 20.0,
            line_height: 24.0,
            weight: 600,
        }
    }
}

impl FontConfig {
    /// Absolute font path after `~` expansion, if one was configured.
    pub(crate) fn resolved_path(&self) -> Option<PathBuf> {
        let path = self.path.trim();
        if path.is_empty() {
            return None;
        }

        if let Some(rest) = path.strip_prefix("~/")
            && let Some(home) = std::env::var_os("HOME")
        {
            return Some(PathBuf::from(home).join(rest));
        }

        Some(PathBuf::from(path))
    }

    /// Per-module style, scaling line height with an overridden size.
    pub(crate) fn style(&self, module: Option<&ModuleConfig>) -> TextStyle {
        let size = module
            .and_then(|module| module.size)
            .unwrap_or(self.size)
            .max(1.0);
        let weight = module
            .and_then(|module| module.weight)
            .unwrap_or(self.weight);
        let line_height = self.line_height * (size / self.size.max(1.0));

        TextStyle {
            size,
            line_height: line_height.max(size),
            weight,
        }
    }
}

/// Resolved text style for one run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    pub size: f32,
    pub line_height: f32,
    pub weight: u16,
}

/// Bluetooth panel size, content, and colors.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct PanelConfig {
    pub position: PanelPosition,
    pub offset_x: i32,
    pub offset_y: i32,
    pub padding_x: u32,
    pub padding_y: u32,
    pub min_width: u32,
    pub max_width: u32,
    pub max_rows: usize,
    pub title: String,
    pub empty: String,
    /// Device row template; `{name}` is replaced with the device name.
    pub format: String,
    pub title_gap: u32,
    pub row_gap: u32,
    pub background: Color,
    pub title_color: Color,
    pub item_color: Color,
    pub muted_color: Color,
    /// Corner radius and border for the panel surface.
    pub radius: u32,
    pub border_width: u32,
    pub border_color: Color,
    /// Extra transparent margin around the panel used to paint a drop shadow.
    pub shadow_size: u32,
    pub shadow_color: Color,
    pub shadow_offset_y: i32,
    /// Open/close reveal duration in milliseconds.
    pub animation_ms: u64,
}

impl PanelConfig {
    /// Clamps values that would panic or render nothing.
    fn normalize(&mut self) {
        self.padding_x = self.padding_x.min(2048);
        self.padding_y = self.padding_y.min(2048);
        self.min_width = self.min_width.clamp(1, 8192);
        self.max_width = self.max_width.clamp(self.min_width, 8192);
        self.max_rows = self.max_rows.clamp(1, 64);
        self.max_width = self.max_width.max(self.min_width);
        self.radius = self.radius.min(1024);
        self.border_width = self.border_width.min(64);
        self.shadow_size = self.shadow_size.min(64);
        self.shadow_offset_y = self.shadow_offset_y.clamp(-64, 64);
        self.offset_x = self.offset_x.clamp(-16_384, 16_384);
        self.offset_y = self.offset_y.clamp(-16_384, 16_384);
        self.animation_ms = self.animation_ms.clamp(0, 10_000);
    }
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            position: PanelPosition::Below,
            offset_x: 0,
            offset_y: 0,
            padding_x: 12,
            padding_y: 8,
            min_width: 228,
            max_width: 480,
            max_rows: 4,
            title: "BLUETOOTH DEVICES".to_string(),
            empty: "NO DEVICES".to_string(),
            format: "{name}".to_string(),
            title_gap: 2,
            row_gap: 2,
            background: Color::new(35, 40, 48, 255),
            title_color: Color::new(200, 210, 220, 255),
            item_color: Color::new(180, 190, 200, 255),
            muted_color: Color::new(140, 150, 160, 255),
            radius: 0,
            border_width: 0,
            border_color: Color::new(0, 0, 0, 0),
            shadow_size: 0,
            shadow_color: Color::new(0, 0, 0, 0),
            shadow_offset_y: 0,
            animation_ms: 320,
        }
    }
}

/// A named popup attached to any module.
///
/// Layout, colors, and animation reuse [`PanelConfig`]. `source` selects the
/// rows: `bluetooth`, `exec:<command>`, or `static` with an explicit `lines`
/// list. An empty source means `bluetooth` for the built-in name and `static`
/// otherwise.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct PopupConfig {
    pub name: String,
    #[serde(default)]
    pub source: String,
    /// Refresh period for `exec:` popups, in seconds.
    pub interval: Option<u64>,
    /// Static rows for `source = "static"`.
    pub lines: Option<Vec<String>>,
    #[serde(flatten)]
    pub panel: PanelConfig,
}

/// Popup content selection, borrowed from the active configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PopupSource<'a> {
    Bluetooth,
    Exec(&'a str),
    Static(&'a [String]),
}

/// One bar module. Order in the file is render order inside its zone.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModuleConfig {
    /// Required for top-level modules; nested modules inherit their container.
    pub zone: Option<Zone>,
    /// Nested modules of a `type = "group"` container.
    #[serde(default)]
    pub modules: Vec<ModuleConfig>,
    /// Spacing between nested modules inside a group container.
    pub inner_gap: Option<u32>,
    /// Container ids enclosing this module, outermost first. Filled by
    /// `normalize`; never read from the config file.
    #[serde(skip)]
    pub(crate) group_stack: Vec<u32>,
    /// Optional when `source` supplies the data. Defaults to a text module.
    #[serde(rename = "type", default)]
    pub kind: ModuleKind,
    pub format: Option<String>,
    /// Literal content for `text` modules.
    pub text: Option<String>,
    pub color: Option<Color>,
    pub size: Option<f32>,
    pub weight: Option<u16>,
    /// Font family override for this module.
    pub family: Option<String>,
    /// Uppercase this module's text. Defaults to true.
    pub uppercase: Option<bool>,
    /// Cap this module's text length. Defaults to 64.
    pub max_chars: Option<usize>,
    pub max_width: Option<u32>,
    /// Omit the module when its data source is unavailable.
    #[serde(default)]
    pub hide_if_missing: bool,
    /// Spacing before this module. Falls back to `bar.gap`.
    pub gap: Option<u32>,
    /// Separator width, or bar/graph width for data modules.
    pub width: Option<u32>,
    /// Separator height.
    pub height: Option<u32>,
    /// Pill background behind this module.
    pub background: Option<Color>,
    pub hover_background: Option<Color>,
    pub hover_color: Option<Color>,
    /// Inner horizontal/vertical padding for the module pill.
    pub padding_x: Option<u32>,
    pub padding_y: Option<u32>,
    pub radius: Option<u32>,
    pub border_width: Option<u32>,
    pub border_color: Option<Color>,
    /// Icon drawn before the module text.
    pub icon: Option<String>,
    pub icon_color: Option<Color>,
    /// Optional icon ramp indexed by `value / 10` (0..=10).
    pub icon_levels: Option<Vec<String>>,
    /// Workspace name to label mapping, e.g. `{ "1" = "一" }`.
    pub labels: Option<HashMap<String, String>>,
    /// Show `1..workspace_count` even while empty.
    #[serde(default)]
    pub persistent: bool,
    pub workspace_count: Option<u32>,
    pub active_color: Option<Color>,
    pub occupied_color: Option<Color>,
    pub empty_color: Option<Color>,
    pub urgent_color: Option<Color>,
    pub active_background: Option<Color>,
    pub occupied_background: Option<Color>,
    pub empty_background: Option<Color>,
    pub urgent_background: Option<Color>,
    /// Extra horizontal space added to the active workspace pill.
    pub active_width: Option<u32>,
    // Pointer actions. Commands run through `sh -c` on the main process.
    pub on_click: Option<String>,
    pub on_right_click: Option<String>,
    pub on_middle_click: Option<String>,
    pub on_scroll_up: Option<String>,
    pub on_scroll_down: Option<String>,
    pub on_hover: Option<String>,
    /// `custom` module command and refresh interval in seconds.
    pub command: Option<String>,
    pub interval: Option<u64>,
    /// Generic data source: sys.cpu, sys.ram, sys.temp, sys.storage,
    /// sys.battery, wm.workspace, wm.title, wm.class, exec:<command>,
    /// static:<text>.
    pub source: Option<String>,
    pub render: Option<RenderKind>,
    pub bar_height: Option<u32>,
    /// Modules sharing a group name draw behind one shared pill.
    pub group: Option<String>,
    /// Popup opened by clicking or hovering this module.
    pub popup: Option<String>,
    /// Open this module's popup on hover. Defaults to true for Bluetooth.
    pub popup_hover: Option<bool>,
    /// Threshold/styling overrides evaluated after the base style.
    #[serde(default, rename = "state")]
    pub states: Vec<StateRule>,
}

impl ModuleConfig {
    /// Zone after normalization. Nested modules inherit their container's.
    pub(crate) fn zone(&self) -> Zone {
        self.zone.unwrap_or_default()
    }

    pub(crate) fn text_format(&self) -> &str {
        self.format
            .as_deref()
            .unwrap_or_else(|| self.kind.default_format())
    }

    pub(crate) fn text_color(&self) -> Color {
        self.color.unwrap_or_else(|| self.kind.default_color())
    }

    /// Popup attached to this module. Bluetooth keeps its built-in panel.
    pub(crate) fn popup_name(&self) -> Option<&str> {
        self.popup
            .as_deref()
            .or_else(|| (self.kind == ModuleKind::Bluetooth).then_some("bluetooth"))
    }

    /// Whether hovering should open the attached popup.
    pub(crate) fn opens_on_hover(&self) -> bool {
        self.popup_hover
            .unwrap_or(self.kind == ModuleKind::Bluetooth)
    }

    /// True when the workspace module should render one pill per workspace
    /// instead of a single formatted label.
    pub(crate) fn workspace_pills(&self) -> bool {
        self.kind == ModuleKind::Workspace
            && (self.persistent
                || self.labels.is_some()
                || self.workspace_count.is_some()
                || self.active_color.is_some()
                || self.occupied_color.is_some()
                || self.empty_color.is_some()
                || self.urgent_color.is_some()
                || self.active_background.is_some()
                || self.occupied_background.is_some()
                || self.empty_background.is_some()
                || self.urgent_background.is_some()
                || self.active_width.is_some())
    }

    fn new(zone: Zone, kind: ModuleKind) -> Self {
        Self {
            zone: Some(zone),
            modules: Vec::new(),
            inner_gap: None,
            group_stack: Vec::new(),
            kind,
            format: (!kind.is_separator()).then(|| kind.default_format().to_string()),
            text: None,
            color: Some(kind.default_color()),
            size: None,
            weight: None,
            family: None,
            uppercase: None,
            max_chars: None,
            max_width: None,
            hide_if_missing: false,
            gap: None,
            width: None,
            height: None,
            background: None,
            hover_background: None,
            hover_color: None,
            padding_x: None,
            padding_y: None,
            radius: None,
            border_width: None,
            border_color: None,
            icon: None,
            icon_color: None,
            icon_levels: None,
            labels: None,
            persistent: false,
            workspace_count: None,
            active_color: None,
            occupied_color: None,
            empty_color: None,
            urgent_color: None,
            active_background: None,
            occupied_background: None,
            empty_background: None,
            urgent_background: None,
            active_width: None,
            on_click: None,
            on_right_click: None,
            on_middle_click: None,
            on_scroll_up: None,
            on_scroll_down: None,
            on_hover: None,
            command: None,
            interval: None,
            source: None,
            render: None,
            bar_height: None,
            group: None,
            popup: None,
            popup_hover: None,
            states: Vec::new(),
        }
    }
}

/// One shared pill around a run of modules.
///
/// Containers (`type = "group"`) carry explicit styling; a plain `group`
/// name on modules reuses its first member's pill style.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct GroupSpec {
    pub(crate) background: Option<Color>,
    pub(crate) hover_background: Option<Color>,
    pub(crate) border_width: Option<u32>,
    pub(crate) border_color: Option<Color>,
    pub(crate) radius: Option<u32>,
    pub(crate) padding_x: u32,
    pub(crate) padding_y: u32,
    /// True for `type = "group"` containers, false for named groups.
    pub(crate) styled: bool,
}

/// Full configuration file.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Named values referenced as `$name` anywhere in the file.
    #[serde(default)]
    pub vars: HashMap<String, toml::Value>,
    pub bar: BarConfig,
    pub font: FontConfig,
    pub panel: PanelConfig,
    #[serde(rename = "popup", default)]
    pub popups: Vec<PopupConfig>,
    #[serde(rename = "module", default = "default_modules")]
    pub modules: Vec<ModuleConfig>,
    /// Flattened modules used by rendering and the runtime. Built by normalize.
    #[serde(skip)]
    pub(crate) runtime_modules: Vec<ModuleConfig>,
    /// Shared pill specs, filled by `normalize` together with `group_stack`.
    #[serde(skip)]
    pub(crate) groups: Vec<GroupSpec>,
}

impl Default for Config {
    fn default() -> Self {
        let mut config = Self {
            vars: HashMap::new(),
            bar: BarConfig::default(),
            font: FontConfig::default(),
            panel: PanelConfig::default(),
            popups: Vec::new(),
            modules: default_modules(),
            runtime_modules: Vec::new(),
            groups: Vec::new(),
        };
        config.normalize().expect("built-in config is valid");
        config
    }
}

/// Default modules that approximate the original fixed bar.
fn default_modules() -> Vec<ModuleConfig> {
    let mut modules = Vec::new();

    let mut workspace = ModuleConfig::new(Zone::Left, ModuleKind::Workspace);
    workspace.max_width = Some(276);
    modules.push(workspace);

    let mut separator = ModuleConfig::new(Zone::Left, ModuleKind::Separator);
    separator.width = Some(1);
    separator.height = Some(20);
    separator.gap = Some(12);
    modules.push(separator);

    modules.push(ModuleConfig::new(Zone::Center, ModuleKind::Clock));

    let mut separator = ModuleConfig::new(Zone::Right, ModuleKind::Separator);
    separator.width = Some(1);
    separator.height = Some(20);
    modules.push(separator);

    for kind in [
        ModuleKind::Cpu,
        ModuleKind::Ram,
        ModuleKind::Temp,
        ModuleKind::Storage,
    ] {
        let mut module = ModuleConfig::new(Zone::Right, kind);
        module.gap = Some(4);
        modules.push(module);
    }

    let mut battery = ModuleConfig::new(Zone::Right, ModuleKind::Battery);
    battery.gap = Some(4);
    battery.hide_if_missing = true;
    modules.push(battery);

    let mut separator = ModuleConfig::new(Zone::Right, ModuleKind::Separator);
    separator.width = Some(1);
    separator.height = Some(20);
    separator.gap = Some(12);
    modules.push(separator);

    let mut bluetooth = ModuleConfig::new(Zone::Right, ModuleKind::Bluetooth);
    bluetooth.gap = Some(4);
    modules.push(bluetooth);

    let mut notifications = ModuleConfig::new(Zone::Right, ModuleKind::Notifications);
    notifications.gap = Some(8);
    modules.push(notifications);

    modules
}

/// True when this module or any nested module is a group container.
/// Mutable state shared while flattening the recursive module tree.
struct FlattenState {
    groups: Vec<GroupSpec>,
    user_groups: HashMap<String, u32>,
    out: Vec<ModuleConfig>,
}

/// Maximum container nesting accepted, to keep recursion bounded.
const MAX_GROUP_DEPTH: usize = 16;

/// Appends one module (and its nested modules) in render order.
fn flatten_module(
    mut module: ModuleConfig,
    inherited_zone: Option<Zone>,
    stack: &[u32],
    leading_gap: Option<u32>,
    depth: usize,
    state: &mut FlattenState,
) -> Result<(), String> {
    if depth > MAX_GROUP_DEPTH {
        return Err(format!(
            "modules nested too deeply (maximum {MAX_GROUP_DEPTH})"
        ));
    }

    if let (Some(inherited), Some(specified)) = (inherited_zone, module.zone)
        && inherited != specified
    {
        return Err("nested modules must stay in their container's zone".to_string());
    }
    module.zone =
        Some(module.zone.or(inherited_zone).ok_or_else(|| {
            "module is missing zone (required for top-level modules)".to_string()
        })?);
    let zone = module.zone.unwrap_or_default();

    if module.gap.is_none() {
        module.gap = leading_gap;
    }

    // A named group encloses this module and everything it contains.
    let mut stack = stack.to_vec();
    if let Some(name) = module
        .group
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let id = match state.user_groups.get(name) {
            Some(id) => *id,
            None => {
                let id = state.groups.len() as u32;
                state.groups.push(GroupSpec::default());
                state.user_groups.insert(name.to_string(), id);
                id
            }
        };
        stack.push(id);
    }

    if module.kind == ModuleKind::Group {
        if module.modules.is_empty() {
            return Err("group module has no nested modules".to_string());
        }

        let id = state.groups.len() as u32;
        state.groups.push(GroupSpec {
            background: module.background,
            hover_background: module.hover_background,
            border_width: module.border_width,
            border_color: module.border_color,
            radius: module.radius,
            padding_x: module.padding_x.unwrap_or(0),
            padding_y: module.padding_y.unwrap_or(0),
            styled: true,
        });
        stack.push(id);

        let inner_gap = module.inner_gap;
        for (index, child) in module.modules.iter().cloned().enumerate() {
            let child_gap = if index == 0 { module.gap } else { inner_gap };
            flatten_module(child, Some(zone), &stack, child_gap, depth + 1, state)?;
        }
        return Ok(());
    }

    if !module.modules.is_empty() {
        return Err(format!(
            "module type {:?} cannot contain nested modules",
            module.kind
        ));
    }

    module.group_stack = stack;
    state.out.push(module);
    Ok(())
}

impl Config {
    /// Resolves a popup by name. `bluetooth` falls back to the legacy
    /// `[panel]` table, so existing configs keep their panel unchanged.
    pub(crate) fn popup(&self, name: &str) -> Option<(&PanelConfig, PopupSource<'_>)> {
        if let Some(popup) = self.popups.iter().find(|popup| popup.name == name) {
            let source = popup.source.trim();
            let source = if source.is_empty() {
                if popup.name == "bluetooth" {
                    PopupSource::Bluetooth
                } else {
                    PopupSource::Static(popup.lines.as_deref().unwrap_or(&[]))
                }
            } else if source == "bluetooth" {
                PopupSource::Bluetooth
            } else if let Some(command) = source.strip_prefix("exec:") {
                PopupSource::Exec(command.trim())
            } else {
                PopupSource::Static(popup.lines.as_deref().unwrap_or(&[]))
            };
            return Some((&popup.panel, source));
        }

        (name == "bluetooth").then_some((&self.panel, PopupSource::Bluetooth))
    }

    /// Popup layout by name, using the legacy panel for `bluetooth`.
    pub(crate) fn popup_panel(&self, name: &str) -> Option<&PanelConfig> {
        self.popup(name).map(|(panel, _)| panel)
    }

    /// Builds a flattened runtime view while preserving the source config tree.
    ///
    /// Each module keeps the stack of group ids that enclose it, outermost
    /// first. Named `group` values become stack layers too, so rendering can
    /// build one tree for containers and named groups alike.
    fn flatten_groups(&mut self) -> Result<(), String> {
        // Build into local state; a malformed nested tree must not damage the
        // last config if this helper is reused after a failed reload.
        let mut state = FlattenState {
            groups: Vec::new(),
            user_groups: HashMap::new(),
            out: Vec::new(),
        };
        for module in self.modules.iter().cloned() {
            flatten_module(module, None, &[], None, 0, &mut state)?;
        }
        let mut groups = state.groups;
        for group in &mut groups {
            group.padding_x = group.padding_x.min(1024);
            group.padding_y = group.padding_y.min(1024);
            group.radius = group.radius.map(|radius| radius.min(1024));
            group.border_width = group.border_width.map(|width| width.min(64));
        }
        self.runtime_modules = state.out;
        self.groups = groups;
        Ok(())
    }

    /// Clamps values that would panic or render nothing, and rejects unsafe ones.
    fn normalize(&mut self) -> Result<(), String> {
        self.flatten_groups()?;
        self.bar.width = self.bar.width.clamp(1, 8192);
        self.bar.height = self.bar.height.clamp(1, 2048);
        self.bar.radius = self.bar.radius.min(self.bar.height / 2);
        self.bar.padding = self.bar.padding.min(self.bar.width / 2);
        self.bar.gap = self.bar.gap.min(self.bar.width);
        self.bar.border_width = self.bar.border_width.min(self.bar.height / 2);
        self.bar.exclusive_zone = self.bar.exclusive_zone.min(8192);

        if !self.font.size.is_finite() || self.font.size <= 0.0 {
            return Err("font.size must be a positive number".to_string());
        }
        if !self.font.line_height.is_finite() || self.font.line_height <= 0.0 {
            return Err("font.line_height must be a positive number".to_string());
        }
        self.font.size = self.font.size.clamp(1.0, 512.0);
        self.font.line_height = self.font.line_height.clamp(1.0, 1024.0);
        self.font.weight = self.font.weight.clamp(1, 1000);

        if let Some(path) = self.font.resolved_path()
            && !path.is_file()
        {
            return Err(format!("font.path does not exist: {}", path.display()));
        }

        self.panel.normalize();

        if self.runtime_modules.len() > 256 {
            return Err("too many modules (maximum 256)".to_string());
        }

        if self.popups.len() > 32 {
            return Err("too many popups (maximum 32)".to_string());
        }

        let mut popup_names = std::collections::HashSet::new();
        for popup in &mut self.popups {
            popup.name = popup.name.trim().to_string();
            if popup.name.is_empty() {
                return Err("popup.name must not be empty".to_string());
            }
            if !popup_names.insert(popup.name.clone()) {
                return Err(format!("duplicate popup name: {}", popup.name));
            }
            let source = popup.source.trim();
            if !source.is_empty()
                && source != "bluetooth"
                && source != "static"
                && !source.starts_with("exec:")
            {
                return Err(format!(
                    "popup {} has unknown source {:?}; use bluetooth, exec:<command>, or static",
                    popup.name, popup.source
                ));
            }
            if source == "static" && popup.lines.is_none() {
                return Err(format!(
                    "popup {} uses static source without lines",
                    popup.name
                ));
            }
            popup.interval = popup.interval.map(|seconds| seconds.clamp(1, 86_400));
            popup.panel.normalize();
        }

        for module in &mut self.runtime_modules {
            if module.kind == ModuleKind::Clock && module.text_format().contains('\0') {
                return Err("clock format contains a NUL byte".to_string());
            }
            if let Some(size) = module.size
                && (!size.is_finite() || size <= 0.0)
            {
                return Err("module size must be a positive number".to_string());
            }
            module.size = module.size.map(|size| size.clamp(1.0, 512.0));
            module.weight = module.weight.map(|weight| weight.clamp(1, 1000));
            module.max_chars = module.max_chars.map(|count| count.clamp(1, 4096));
            module.max_width = module.max_width.map(|width| width.clamp(1, 8192));
            module.width = module.width.map(|width| width.clamp(1, 8192));
            module.height = module.height.map(|height| height.clamp(1, 2048));
            module.gap = module.gap.map(|gap| gap.min(self.bar.width));
            module.padding_x = module.padding_x.map(|padding| padding.min(1024));
            module.padding_y = module.padding_y.map(|padding| padding.min(1024));
            module.radius = module.radius.map(|radius| radius.min(1024));
            module.border_width = module.border_width.map(|width| width.min(64));
            module.active_width = module.active_width.map(|width| width.min(4096));
            module.workspace_count = module.workspace_count.map(|count| count.clamp(1, 256));
            module.bar_height = module.bar_height.map(|height| height.clamp(1, 2048));
            module.interval = module.interval.map(|seconds| seconds.clamp(1, 86_400));
        }

        Ok(())
    }

    /// Loads a config file. A missing file means defaults, not an error.
    pub fn load_from(path: &Path) -> Result<Self, String> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(format!("cannot read {}: {error}", path.display()));
            }
        };

        let text = expand_vars(&text);
        let mut config: Self =
            toml::from_str(&text).map_err(|error| format!("invalid TOML: {error}"))?;
        config.normalize()?;
        Ok(config)
    }

    /// Reloads a file, returning the new config only when it differs.
    ///
    /// Keeping the comparison here exercises the same parse and normalization
    /// path the runtime uses, so a reload test needs no Wayland state.
    pub fn reload_from(path: &Path, current: &Self) -> Result<Option<Self>, String> {
        let next = Self::load_from(path)?;
        Ok((next != *current).then_some(next))
    }
}

/// Replaces `$name` tokens with values from the `[vars]` table.
///
/// Substitution happens before TOML parsing, so a token can stand in for a
/// color, a number, or a command. Unresolved tokens are left untouched so TOML
/// reports a useful error instead of silently dropping text.
fn expand_vars(text: &str) -> String {
    #[derive(Default, Deserialize)]
    struct VarsFile {
        #[serde(default)]
        vars: HashMap<String, toml::Value>,
    }

    let Some(start) = text.find("[vars]").map(|index| index + "[vars]".len()) else {
        return text.to_string();
    };
    let rest = &text[start..];
    let end = rest.find("\n[").unwrap_or(rest.len());
    let section = format!("[vars]\n{}", &rest[..end]);
    let Ok(file) = toml::from_str::<VarsFile>(&section) else {
        return text.to_string();
    };
    let vars = file.vars;
    if vars.is_empty() {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(dollar) = rest.find('$') {
        out.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        let end = after
            .char_indices()
            .find(|(_, character)| !(character.is_ascii_alphanumeric() || *character == '_'))
            .map(|(index, _)| index)
            .unwrap_or(after.len());
        let name = &after[..end];

        match vars.get(name) {
            Some(value) if !name.is_empty() => {
                match value {
                    toml::Value::String(text) => out.push_str(text),
                    toml::Value::Integer(number) => out.push_str(&number.to_string()),
                    toml::Value::Float(number) => out.push_str(&number.to_string()),
                    toml::Value::Boolean(flag) => out.push_str(&flag.to_string()),
                    toml::Value::Datetime(date) => out.push_str(&date.to_string()),
                    _ => {}
                }
                rest = &after[end..];
            }
            _ => {
                out.push('$');
                rest = after;
            }
        }
    }

    out.push_str(rest);
    out
}

/// Returns the configuration path in priority order.
pub fn config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HYPRRUST_CONFIG")
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }

    if let Some(base) = std::env::var_os("XDG_CONFIG_HOME")
        && !base.is_empty()
    {
        return Some(PathBuf::from(base).join("hyprrust/config.toml"));
    }

    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/hyprrust/config.toml"))
}

/// Returns the file modification time, or `None` when it does not exist.
pub fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

/// Loads the configuration for startup, keeping the path and error for reload.
pub fn load_startup() -> (PathBuf, Config, Option<String>, Option<SystemTime>) {
    let path = config_path().unwrap_or_else(|| PathBuf::from("config.toml"));
    let mtime = modified(&path);

    match Config::load_from(&path) {
        Ok(config) => (path, config, None, mtime),
        Err(error) => {
            eprintln!("Hyprrust config error, using defaults: {error}");
            (path, Config::default(), Some(error), mtime)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_matches_current_bar() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.bar.width, 1000);
        assert_eq!(config.bar.height, 32);
        assert_eq!(config.font.size, 20.0);
        assert_eq!(config.panel.max_rows, 4);
        assert!(config.modules.iter().any(|m| m.kind == ModuleKind::Clock));
    }

    #[test]
    fn missing_config_uses_normalized_default_modules() {
        let path =
            std::env::temp_dir().join(format!("hyprrust-missing-config-{}", std::process::id()));
        let config = Config::load_from(&path).unwrap();
        assert!(
            config
                .runtime_modules
                .iter()
                .any(|module| module.kind == ModuleKind::Clock)
        );
    }

    #[test]
    fn partial_config_only_overrides_named_values() {
        let config: Config = toml::from_str(
            r##"
            [bar]
            width = 1400
            background = "#112233"

            [font]
            size = 18

            [[module]]
            type = "clock"
            zone = "center"
            format = "%H:%M"
            color = "#ff0000"
            "##,
        )
        .unwrap();

        assert_eq!(config.bar.width, 1400);
        assert_eq!(config.bar.height, 32);
        assert_eq!(config.bar.background, Color::new(0x11, 0x22, 0x33, 255));
        assert_eq!(config.font.size, 18.0);
        assert_eq!(config.font.line_height, 24.0);
        assert_eq!(config.modules.len(), 1);
        assert_eq!(config.modules[0].kind, ModuleKind::Clock);
    }

    #[test]
    fn example_file_matches_built_in_defaults() {
        let mut example: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        example.normalize().unwrap();
        let mut defaults = Config::default();
        defaults.normalize().unwrap();
        assert_eq!(example, defaults);
    }

    #[test]
    fn colors_accept_short_long_and_transparent_forms() {
        assert_eq!(
            "#fff".parse::<Color>().unwrap(),
            Color::new(255, 255, 255, 255)
        );
        assert_eq!(
            "#11223344".parse::<Color>().unwrap(),
            Color::new(0x11, 0x22, 0x33, 0x44)
        );
        assert_eq!(
            "transparent".parse::<Color>().unwrap(),
            Color::new(0, 0, 0, 0)
        );
        assert!("#12345".parse::<Color>().is_err());
        assert!("#zzzzzz".parse::<Color>().is_err());
        // Multi-byte characters must be rejected, not sliced mid-character.
        assert!("#12€x".parse::<Color>().is_err());
        assert!("#123€56".parse::<Color>().is_err());
        assert!("#éaéa".parse::<Color>().is_err());
    }

    #[test]
    fn unknown_fields_and_types_are_rejected() {
        assert!(toml::from_str::<Config>("[bar]\nwat = 1\n").is_err());
        assert!(toml::from_str::<Config>("[[module]]\nzone='left'\ntype='nope'\n").is_err());

        // Missing zone parses (nested modules inherit it) but is rejected
        // once normalized, where top-level modules must name a zone.
        let mut config: Config = toml::from_str("[[module]]\ntype='clock'\n").unwrap();
        assert!(config.normalize().is_err());
    }

    #[test]
    fn group_containers_flatten_and_inherit_zones() {
        let mut config: Config = toml::from_str(
            r##"
            [[module]]
            type = "group"
            zone = "left"
            background = "#112233"
            padding_x = 8
            gap = 6

            [[module.modules]]
            type = "cpu"
            format = "C{value}"

            [[module.modules]]
            type = "group"
            padding_x = 4

            [[module.modules.modules]]
            type = "ram"
            "##,
        )
        .unwrap();
        config.normalize().unwrap();

        assert_eq!(config.modules.len(), 1);
        assert_eq!(config.modules[0].kind, ModuleKind::Group);
        assert_eq!(config.runtime_modules.len(), 2);
        assert_eq!(config.runtime_modules[0].kind, ModuleKind::Cpu);
        assert_eq!(config.runtime_modules[1].kind, ModuleKind::Ram);
        assert_eq!(config.runtime_modules[0].zone(), Zone::Left);
        assert_eq!(config.runtime_modules[1].zone(), Zone::Left);
        // Outer container, then the nested container.
        assert_eq!(config.runtime_modules[0].group_stack.len(), 1);
        assert_eq!(config.runtime_modules[1].group_stack.len(), 2);
        assert_eq!(
            config.runtime_modules[1].group_stack[0],
            config.runtime_modules[0].group_stack[0]
        );
        assert_eq!(config.groups.len(), 2);
        assert!(config.groups[0].styled);
        assert_eq!(config.groups[0].padding_x, 8);
        assert_eq!(config.runtime_modules[0].gap, Some(6));
        assert_eq!(config.modules[0].modules.len(), 2);
        assert_eq!(config.runtime_modules[1].popup_name(), None);

        // Running normalization again keeps the flattened tree stable.
        let before = config.clone();
        config.normalize().unwrap();
        assert_eq!(config, before);
    }

    #[test]
    fn failed_group_flatten_keeps_original_module_tree() {
        let mut config: Config = toml::from_str(
            "[[module]]\ntype='group'\nzone='left'\n\n[[module.modules]]\ntype='group'\n",
        )
        .unwrap();
        let original = config.modules.clone();
        let original_runtime = config.runtime_modules.clone();

        assert!(config.normalize().is_err());
        assert_eq!(config.modules, original);
        assert_eq!(config.runtime_modules, original_runtime);
        assert!(config.groups.is_empty());
    }

    #[test]
    fn empty_groups_are_rejected() {
        let mut config: Config = toml::from_str("[[module]]\ntype='group'\nzone='left'\n").unwrap();
        assert!(config.normalize().is_err());
    }

    #[test]
    fn normalize_clamps_and_rejects_bad_numbers() {
        let mut config: Config = toml::from_str(
            r##"
            [bar]
            height = 0
            radius = 999
            [font]
            size = 0.0
            "##,
        )
        .unwrap();
        assert!(config.normalize().is_err());

        let mut config = Config::default();
        config.bar.height = 0;
        config.bar.radius = 999;
        config.font.size = -2.0;
        assert!(config.normalize().is_err());

        let mut config = Config::default();
        config.bar.height = 0;
        config.bar.radius = 999;
        config.normalize().unwrap();
        assert_eq!(config.bar.height, 1);
        assert_eq!(config.bar.radius, 0);
    }

    #[test]
    fn vars_expand_before_toml_parsing() {
        let expanded = expand_vars(
            "[vars]\nbg = \"#112233\"\nradius = 12\n[bar]\nbackground = \"$bg\"\nradius = $radius\n",
        );
        assert!(expanded.contains("background = \"#112233\""));
        assert!(expanded.contains("radius = 12"));
    }

    #[test]
    fn popups_parse_with_shared_panel_fields() {
        let mut config: Config = toml::from_str(
            r##"
            [[popup]]
            name = "calendar"
            source = "exec:date +%d"
            title = "CALENDAR"
            max_rows = 2
            background = "#222222"
            animation_ms = 120

            [[module]]
            type = "clock"
            zone = "center"
            popup = "calendar"
            popup_hover = true
            "##,
        )
        .unwrap();
        config.normalize().unwrap();

        let popup = config.popup("calendar").unwrap();
        assert_eq!(popup.0.title, "CALENDAR");
        assert_eq!(popup.0.max_rows, 2);
        assert_eq!(popup.0.animation_ms, 120);
        assert_eq!(popup.0.background, Color::new(0x22, 0x22, 0x22, 255));
        assert_eq!(popup.1, PopupSource::Exec("date +%d"));
        assert_eq!(config.modules[0].popup_name(), Some("calendar"));
        assert!(config.modules[0].opens_on_hover());
    }

    #[test]
    fn bluetooth_popup_falls_back_to_panel() {
        let config = Config::default();
        let (panel, source) = config.popup("bluetooth").unwrap();
        assert_eq!(*panel, config.panel);
        assert_eq!(source, PopupSource::Bluetooth);
    }

    #[test]
    fn bad_popup_sources_are_rejected() {
        let mut config: Config = toml::from_str(
            r##"
            [[popup]]
            name = "bad"
            source = "wat"
            "##,
        )
        .unwrap();
        assert!(config.normalize().is_err());

        let mut config: Config = toml::from_str(
            r##"
            [[popup]]
            name = "static"
            source = "static"
            "##,
        )
        .unwrap();
        assert!(config.normalize().is_err());

        let mut config: Config = toml::from_str(
            r##"
            [[popup]]
            name = "dup"

            [[popup]]
            name = "dup"
            "##,
        )
        .unwrap();
        assert!(config.normalize().is_err());
    }

    #[test]
    fn source_modules_parse_without_a_type() {
        let config: Config =
            toml::from_str("[[module]]\nzone = 'right'\nsource = 'sys.cpu'\nrender = 'bar'\n")
                .unwrap();
        assert_eq!(config.modules[0].source.as_deref(), Some("sys.cpu"));
        assert_eq!(config.modules[0].render, Some(RenderKind::Bar));
    }

    #[test]
    fn state_rules_parse_as_module_tables() {
        let config: Config = toml::from_str(
            "[[module]]\nzone='right'\ntype='battery'\n[[module.state]]\nwhen='value < 15'\ncolor='#f38ba8'\n",
        )
        .unwrap();
        assert_eq!(config.modules[0].states.len(), 1);
        assert_eq!(config.modules[0].states[0].when, "value < 15");
    }

    #[test]
    fn reload_from_returns_only_changed_configs() {
        let path = std::env::temp_dir().join(format!(
            "hyprrust-reload-{}-{}.toml",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        fs::write(&path, "[bar]\nwidth = 1200\n").unwrap();

        let current = Config::default();
        let next = Config::reload_from(&path, &current).unwrap().unwrap();
        assert_eq!(next.bar.width, 1200);

        assert_eq!(Config::reload_from(&path, &next).unwrap(), None);

        fs::write(&path, "[font]\nsize = 0.0\n").unwrap();
        assert!(Config::reload_from(&path, &next).is_err());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn module_style_scales_line_height() {
        let font = FontConfig::default();
        let mut module = ModuleConfig::new(Zone::Left, ModuleKind::Text);
        module.size = Some(10.0);
        module.weight = Some(400);

        let style = font.style(Some(&module));
        assert_eq!(style.size, 10.0);
        assert_eq!(style.line_height, 12.0);
        assert_eq!(style.weight, 400);
    }
}
