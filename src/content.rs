//! Module text: formatting templates, metric values, icons, and
//! `[[module.state]]` rules. Pure string logic, separated from the
//! pixel drawing and layout in `draw.rs`.

use crate::{
    config::{ModuleConfig, ModuleKind},
    draw::{BarData, Run},
};

/// Resolves an icon prefix, including fixed level ramps and `{value}`.
pub(crate) fn resolve_icon(
    module: &ModuleConfig,
    _data: &BarData<'_>,
    value: Option<u32>,
) -> Option<String> {
    if let Some(levels) = module
        .icon_levels
        .as_ref()
        .filter(|levels| !levels.is_empty())
    {
        let level = value
            .map(|value| (value / 10) as usize)
            .unwrap_or(0)
            .min(levels.len() - 1);
        return Some(levels[level].clone());
    }

    let icon = module.icon.as_deref()?;
    let value = value.map(|value| value.to_string()).unwrap_or_default();
    Some(fill(icon, &[("value", &value)]))
}

/// Numeric value of a module, from its built-in kind or `source`.
pub(crate) fn metric_value(module: &ModuleConfig, data: &BarData<'_>) -> Option<u32> {
    use crate::metrics::MetricKind;
    match MetricKind::of(module)? {
        MetricKind::Cpu => data.metrics.cpu,
        MetricKind::Ram => data.metrics.ram,
        MetricKind::Temp => data.metrics.temp,
        MetricKind::Storage => data.metrics.storage,
        MetricKind::Battery => data.metrics.battery,
        MetricKind::Brightness => data.metrics.brightness,
        MetricKind::Gpu => data.metrics.gpu,
        MetricKind::CpuFreq => data.metrics.cpu_freq,
    }
}

/// Index into `BarData::histories` for graph modules.
pub(crate) fn metric_index(module: &ModuleConfig) -> Option<usize> {
    crate::metrics::MetricKind::of(module).map(crate::metrics::MetricKind::history_index)
}

/// Named placeholder values available to state-rule predicates
/// (e.g. network `state`/`interface`/`ssid`/`strength`).
pub(crate) type NamedValues<'a> = &'a [(&'a str, &'a str)];

/// Applies `[[module.state]]` rules in order; the last match wins.
pub(crate) fn apply_state_rules(
    module: &ModuleConfig,
    run: &mut Run,
    value: Option<u32>,
    named: NamedValues<'_>,
) {
    for rule in &module.states {
        if !predicate_matches(&rule.when, value, named) {
            continue;
        }
        if let Some(color) = rule.color {
            run.color = color;
        }
        if let Some(background) = rule.background {
            run.background = background;
        }
        if let Some(border) = rule.border_color {
            run.border_color = border;
        }
        if let Some(icon) = &rule.icon {
            run.icon = Some(icon.clone());
        }
    }
}

fn named_lookup<'a>(named: NamedValues<'a>, key: &str, value: Option<u32>) -> Option<String> {
    if key == "value" {
        return value.map(|v| v.to_string());
    }
    named
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, v)| (*v).to_owned())
}

/// Evaluates the small predicate language used by state rules.
/// Supports `key == "v"`, `key != "v"`, `key *= "substr"` (contains,
/// for named keys like network `interface`), and `value` comparisons.
pub(crate) fn predicate_matches(when: &str, value: Option<u32>, named: NamedValues<'_>) -> bool {
    let when = when.trim();

    if let Some((left, right)) = when.split_once("*=") {
        let left = left.trim();
        let right = right.trim().trim_matches('"');
        return named_lookup(named, left, value).is_some_and(|v| v.contains(right));
    }

    if let Some((left, right)) = when.split_once("==") {
        let left = left.trim();
        let right = right.trim().trim_matches('"');
        return named_lookup(named, left, value).as_deref() == Some(right);
    }

    if let Some((left, right)) = when.split_once("!=") {
        let left = left.trim();
        let right = right.trim().trim_matches('"');
        // Missing keys count as "not equal" (matches the old behavior
        // for `state` when no named value was available).
        return named_lookup(named, left, value).as_deref() != Some(right);
    }

    for operator in [">=", "<=", ">", "<"] {
        let Some((left, right)) = when.split_once(operator) else {
            continue;
        };
        if left.trim() != "value" {
            return false;
        }
        let Ok(threshold) = right.trim().parse::<u32>() else {
            return false;
        };
        let Some(value) = value else {
            return false;
        };
        return match operator {
            ">=" => value >= threshold,
            "<=" => value <= threshold,
            ">" => value > threshold,
            "<" => value < threshold,
            _ => false,
        };
    }

    false
}

