//! Declarative user widgets: TOML files whose rows expand into grouped
//! modules at config-load time, reusing the built-in module pipeline
//! (bindings, state rules, actions, popups) instead of a second system.
//!
//! A widget file is rows of bindings:
//! ```toml
//! [[row]]
//! source = "audio.volume"   # sys.*, wm.*, clock, network.*, media.*, ...
//! format = "{value}%"
//! icon = "\uf028"
//! on_click = "audio:mute"
//! ```
//! Host modules carry the pill styling (background/radius/padding); rows
//! carry content. Paths in `widget = "..."` resolve relative to the
//! config file's directory.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::config::{Color, ModuleConfig, ModuleKind, RenderKind, StateRule, Zone};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WidgetFile {
    // Accepted for documentation/validation; expansion re-reads the
    // section from the raw text in theme::expand_merged.
    #[serde(default)]
    #[allow(dead_code)]
    vars: HashMap<String, toml::Value>,
    #[serde(rename = "row", default)]
    rows: Vec<WidgetRow>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WidgetRow {
    #[serde(rename = "type", default)]
    kind: Option<ModuleKind>,
    source: Option<String>,
    text: Option<String>,
    format: Option<String>,
    icon: Option<String>,
    icon_color: Option<Color>,
    icon_levels: Option<Vec<String>>,
    color: Option<Color>,
    size: Option<f32>,
    weight: Option<u16>,
    family: Option<String>,
    uppercase: Option<bool>,
    max_chars: Option<usize>,
    max_width: Option<u32>,
    #[serde(default)]
    hide_if_missing: bool,
    width: Option<u32>,
    height: Option<u32>,
    render: Option<RenderKind>,
    bar_height: Option<u32>,
    background: Option<Color>,
    hover_background: Option<Color>,
    hover_color: Option<Color>,
    padding_x: Option<u32>,
    padding_y: Option<u32>,
    radius: Option<u32>,
    border_width: Option<u32>,
    border_color: Option<Color>,
    gap: Option<u32>,
    popup: Option<String>,
    popup_hover: Option<bool>,
    on_click: Option<String>,
    on_right_click: Option<String>,
    on_middle_click: Option<String>,
    on_scroll_up: Option<String>,
    on_scroll_down: Option<String>,
    on_hover: Option<String>,
    device: Option<String>,
    battery_scope: Option<String>,
    #[serde(rename = "state", default)]
    states: Vec<StateRule>,
}

/// Loads and expands a widget file into module configs (zone inherited
/// later by the group flattening).
pub(crate) fn load_widget(
    path: &Path,
    base_vars: &HashMap<String, toml::Value>,
) -> Result<Vec<ModuleConfig>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read widget {}: {e}", path.display()))?;
    let text = crate::config::theme::expand_merged(&text, base_vars);
    let file: WidgetFile =
        toml::from_str(&text).map_err(|e| format!("invalid widget {}: {e}", path.display()))?;
    if file.rows.is_empty() {
        return Err(format!("widget {} has no rows", path.display()));
    }
    Ok(file.rows.iter().map(row_to_module).collect())
}

/// Infers the module kind from a row's source so kind-driven behavior
/// (bus needs, media progress rings, icon resolution) works for widget
/// rows just like inline modules.
fn infer_kind(source: Option<&str>) -> ModuleKind {
    match source {
        Some(s) if s.starts_with("media.") => ModuleKind::Media,
        Some(s) if s.starts_with("audio.") => ModuleKind::Audio,
        Some(s) if s.starts_with("mic.") => ModuleKind::Mic,
        Some(s) if s.starts_with("network.") => ModuleKind::Network,
        Some(s) if s.starts_with("notifications.") => ModuleKind::Notifications,
        Some(s) if s.starts_with("bluetooth.") => ModuleKind::Bluetooth,
        Some(s) if s.starts_with("keyboard.") => ModuleKind::Keyboard,
        Some("clock") => ModuleKind::Clock,
        _ => ModuleKind::Text,
    }
}

fn row_to_module(row: &WidgetRow) -> ModuleConfig {
    let kind = row
        .kind
        .unwrap_or_else(|| infer_kind(row.source.as_deref()));
    let mut module = ModuleConfig::new(Zone::Left, kind);
    module.zone = None;
    module.source = row
        .source
        .clone()
        .or_else(|| row.text.as_ref().map(|text| format!("static:{text}")));
    module.format = row.format.clone();
    module.icon = row.icon.clone();
    module.icon_color = row.icon_color;
    module.icon_levels = row.icon_levels.clone();
    module.color = row.color;
    module.size = row.size;
    module.weight = row.weight;
    module.family = row.family.clone();
    module.uppercase = row.uppercase;
    module.max_chars = row.max_chars;
    module.max_width = row.max_width;
    module.hide_if_missing = row.hide_if_missing;
    module.width = row.width;
    module.height = row.height;
    module.render = row.render;
    module.bar_height = row.bar_height;
    module.background = row.background;
    module.hover_background = row.hover_background;
    module.hover_color = row.hover_color;
    module.padding_x = row.padding_x;
    module.padding_y = row.padding_y;
    module.radius = row.radius;
    module.border_width = row.border_width;
    module.border_color = row.border_color;
    module.gap = row.gap;
    module.popup = row.popup.clone();
    module.popup_hover = row.popup_hover;
    module.on_click = row.on_click.clone();
    module.on_right_click = row.on_right_click.clone();
    module.on_middle_click = row.on_middle_click.clone();
    module.on_scroll_up = row.on_scroll_up.clone();
    module.on_scroll_down = row.on_scroll_down.clone();
    module.on_hover = row.on_hover.clone();
    module.device = row.device.clone();
    module.battery_scope = row.battery_scope.clone();
    module.states = row.states.clone();
    module
}

