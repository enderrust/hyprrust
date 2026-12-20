//! Flat paint colors and gradient approximations.

use std::collections::HashMap;

use super::xml::{Element, number_list, parse_style, prop};

pub(super) type Rgb = [f32; 3];

pub(super) const BLACK: Rgb = [0.0, 0.0, 0.0];

fn paint_visible(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() {
        return true;
    }
    if value == "none" || value == "transparent" {
        return false;
    }
    if value.starts_with("url(") {
        return true;
    }
    if let Some(inner) = value
        .strip_prefix("rgba(")
        .and_then(|v| v.strip_suffix(')'))
        && let Some(alpha) = inner.rsplit(',').next()
        && let Ok(alpha) = alpha.trim().parse::<f32>()
    {
        return alpha > 0.0;
    }
    // #RRGGBBAA with zero alpha.
    if value.len() == 9
        && value.starts_with('#')
        && let Some(alpha) = value.get(7..9)
        && alpha == "00"
    {
        return false;
    }
    true
}

/// Parses `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb()`/`rgba()`,
/// and the common CSS color names. Alpha components are ignored here
/// (paint visibility handles fully transparent paints).
pub(super) fn parse_color(value: &str) -> Option<Rgb> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        let digits: Vec<u8> = hex
            .chars()
            .map(|c| c.to_digit(16).map(|d| d as u8))
            .collect::<Option<_>>()?;
        let (r, g, b) = match digits.len() {
            3 | 4 => (digits[0] * 17, digits[1] * 17, digits[2] * 17),
            6 | 8 => (
                digits[0] * 16 + digits[1],
                digits[2] * 16 + digits[3],
                digits[4] * 16 + digits[5],
            ),
            _ => return None,
        };
        return Some([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]);
    }
    let lower = value.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgb(")
        .or_else(|| lower.strip_prefix("rgba("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let percent = inner.contains('%');
        let numbers = number_list(inner);
        if numbers.len() >= 3 {
            let channel = |v: f32| {
                if percent {
                    (v / 100.0).clamp(0.0, 1.0)
                } else {
                    (v / 255.0).clamp(0.0, 1.0)
                }
            };
            return Some([
                channel(numbers[0]),
                channel(numbers[1]),
                channel(numbers[2]),
            ]);
        }
        return None;
    }
    let named = match lower.as_str() {
        "black" => (0, 0, 0),
        "white" => (255, 255, 255),
        "red" => (255, 0, 0),
        "lime" => (0, 255, 0),
        "blue" => (0, 0, 255),
        "yellow" => (255, 255, 0),
        "cyan" | "aqua" => (0, 255, 255),
        "magenta" | "fuchsia" => (255, 0, 255),
        "silver" => (192, 192, 192),
        "gray" | "grey" => (128, 128, 128),
        "maroon" => (128, 0, 0),
        "olive" => (128, 128, 0),
        "green" => (0, 128, 0),
        "purple" => (128, 0, 128),
        "teal" => (0, 128, 128),
        "navy" => (0, 0, 128),
        "orange" => (255, 165, 0),
        "pink" => (255, 192, 203),
        "brown" => (165, 42, 42),
        "gold" => (255, 215, 0),
        "violet" => (238, 130, 238),
        "indigo" => (75, 0, 130),
        "khaki" => (240, 230, 140),
        "beige" => (245, 245, 220),
        "ivory" => (255, 255, 240),
        "lavender" => (230, 230, 250),
        "plum" => (221, 160, 221),
        "orchid" => (218, 112, 214),
        "turquoise" => (64, 224, 208),
        "seagreen" => (46, 139, 87),
        "forestgreen" => (34, 139, 34),
        "darkgreen" => (0, 100, 0),
        "tomato" => (255, 99, 71),
        "salmon" => (250, 128, 114),
        "coral" => (255, 127, 80),
        "steelblue" => (70, 130, 180),
        "skyblue" => (135, 206, 235),
        "royalblue" => (65, 105, 225),
        "midnightblue" => (25, 25, 112),
        "whitesmoke" => (245, 245, 245),
        "darkgray" | "darkgrey" => (169, 169, 169),
        "lightgray" | "lightgrey" => (211, 211, 211),
        "dimgray" | "dimgrey" => (105, 105, 105),
        "slategray" | "slategrey" => (112, 128, 144),
        _ => return None,
    };
    Some([
        named.0 as f32 / 255.0,
        named.1 as f32 / 255.0,
        named.2 as f32 / 255.0,
    ])
}

/// Resolves a paint value to a flat color: `url(#id)` uses the average
/// stop color of that gradient (gradients are approximated flat),
/// `currentColor` uses the inherited `color`, and unknown keywords
/// fall back to it too.
pub(super) fn resolve_paint(
    value: &str,
    current: Rgb,
    gradients: &HashMap<String, Rgb>,
) -> Option<Rgb> {
    if !paint_visible(value) {
        return None;
    }
    let value = value.trim();
    if let Some(rest) = value.strip_prefix("url(")
        && let Some(inner) = rest.split(')').next()
    {
        let id = inner
            .trim()
            .trim_matches(['"', '\''])
            .trim()
            .trim_start_matches('#');
        return Some(gradients.get(id).copied().unwrap_or(BLACK));
    }
    if value.eq_ignore_ascii_case("currentcolor") {
        return Some(current);
    }
    Some(parse_color(value).unwrap_or(current))
}

/// Average stop color of every gradient, keyed by gradient id.
pub(super) fn gradient_colors(roots: &[Element]) -> HashMap<String, Rgb> {
    fn collect_stops(element: &Element, colors: &mut Vec<Rgb>) {
        for child in &element.children {
            if child.tag == "stop" {
                let style = child
                    .attrs
                    .get("style")
                    .map(|s| parse_style(s))
                    .unwrap_or_default();
                if let Some(value) = prop(&child.attrs, &style, "stop-color")
                    && let Some(color) = parse_color(value)
                {
                    colors.push(color);
                }
            } else {
                collect_stops(child, colors);
            }
        }
    }
    fn walk(elements: &[Element], map: &mut HashMap<String, Rgb>) {
        for element in elements {
            if matches!(element.tag.as_str(), "lineargradient" | "radialgradient")
                && let Some(id) = element.attrs.get("id")
            {
                let mut colors = Vec::new();
                collect_stops(element, &mut colors);
                if !colors.is_empty() {
                    let sum = colors.iter().fold([0.0f32; 3], |acc, c| {
                        [acc[0] + c[0], acc[1] + c[1], acc[2] + c[2]]
                    });
                    let n = colors.len() as f32;
                    map.insert(id.trim().to_string(), [sum[0] / n, sum[1] / n, sum[2] / n]);
                }
            }
            walk(&element.children, map);
        }
    }
    let mut map = HashMap::new();
    walk(roots, &mut map);
    map
}

/// Parses an opacity (`0.4` or `40%`) into `0.0..=1.0`; malformed
/// values behave like the SVG default (fully opaque).
pub(super) fn opacity_value(value: &str) -> f32 {
    let value = value.trim();
    let (digits, percent) = match value.strip_suffix('%') {
        Some(digits) => (digits, true),
        None => (value, false),
    };
    let parsed = digits.trim().parse::<f32>().unwrap_or(1.0);
    let scaled = if percent { parsed / 100.0 } else { parsed };
    scaled.clamp(0.0, 1.0)
}