/// Renders a module's text, or `None` when it should be hidden.
pub(crate) fn module_content(
    module: &ModuleConfig,
    data: &BarData<'_>,
    index: usize,
) -> Option<String> {
    if let Some(source) = module.source.as_deref() {
        return source_content(module, source, data, index);
    }

    let format = module.text_format();

    match module.kind {
        ModuleKind::Workspace => {
            let title = transform(module, data.window_title);
            let class = transform(module, data.window_class);
            Some(
                fill(
                    format,
                    &[
                        ("name", data.workspace),
                        ("title", &title),
                        ("class", &class),
                    ],
                )
                .trim_end()
                .to_string(),
            )
        }
        ModuleKind::Window => {
            let title = transform(module, data.window_title);
            let class = transform(module, data.window_class);
            Some(
                fill(format, &[("title", &title), ("class", &class)])
                    .trim_end()
                    .to_string(),
            )
        }
        ModuleKind::Clock => Some(
            data.clock_cache
                .get(format)
                .cloned()
                .unwrap_or_else(|| crate::metrics::format_clock_with(format, data.clock_fallback)),
        ),
        ModuleKind::Cpu => metric(format, data.metrics.cpu, module.hide_if_missing),
        ModuleKind::Ram => metric(format, data.metrics.ram, module.hide_if_missing),
        ModuleKind::Temp => metric(format, data.metrics.temp, module.hide_if_missing),
        ModuleKind::Storage => metric(format, data.metrics.storage, module.hide_if_missing),
        ModuleKind::Battery => metric(format, data.metrics.battery, module.hide_if_missing),
        ModuleKind::Gpu => metric(format, data.metrics.gpu, module.hide_if_missing),
        ModuleKind::CpuFreq => metric(format, data.metrics.cpu_freq, module.hide_if_missing),
        ModuleKind::Privacy => Some(fill(
            format,
            &[
                (
                    "camera",
                    if data.metrics.privacy_camera {
                        "on"
                    } else {
                        "off"
                    },
                ),
                (
                    "mic",
                    if data.audio.source_available
                        && !data.audio.source_muted
                        && data.audio.source_volume > 0
                    {
                        "on"
                    } else {
                        "off"
                    },
                ),
                (
                    "state",
                    if data.metrics.privacy_camera
                        || (data.audio.source_available
                            && !data.audio.source_muted
                            && data.audio.source_volume > 0)
                    {
                        "on"
                    } else {
                        "off"
                    },
                ),
            ],
        )),
        ModuleKind::Brightness => metric(format, data.metrics.brightness, module.hide_if_missing),
        ModuleKind::Submap => {
            if data.submap.is_empty() && module.hide_if_missing {
                None
            } else {
                Some(fill(format, &[("submap", data.submap)]))
            }
        }
        ModuleKind::Keyboard => {
            let mut layout = data.layout.to_string();
            if module.uppercase.unwrap_or(false) {
                layout = layout.to_uppercase();
            }
            if let Some(n) = module.max_chars {
                layout = layout.chars().take(n).collect();
            }
            Some(fill(format, &[("layout", &layout)]))
        }
        ModuleKind::Network => Some(fill(
            format,
            &[
                ("state", data.network.state.as_str()),
                ("interface", data.network.interface.as_str()),
                ("ssid", data.network.ssid.as_str()),
                ("strength", &data.network.strength.to_string()),
                ("vpn", if data.network.vpn { "true" } else { "false" }),
            ],
        )),
        ModuleKind::Audio => {
            if !data.audio.available && module.hide_if_missing {
                None
            } else {
                Some(fill(
                    format,
                    &[
                        ("value", &data.audio.volume.to_string()),
                        ("volume", &data.audio.volume.to_string()),
                        ("muted", if data.audio.muted { "muted" } else { "" }),
                        (
                            "state",
                            if data.audio.muted {
                                "muted"
                            } else if data.audio.available {
                                "on"
                            } else {
                                "--"
                            },
                        ),
                    ],
                ))
            }
        }
        ModuleKind::Media => {
            if data.media.status.is_empty() && module.hide_if_missing {
                None
            } else {
                Some(fill(
                    format,
                    &[
                        ("status", data.media.status.as_str()),
                        ("title", data.media.title.as_str()),
                        ("artist", data.media.artist.as_str()),
                        ("player", data.media.player.as_str()),
                    ],
                ))
            }
        }
        ModuleKind::Tray => Some(fill(format, &[("count", &data.tray.len().to_string())])),
        ModuleKind::Mic => {
            if !data.audio.source_available && module.hide_if_missing {
                None
            } else {
                Some(fill(
                    format,
                    &[
                        ("value", &data.audio.source_volume.to_string()),
                        ("volume", &data.audio.source_volume.to_string()),
                        ("muted", if data.audio.source_muted { "muted" } else { "" }),
                        (
                            "state",
                            if data.audio.source_muted {
                                "muted"
                            } else if data.audio.source_available {
                                "on"
                            } else {
                                "--"
                            },
                        ),
                    ],
                ))
            }
        }
        ModuleKind::Idle => Some(fill(
            format,
            &[("state", if data.idle_active { "on" } else { "off" })],
        )),
        ModuleKind::Bluetooth => {
            let state = match data.bluetooth_on {
                Some(true) => "ON",
                Some(false) => "OFF",
                None => "--",
            };
            Some(fill(format, &[("state", state)]))
        }
        ModuleKind::Notifications if module.hide_if_missing && data.notifications == 0 => None,
        ModuleKind::Notifications => Some(fill(
            format,
            &[
                ("count", &data.notifications.to_string()),
                ("latest", data.notif_latest),
            ],
        )),
        ModuleKind::Text => Some(transform_with(
            module,
            module.text.as_deref().unwrap_or(format),
            false,
        )),
        ModuleKind::Separator | ModuleKind::Group => None,
        ModuleKind::Custom => {
            let output = data.custom.get(index).cloned().unwrap_or_default();
            if output.is_empty() && module.hide_if_missing {
                return None;
            }
            Some(fill(format, &[("output", &output)]).trim_end().to_string())
        }
    }
}