/// Resolves a widget path: absolute as-is, relative to the config dir.
pub(crate) fn resolve_widget_path(config_dir: &Path, widget: &str) -> PathBuf {
    let path = PathBuf::from(crate::config::theme::expand_tilde(widget));
    if path.is_absolute() {
        path
    } else {
        config_dir.join(path)
    }
}

/// Renders the configured bar offscreen to a PNG file (no Wayland needed),
/// using sampled live metrics and dummy workspace data.
pub(crate) fn preview(config_path: &Path, out: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        config::Config,
        draw::{BarData, draw_bar},
        metrics::{MetricNeeds, MetricPaths, sample_metrics},
        text::TextRenderer,
    };
    use std::collections::{HashMap, VecDeque};

    let config = Config::load_from(config_path).map_err(std::io::Error::other)?;
    let mut text = TextRenderer::new(&config.font);
    let mut cpu_prev = None;
    let mut paths = MetricPaths::with_sensors(config.sensors.clone());
    let metrics = sample_metrics(
        &mut cpu_prev,
        MetricNeeds::from_modules(&config.runtime_modules),
        Default::default(),
        1,
        &mut paths,
    );
    let histories = crate::metrics::graph_history_slots(&config.runtime_modules);
    let custom = vec![String::new(); config.runtime_modules.len()];
    let occupied = vec!["1".to_string(), "2".to_string()];
    let tray: Vec<crate::metrics::TrayIcon> = Vec::new();
    let network = crate::metrics::NetworkInfo::default();
    let media = crate::metrics::MediaInfo::default();
    let active_by_monitor: HashMap<String, String> = HashMap::new();
    let occupied_by_monitor: HashMap<String, Vec<String>> = HashMap::new();
    let mut clock_cache: HashMap<String, String> = HashMap::new();
    for module in &config.runtime_modules {
        if module.kind == crate::config::ModuleKind::Clock {
            let fmt = module.text_format();
            clock_cache.insert(
                fmt.to_string(),
                crate::metrics::format_clock_with(fmt, &config.font.clock_fallback),
            );
        }
    }
    let vertical = matches!(
        config.bar.position,
        crate::config::BarPosition::Left | crate::config::BarPosition::Right
    );
    let (width, height) = (config.bar.width.max(1), config.bar.height.max(1));
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    let data = BarData {
        workspace: "1",
        window_title: "Preview",
        window_class: "preview",
        metrics,
        bluetooth_on: Some(true),
        notifications: 0,
        submap: "",
        layout: "",
        network: &network,
        audio: Default::default(),
        media: &media,
        notif_latest: "",
        tray: &tray,
        occupied: &occupied,
        urgent: &[],
        custom: &custom,
        histories: &histories,
        hovered_module: None,
        monitor: "",
        active_by_monitor: &active_by_monitor,
        occupied_by_monitor: &occupied_by_monitor,
        clock_cache: &clock_cache,
        clock_fallback: &config.font.clock_fallback,
        idle_active: false,
    };
    draw_bar(
        &mut pixels,
        width,
        height,
        &mut text,
        &config,
        &data,
        None,
        1.0,
        vertical,
    );
    let _ = VecDeque::<u8>::new;
    let png = crate::png::encode_rgba(width, height, &pixels);
    std::fs::write(out, png)?;
    println!("wrote {} ({}x{})", out.display(), width, height);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModuleKind;

    #[test]
    fn widget_rows_expand_to_modules() {
        let dir = std::env::temp_dir().join(format!("hyprrust-widget-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("w.toml");
        std::fs::write(
            &path,
            "[[row]]\nsource = \"sys.ram\"\nformat = \"RAM {value}%\"\n\n[[row]]\ntext = \"hi\"\n",
        )
        .unwrap();
        let rows = load_widget(&path, &HashMap::new()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].source.as_deref(), Some("sys.ram"));
        assert_eq!(rows[0].kind, ModuleKind::Text);
        assert_eq!(rows[1].source.as_deref(), Some("static:hi"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn widget_kind_inference_covers_bus_sources() {
        let dir = std::env::temp_dir().join(format!("hyprrust-widget-kind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("w.toml");
        std::fs::write(
            &path,
            "[[row]]\nsource = \"media.title\"\n\n[[row]]\nsource = \"audio.volume\"\n\n[[row]]\nsource = \"mic.muted\"\n\n[[row]]\nsource = \"network.ssid\"\n\n[[row]]\nsource = \"notifications.count\"\n\n[[row]]\nsource = \"bluetooth.state\"\n\n[[row]]\nsource = \"keyboard.layout\"\n\n[[row]]\nsource = \"clock\"\n",
        )
        .unwrap();
        let rows = load_widget(&path, &HashMap::new()).unwrap();
        let kinds: Vec<ModuleKind> = rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ModuleKind::Media,
                ModuleKind::Audio,
                ModuleKind::Mic,
                ModuleKind::Network,
                ModuleKind::Notifications,
                ModuleKind::Bluetooth,
                ModuleKind::Keyboard,
                ModuleKind::Clock,
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_widget_is_an_error() {
        assert!(load_widget(Path::new("/nonexistent/widget.toml"), &HashMap::new()).is_err());
    }
}
