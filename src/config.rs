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
        }
    }

    pub(crate) fn default_color(self) -> Color {
        match self {
            Self::Workspace | Self::Window | Self::Text => Color::new(190, 198, 208, 255),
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
            u8::from_str_radix(&value[index..index + 2], 16)
                .map_err(|_| format!("invalid color {raw:?}"))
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

/// One bar module. Order in the file is render order inside its zone.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModuleConfig {
    pub zone: Zone,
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
    /// Threshold/styling overrides evaluated after the base style.
    #[serde(default, rename = "state")]
    pub states: Vec<StateRule>,
}

impl ModuleConfig {
    pub(crate) fn text_format(&self) -> &str {
        self.format
            .as_deref()
            .unwrap_or_else(|| self.kind.default_format())
    }

    pub(crate) fn text_color(&self) -> Color {
        self.color.unwrap_or_else(|| self.kind.default_color())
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
            zone,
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
            states: Vec::new(),
        }
    }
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
    #[serde(rename = "module", default = "default_modules")]
    pub modules: Vec<ModuleConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            vars: HashMap::new(),
            bar: BarConfig::default(),
            font: FontConfig::default(),
            panel: PanelConfig::default(),
            modules: default_modules(),
        }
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

impl Config {
    /// Clamps values that would panic or render nothing, and rejects unsafe ones.
    fn normalize(&mut self) -> Result<(), String> {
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

        self.panel.padding_x = self.panel.padding_x.min(2048);
        self.panel.padding_y = self.panel.padding_y.min(2048);
        self.panel.min_width = self.panel.min_width.clamp(1, 8192);
        self.panel.max_width = self.panel.max_width.clamp(self.panel.min_width, 8192);
        self.panel.max_rows = self.panel.max_rows.clamp(1, 64);
        self.panel.max_width = self.panel.max_width.max(self.panel.min_width);
        self.panel.radius = self.panel.radius.min(1024);
        self.panel.border_width = self.panel.border_width.min(64);
        self.panel.shadow_size = self.panel.shadow_size.min(64);
        self.panel.shadow_offset_y = self.panel.shadow_offset_y.clamp(-64, 64);
        self.panel.animation_ms = self.panel.animation_ms.clamp(0, 10_000);

        if self.modules.len() > 256 {
            return Err("too many modules (maximum 256)".to_string());
        }

        for module in &mut self.modules {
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
        assert_eq!(example, Config::default());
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
    }

    #[test]
    fn unknown_fields_and_types_are_rejected() {
        assert!(toml::from_str::<Config>("[bar]\nwat = 1\n").is_err());
        assert!(toml::from_str::<Config>("[[module]]\nzone='left'\ntype='nope'\n").is_err());
        assert!(toml::from_str::<Config>("[[module]]\ntype='clock'\n").is_err());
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