/// Resolves a generic `source = "..."` module.
fn source_content(
    module: &ModuleConfig,
    source: &str,
    data: &BarData<'_>,
    index: usize,
) -> Option<String> {
    let format = module.text_format();
    let value = match source {
        "sys.cpu" => data.metrics.cpu,
        "sys.ram" => data.metrics.ram,
        "sys.temp" => data.metrics.temp,
        "sys.storage" => data.metrics.storage,
        "sys.battery" => data.metrics.battery,
        "sys.brightness" => data.metrics.brightness,
        "sys.gpu" => data.metrics.gpu,
        "sys.cpu_freq" => data.metrics.cpu_freq,
        "wm.workspace" => return Some(fill(format, &[("name", data.workspace)])),
        "wm.title" => return Some(fill(format, &[("title", data.window_title)])),
        "wm.class" => return Some(fill(format, &[("class", data.window_class)])),
        _ => {
            if source == "clock" {
                return Some(data.clock_cache.get(format).cloned().unwrap_or_else(|| {
                    crate::metrics::format_clock_with(format, data.clock_fallback)
                }));
            }
            if source.starts_with("audio.") {
                // QS-style muted indicator: only exists while muted.
                if source == "audio.muted" && module.hide_if_missing && !data.audio.muted {
                    return None;
                }
                return Some(fill(
                    format,
                    &[
                        ("value", &data.audio.volume.to_string()),
                        ("volume", &data.audio.volume.to_string()),
                        ("muted", if data.audio.muted { "muted" } else { "" }),
                        (
                            "state",
                            if data.audio.muted {
                                "muted"
                            } else if data.audio.available {
                                "on"
                            } else {
                                "--"
                            },
                        ),
                    ],
                ));
            }
            if source.starts_with("mic.") {
                if source == "mic.muted" && module.hide_if_missing && !data.audio.source_muted {
                    return None;
                }
                return Some(fill(
                    format,
                    &[
                        ("value", &data.audio.source_volume.to_string()),
                        ("volume", &data.audio.source_volume.to_string()),
                        ("muted", if data.audio.source_muted { "muted" } else { "" }),
                        (
                            "state",
                            if data.audio.source_muted {
                                "muted"
                            } else if data.audio.source_available {
                                "on"
                            } else {
                                "--"
                            },
                        ),
                    ],
                ));
            }
            if source.starts_with("network.") {
                // VPN lock indicator: only exists while a VPN is active.
                if source == "network.vpn" && module.hide_if_missing && !data.network.vpn {
                    return None;
                }
                return Some(fill(
                    format,
                    &[
                        ("state", data.network.state.as_str()),
                        ("interface", data.network.interface.as_str()),
                        ("ssid", data.network.ssid.as_str()),
                        ("strength", &data.network.strength.to_string()),
                        ("vpn", if data.network.vpn { "true" } else { "false" }),
                        ("vpn", if data.network.vpn { "true" } else { "false" }),
                    ],
                ));
            }
            if source.starts_with("media.") {
                if data.media.status.is_empty() && module.hide_if_missing {
                    return None;
                }
                return Some(fill(
                    format,
                    &[
                        ("status", data.media.status.as_str()),
                        ("title", data.media.title.as_str()),
                        ("artist", data.media.artist.as_str()),
                        ("player", data.media.player.as_str()),
                    ],
                ));
            }
            if source == "keyboard.layout" {
                return Some(fill(format, &[("layout", &transform(module, data.layout))]));
            }
            if source.starts_with("notifications.") {
                if module.hide_if_missing && data.notifications == 0 {
                    return None;
                }
                return Some(fill(
                    format,
                    &[
                        ("count", &data.notifications.to_string()),
                        ("latest", data.notif_latest),
                    ],
                ));
            }
            if source == "bluetooth.state" {
                let state = match data.bluetooth_on {
                    Some(true) => "ON",
                    Some(false) => "OFF",
                    None => "--",
                };
                return Some(fill(format, &[("state", state)]));
            }
            if source.starts_with("privacy.") {
                return Some(fill(
                    format,
                    &[
                        (
                            "camera",
                            if data.metrics.privacy_camera {
                                "on"
                            } else {
                                "off"
                            },
                        ),
                        (
                            "mic",
                            if data.audio.source_available
                                && !data.audio.source_muted
                                && data.audio.source_volume > 0
                            {
                                "on"
                            } else {
                                "off"
                            },
                        ),
                        (
                            "state",
                            if data.metrics.privacy_camera
                                || (data.audio.source_available
                                    && !data.audio.source_muted
                                    && data.audio.source_volume > 0)
                            {
                                "on"
                            } else {
                                "off"
                            },
                        ),
                    ],
                ));
            }
            if let Some(text) = source.strip_prefix("static:") {
                return Some(text.to_string());
            }
            if source.starts_with("exec:") {
                let output = data.custom.get(index).cloned().unwrap_or_default();
                if output.is_empty() && module.hide_if_missing {
                    return None;
                }
                return Some(fill(format, &[("output", &output)]).trim_end().to_string());
            }
            return None;
        }
    };

    metric(format, value, module.hide_if_missing)
}

/// Applies the module's case and length overrides to literal text.
fn transform(module: &ModuleConfig, text: &str) -> String {
    transform_with(module, text, true)
}

fn transform_with(module: &ModuleConfig, text: &str, uppercase: bool) -> String {
    let text = if module.uppercase.unwrap_or(uppercase) {
        text.to_uppercase()
    } else {
        text.to_string()
    };
    text.chars()
        .take(module.max_chars.unwrap_or(usize::MAX))
        .collect()
}

/// Formats one metric module.
fn metric(format: &str, value: Option<u32>, hide_if_missing: bool) -> Option<String> {
    match value {
        Some(value) => Some(fill(format, &[("value", &value.to_string())])),
        None if hide_if_missing => None,
        None => Some(fill(format, &[("value", "--")])),
    }
}

/// Replaces every `{key}` placeholder in `template`.
pub(crate) fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut result = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(open) = rest.find('{') {
        result.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('}') {
            let key = &after[..close];
            if let Some((_, value)) = values.iter().find(|(name, _)| *name == key) {
                result.push_str(value);
                rest = &after[close + 1..];
                continue;
            }
        }
        result.push('{');
        rest = after;
    }

    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn state_predicates_compare_values_and_named_states() {
        assert!(predicate_matches("value < 15", Some(10), &[]));
        assert!(!predicate_matches("value < 15", Some(15), &[]));
        assert!(predicate_matches("value >= 90", Some(90), &[]));
        assert!(!predicate_matches("value > 90", None, &[]));
        assert!(predicate_matches(
            "state == \"on\"",
            None,
            &[("state", "on")]
        ));
        assert!(predicate_matches(
            "state != \"off\"",
            None,
            &[("state", "on")]
        ));
        assert!(!predicate_matches("nonsense", Some(1), &[]));
        assert!(predicate_matches(
            "interface *= \"wl\"",
            None,
            &[("interface", "wlan0")]
        ));
        assert!(!predicate_matches(
            "interface *= \"wl\"",
            None,
            &[("interface", "enp2s0")]
        ));
        assert!(predicate_matches(
            "ssid == \"Home\"",
            None,
            &[("ssid", "Home")]
        ));
    }

    #[test]
    fn fill_replaces_every_known_key() {
        assert_eq!(
            fill("WS {name} {title}", &[("name", "3"), ("title", "EDITOR")]),
            "WS 3 EDITOR"
        );
    }
}

#[cfg(test)]
mod transform_tests {
    use super::*;

    fn module() -> ModuleConfig {
        toml::from_str("zone=\"left\"\ntype=\"text\"").unwrap()
    }

    #[test]
    fn transform_honours_case_and_length() {
        let mut m = module();
        assert_eq!(transform_with(&m, "Hi", false), "Hi");
        assert_eq!(transform(&m, "Hi"), "HI");
        m.uppercase = Some(false);
        assert_eq!(transform(&m, "Hi"), "Hi");
        m.max_chars = Some(2);
        assert_eq!(transform(&m, "abcdef"), "ab");
    }
}
