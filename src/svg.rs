//! Hand-rolled SVG subset rasterizer for tintable icon masks.
//!
//! Supports fill and stroke vector icons: `<path>` commands
//! (M/L/H/V/C/S/Q/T/A/Z, absolute and relative), `<rect>` (including
//! rounded corners), `<circle>`, `<ellipse>`, `<polygon>`/`<polyline>`,
//! `viewBox`, nested group transforms, inherited paint/opacity style,
//! `fill-rule`, and basic `<use>` references. Definition-only subtrees
//! (`defs`, `clipPath`, `mask`, `pattern`, `symbol`, gradients, ...) are
//! never painted directly. Strokes are approximated as segment quads with
//! round joins and butt/round/square caps; gradients paint as their flat
//! fallback color, and `<text>`, filters, and dash patterns are ignored.
//!
//! Rasterization runs at 4x supersampling and box-downsamples to alpha
//! coverage, resolution-independent like the glyph pipeline.

use std::collections::HashMap;

use crate::icon::{IconImage, IconMask};

type Pt = (f32, f32);

const MAX_ELEMENTS: usize = 65_536;
const MAX_DEPTH: u32 = 24;
const SUPERSAMPLE: u32 = 4;

/// 2D affine transform: x' = a*x + c*y + e, y' = b*x + d*y + f.
#[derive(Clone, Copy)]
struct Affine {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl Affine {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn apply(&self, p: Pt) -> Pt {
        (
            self.a * p.0 + self.c * p.1 + self.e,
            self.b * p.0 + self.d * p.1 + self.f,
        )
    }

    /// `self ∘ other`: apply `other` first, then `self`.
    fn mul(&self, o: &Self) -> Self {
        Self {
            a: self.a * o.a + self.c * o.b,
            b: self.b * o.a + self.d * o.b,
            c: self.a * o.c + self.c * o.d,
            d: self.b * o.c + self.d * o.d,
            e: self.a * o.e + self.c * o.f + self.e,
            f: self.b * o.e + self.d * o.f + self.f,
        }
    }
}

// ---------------------------------------------------------------------
// Minimal XML element tree (only tags, attributes and nesting matter)

#[derive(Clone)]
struct Element {
    tag: String,
    attrs: HashMap<String, String>,
    children: Vec<Element>,
}

fn normalize_tag(raw: String) -> String {
    match raw.split_once(':') {
        Some(("svg", local)) => local.to_string(),
        _ => raw,
    }
}

fn starts_with(chars: &[char], index: usize, pattern: &str) -> bool {
    pattern
        .chars()
        .enumerate()
        .all(|(offset, expected)| chars.get(index + offset) == Some(&expected))
}

fn find_sequence(chars: &[char], mut index: usize, pattern: &str) -> Option<usize> {
    while index < chars.len() {
        if starts_with(chars, index, pattern) {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn attach(element: Element, stack: &mut [Element], roots: &mut Vec<Element>) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(element);
    } else {
        roots.push(element);
    }
}

fn parse_elements(text: &str) -> Vec<Element> {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut roots: Vec<Element> = Vec::new();
    let mut stack: Vec<Element> = Vec::new();
    let mut count = 0usize;
    let mut i = 0usize;

    while i < len {
        if chars[i] != '<' {
            i += 1;
            continue;
        }
        if starts_with(&chars, i, "<!--") {
            i = find_sequence(&chars, i + 4, "-->")
                .map(|pos| pos + 3)
                .unwrap_or(len);
            continue;
        }
        if starts_with(&chars, i, "<![CDATA[") {
            i = find_sequence(&chars, i + 9, "]]>")
                .map(|pos| pos + 3)
                .unwrap_or(len);
            continue;
        }
        if starts_with(&chars, i, "<?") {
            i = find_sequence(&chars, i + 2, "?>")
                .map(|pos| pos + 2)
                .unwrap_or(len);
            continue;
        }
        if starts_with(&chars, i, "<!") {
            // Declaration (DOCTYPE etc.), possibly with an internal subset.
            let mut bracket_depth = 0i32;
            let mut j = i + 2;
            while j < len {
                match chars[j] {
                    '[' => bracket_depth += 1,
                    ']' => bracket_depth = (bracket_depth - 1).max(0),
                    '>' if bracket_depth == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            i = j.saturating_add(1);
            continue;
        }
        if i + 1 < len && chars[i + 1] == '/' {
            let name_start = i + 2;
            let mut k = name_start;
            while k < len && !chars[k].is_whitespace() && chars[k] != '>' {
                k += 1;
            }
            let raw: String = chars[name_start..k]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase();
            let name = normalize_tag(raw);
            let mut j = k;
            while j < len && chars[j] != '>' {
                j += 1;
            }
            i = j.saturating_add(1);
            if let Some(pos) = stack.iter().rposition(|element| element.tag == name) {
                while stack.len() > pos {
                    let element = stack.pop().expect("stack len > pos");
                    attach(element, &mut stack, &mut roots);
                }
            }
            continue;
        }

        // Opening tag: scan to '>' respecting quoted attribute values.
        let tag_start = i + 1;
        let mut j = tag_start;
        let mut quote: Option<char> = None;
        while j < len {
            match quote {
                Some(q) => {
                    if chars[j] == q {
                        quote = None;
                    }
                }
                None => {
                    if chars[j] == '"' || chars[j] == '\'' {
                        quote = Some(chars[j]);
                    } else if chars[j] == '>' {
                        break;
                    }
                }
            }
            j += 1;
        }
        if j >= len {
            break;
        }
        let inner: String = chars[tag_start..j].iter().collect();
        i = j + 1;
        let inner_trimmed = inner.trim_end();
        let self_closing = inner_trimmed.ends_with('/');
        let body = if self_closing {
            inner_trimmed[..inner_trimmed.len() - 1].trim_end()
        } else {
            inner_trimmed
        };
        let body_chars: Vec<char> = body.chars().collect();
        let mut name_end = 0usize;
        while name_end < body_chars.len()
            && !body_chars[name_end].is_whitespace()
            && body_chars[name_end] != '/'
        {
            name_end += 1;
        }
        let raw: String = body_chars[..name_end]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        let tag = normalize_tag(raw);
        if tag.is_empty() {
            continue;
        }
        let rest: String = body_chars[name_end..].iter().collect();
        let element = Element {
            tag,
            attrs: parse_attrs(&rest),
            children: Vec::new(),
        };
        count += 1;
        if count > MAX_ELEMENTS {
            break;
        }
        if self_closing {
            attach(element, &mut stack, &mut roots);
        } else {
            stack.push(element);
        }
    }
    while let Some(element) = stack.pop() {
        attach(element, &mut stack, &mut roots);
    }
    roots
}

/// Attribute map for one tag: lowercased names to trimmed values.
fn parse_attrs(tag_inner: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let chars: Vec<char> = tag_inner.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == '/' || chars[i] == '>') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let name_start = i;
        while i < chars.len()
            && !chars[i].is_whitespace()
            && chars[i] != '='
            && chars[i] != '>'
            && chars[i] != '/'
        {
            i += 1;
        }
        if name_start == i {
            i += 1;
            continue;
        }
        let name: String = chars[name_start..i]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            continue;
        }
        i += 1;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let value = if chars[i] == '"' || chars[i] == '\'' {
            let quote = chars[i];
            i += 1;
            let value_start = i;
            while i < chars.len() && chars[i] != quote {
                i += 1;
            }
            let value: String = chars[value_start..i].iter().collect();
            if i < chars.len() {
                i += 1;
            }
            value
        } else {
            let value_start = i;
            while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '>' {
                i += 1;
            }
            chars[value_start..i].iter().collect::<String>()
        };
        attrs.insert(name, value.trim().to_string());
    }
    attrs
}

fn parse_style(style: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for declaration in style.split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value
            .trim()
            .trim_end_matches("!important")
            .trim()
            .to_string();
        if !name.is_empty() && !value.is_empty() {
            map.insert(name, value);
        }
    }
    map
}

fn prop<'a>(
    attrs: &'a HashMap<String, String>,
    style: &'a HashMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    style
        .get(name)
        .or_else(|| attrs.get(name))
        .map(String::as_str)
}

fn number_list(s: &str) -> Vec<f32> {
    let mut out = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        if chars[i] == '-' || chars[i] == '+' {
            i += 1;
        }
        let mut saw_digit = false;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
            saw_digit = true;
        }
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
                saw_digit = true;
            }
        }
        if !saw_digit {
            i = start + 1;
            continue;
        }
        if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
            let save = i;
            i += 1;
            if i < chars.len() && (chars[i] == '-' || chars[i] == '+') {
                i += 1;
            }
            let exp_start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i == exp_start {
                i = save;
            }
        }
        if let Ok(value) = chars[start..i].iter().collect::<String>().parse::<f32>() {
            out.push(value);
        }
    }
    out
}

fn number_attr(attrs: &HashMap<String, String>, name: &str) -> Option<f32> {
    attrs
        .get(name)
        .and_then(|value| number_list(value).first().copied())
}

/// Parses an SVG `transform` attribute (translate/scale/rotate/
/// matrix/skewX/skewY lists) into one affine. Unknown functions are skipped.
fn parse_transform(s: &str) -> Affine {
    let mut result = Affine::IDENTITY;
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        while i < chars.len() && chars[i].is_ascii_alphabetic() {
            i += 1;
        }
        let name: String = chars[start..i].iter().collect();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '(' {
            break;
        }
        i += 1;
        let arg_start = i;
        while i < chars.len() && chars[i] != ')' {
            i += 1;
        }
        let args = number_list(&chars[arg_start..i].iter().collect::<String>());
        if i < chars.len() {
            i += 1; // ')'
        }
        let m = match name.as_str() {
            "translate" => Affine {
                e: *args.first().unwrap_or(&0.0),
                f: *args.get(1).unwrap_or(&0.0),
                ..Affine::IDENTITY
            },
            "scale" => {
                let sx = *args.first().unwrap_or(&1.0);
                Affine {
                    a: sx,
                    d: *args.get(1).unwrap_or(&sx),
                    ..Affine::IDENTITY
                }
            }
            "rotate" => {
                let (angle, cx, cy) = (
                    args.first().copied().unwrap_or(0.0).to_radians(),
                    args.get(1).copied().unwrap_or(0.0),
                    args.get(2).copied().unwrap_or(0.0),
                );
                let (sin, cos) = angle.sin_cos();
                let rot = Affine {
                    a: cos,
                    b: sin,
                    c: -sin,
                    d: cos,
                    ..Affine::IDENTITY
                };
                let to_origin = Affine {
                    e: -cx,
                    f: -cy,
                    ..Affine::IDENTITY
                };
                let back = Affine {
                    e: cx,
                    f: cy,
                    ..Affine::IDENTITY
                };
                back.mul(&rot).mul(&to_origin)
            }
            "matrix" if args.len() >= 6 => Affine {
                a: args[0],
                b: args[1],
                c: args[2],
                d: args[3],
                e: args[4],
                f: args[5],
            },
            "skewX" => Affine {
                c: args.first().copied().unwrap_or(0.0).to_radians().tan(),
                ..Affine::IDENTITY
            },
            "skewY" => Affine {
                b: args.first().copied().unwrap_or(0.0).to_radians().tan(),
                ..Affine::IDENTITY
            },
            _ => Affine::IDENTITY,
        };
        result = result.mul(&m);
    }
    result
}

// ---------------------------------------------------------------------
// Style inheritance and element traversal

/// Untagged straight sRGB color, components in `0.0..=1.0`.
type Rgb = [f32; 3];

const BLACK: Rgb = [0.0, 0.0, 0.0];

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineCap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy)]
struct StyleState {
    fill: Option<Rgb>,
    fill_opacity: f32,
    evenodd: bool,
    visible: bool,
    /// Cumulative element/group opacity (approximated multiplicatively
    /// down the tree; exact group compositing would need offscreen
    /// buffers).
    opacity: f32,
    stroke: Option<Rgb>,
    stroke_opacity: f32,
    stroke_width: f32,
    linecap: LineCap,
    /// Inherited CSS `color`, the target of `currentColor`.
    current_color: Rgb,
}

impl Default for StyleState {
    fn default() -> Self {
        // SVG defaults: filled black, nonzero rule, visible, no stroke.
        Self {
            fill: Some(BLACK),
            fill_opacity: 1.0,
            evenodd: false,
            visible: true,
            opacity: 1.0,
            stroke: None,
            stroke_opacity: 1.0,
            stroke_width: 1.0,
            linecap: LineCap::Butt,
            current_color: BLACK,
        }
    }
}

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
fn parse_color(value: &str) -> Option<Rgb> {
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
fn resolve_paint(value: &str, current: Rgb, gradients: &HashMap<String, Rgb>) -> Option<Rgb> {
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
fn gradient_colors(roots: &[Element]) -> HashMap<String, Rgb> {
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
fn opacity_value(value: &str) -> f32 {
    let value = value.trim();
    let (digits, percent) = match value.strip_suffix('%') {
        Some(digits) => (digits, true),
        None => (value, false),
    };
    let parsed = digits.trim().parse::<f32>().unwrap_or(1.0);
    let scaled = if percent { parsed / 100.0 } else { parsed };
    scaled.clamp(0.0, 1.0)
}

fn apply_element(
    element: &Element,
    parent: StyleState,
    parent_xform: Affine,
    gradients: &HashMap<String, Rgb>,
) -> (StyleState, bool, Affine) {
    let style = element
        .attrs
        .get("style")
        .map(|s| parse_style(s))
        .unwrap_or_default();
    let attrs = &element.attrs;
    let mut state = parent;
    if let Some(value) = prop(attrs, &style, "color") {
        state.current_color = parse_color(value).unwrap_or(parent.current_color);
    }
    if let Some(value) = prop(attrs, &style, "fill") {
        state.fill = resolve_paint(value, state.current_color, gradients);
    }
    if let Some(value) = prop(attrs, &style, "fill-opacity") {
        state.fill_opacity = opacity_value(value);
    }
    if let Some(value) = prop(attrs, &style, "fill-rule") {
        state.evenodd = value.trim().eq_ignore_ascii_case("evenodd");
    }
    if let Some(value) = prop(attrs, &style, "stroke") {
        state.stroke = resolve_paint(value, state.current_color, gradients);
    }
    if let Some(value) = prop(attrs, &style, "stroke-opacity") {
        state.stroke_opacity = opacity_value(value);
    }
    if let Some(value) = prop(attrs, &style, "stroke-width") {
        state.stroke_width = number_list(value).first().copied().unwrap_or(1.0).max(0.0);
    }
    if let Some(value) = prop(attrs, &style, "stroke-linecap") {
        state.linecap = if value.trim().eq_ignore_ascii_case("round") {
            LineCap::Round
        } else if value.trim().eq_ignore_ascii_case("square") {
            LineCap::Square
        } else {
            LineCap::Butt
        };
    }
    if let Some(value) = prop(attrs, &style, "opacity") {
        state.opacity = parent.opacity * opacity_value(value);
    }
    if let Some(value) = prop(attrs, &style, "visibility") {
        let value = value.trim().to_ascii_lowercase();
        state.visible = value != "hidden" && value != "collapse";
    }
    let hidden = prop(attrs, &style, "display")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"));
    let own = prop(attrs, &style, "transform")
        .map(parse_transform)
        .unwrap_or(Affine::IDENTITY);
    (state, hidden, parent_xform.mul(&own))
}

fn is_skipped_tag(tag: &str) -> bool {
    if tag.contains(':') {
        return true;
    }
    matches!(
        tag,
        "defs"
            | "clippath"
            | "mask"
            | "pattern"
            | "marker"
            | "lineargradient"
            | "radialgradient"
            | "filter"
            | "style"
            | "metadata"
            | "title"
            | "desc"
            | "script"
            | "symbol"
            | "image"
            | "text"
            | "tspan"
            | "foreignobject"
            | "namedview"
            | "rdf"
    )
}

fn find_by_id<'a>(elements: &'a [Element], id: &str) -> Option<&'a Element> {
    for element in elements {
        if element
            .attrs
            .get("id")
            .is_some_and(|value| value.trim() == id)
        {
            return Some(element);
        }
        if let Some(found) = find_by_id(&element.children, id) {
            return Some(found);
        }
    }
    None
}

/// One paintable shape: polygons (already transformed), the fill
/// rule, effective opacity, and paint color.
struct PaintedShape {
    polygons: Vec<Vec<Pt>>,
    evenodd: bool,
    opacity: f32,
    color: Rgb,
}

type SvgShapes = Vec<PaintedShape>;

#[allow(clippy::too_many_arguments)]
fn collect_elements(
    elements: &[Element],
    all_roots: &[Element],
    gradients: &HashMap<String, Rgb>,
    parent_state: StyleState,
    parent_xform: Affine,
    tol: f32,
    depth: u32,
    out: &mut SvgShapes,
) {
    for element in elements {
        collect_element(
            element,
            all_roots,
            gradients,
            parent_state,
            parent_xform,
            tol,
            depth,
            out,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_element(
    element: &Element,
    all_roots: &[Element],
    gradients: &HashMap<String, Rgb>,
    parent_state: StyleState,
    parent_xform: Affine,
    tol: f32,
    depth: u32,
    out: &mut SvgShapes,
) {
    if is_skipped_tag(&element.tag) {
        return;
    }
    let (state, hidden, xform) = apply_element(element, parent_state, parent_xform, gradients);
    if hidden || state.opacity <= 0.0 {
        return;
    }

    match element.tag.as_str() {
        "use" => {
            if depth >= MAX_DEPTH {
                return;
            }
            let Some(id) = element
                .attrs
                .iter()
                .find(|(key, _)| key.as_str() == "href" || key.ends_with(":href"))
                .map(|(_, value)| value.trim())
                .and_then(|href| href.strip_prefix('#'))
            else {
                return;
            };
            let Some(target) = find_by_id(all_roots, id) else {
                return;
            };
            let x = number_attr(&element.attrs, "x").unwrap_or(0.0);
            let y = number_attr(&element.attrs, "y").unwrap_or(0.0);
            let translated = xform.mul(&Affine {
                e: x,
                f: y,
                ..Affine::IDENTITY
            });
            if target.tag == "symbol" || target.tag == "svg" {
                let (target_state, target_hidden, target_xform) =
                    apply_element(target, state, translated, gradients);
                if !target_hidden && target_state.opacity > 0.0 {
                    collect_elements(
                        &target.children,
                        all_roots,
                        gradients,
                        target_state,
                        target_xform,
                        tol,
                        depth + 1,
                        out,
                    );
                }
            } else {
                collect_element(
                    target,
                    all_roots,
                    gradients,
                    state,
                    translated,
                    tol,
                    depth + 1,
                    out,
                );
            }
        }
        "path" | "rect" | "circle" | "ellipse" | "polygon" | "polyline" => {
            if !state.visible {
                return;
            }
            let polygons = match element.tag.as_str() {
                "path" => element
                    .attrs
                    .get("d")
                    .map(|d| flatten_path(d, tol))
                    .unwrap_or_default(),
                "rect" => build_rect(&element.attrs, tol),
                "circle" => build_ellipse(&element.attrs, true, tol),
                "ellipse" => build_ellipse(&element.attrs, false, tol),
                "polygon" => build_polygon(&element.attrs, true),
                _ => build_polygon(&element.attrs, false),
            };
            if polygons.is_empty() {
                return;
            }
            let transform = |polys: Vec<Vec<Pt>>| -> Vec<Vec<Pt>> {
                polys
                    .into_iter()
                    .map(|polygon| {
                        polygon
                            .into_iter()
                            .map(|point| xform.apply(point))
                            .collect()
                    })
                    .collect()
            };
            let fill_opacity = state.opacity * state.fill_opacity;
            if let Some(color) = state.fill
                && fill_opacity > 0.0
            {
                out.push(PaintedShape {
                    polygons: transform(polygons.clone()),
                    evenodd: state.evenodd,
                    opacity: fill_opacity,
                    color,
                });
            }
            let stroke_opacity = state.opacity * state.stroke_opacity;
            if let Some(color) = state.stroke
                && stroke_opacity > 0.0
                && state.stroke_width > 0.0
            {
                let outline = stroke_outline(&polygons, state.stroke_width, state.linecap, tol);
                if !outline.is_empty() {
                    out.push(PaintedShape {
                        polygons: transform(outline),
                        evenodd: false,
                        opacity: stroke_opacity,
                        color,
                    });
                }
            }
        }
        _ => {
            if depth < MAX_DEPTH {
                collect_elements(
                    &element.children,
                    all_roots,
                    gradients,
                    state,
                    xform,
                    tol,
                    depth + 1,
                    out,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------
// Shape builders

fn arc_step(radius: f32, tol: f32) -> f32 {
    if radius > tol && tol > 0.0 {
        // Sagitta <= tol: r * (1 - cos(step/2)) <= tol.
        (2.0 * (1.0 - tol / radius).clamp(-1.0, 1.0).acos())
            .clamp(0.02, std::f32::consts::FRAC_PI_2)
    } else {
        std::f32::consts::FRAC_PI_2
    }
}

fn build_rect(attrs: &HashMap<String, String>, tol: f32) -> Vec<Vec<Pt>> {
    let x = number_attr(attrs, "x").unwrap_or(0.0);
    let y = number_attr(attrs, "y").unwrap_or(0.0);
    let width = number_attr(attrs, "width").unwrap_or(0.0);
    let height = number_attr(attrs, "height").unwrap_or(0.0);
    if width <= 0.0 || height <= 0.0 {
        return Vec::new();
    }
    let rx_attr = number_attr(attrs, "rx").filter(|v| *v > 0.0);
    let ry_attr = number_attr(attrs, "ry").filter(|v| *v > 0.0);
    let (mut rx, mut ry) = match (rx_attr, ry_attr) {
        (Some(rx), Some(ry)) => (rx, ry),
        (Some(rx), None) => (rx, rx),
        (None, Some(ry)) => (ry, ry),
        (None, None) => (0.0, 0.0),
    };
    rx = rx.min(width / 2.0).max(0.0);
    ry = ry.min(height / 2.0).max(0.0);
    if rx <= 0.0 || ry <= 0.0 {
        return vec![vec![
            (x, y),
            (x + width, y),
            (x + width, y + height),
            (x, y + height),
            (x, y),
        ]];
    }
    let steps = (std::f32::consts::FRAC_PI_2 / arc_step(rx.max(ry), tol * 0.25)).ceil() as usize;
    let steps = steps.clamp(2, 32);
    let mut points = Vec::new();
    let corner = |cx: f32, cy: f32, start: f32, points: &mut Vec<Pt>| {
        for k in 0..=steps {
            let angle = start + std::f32::consts::FRAC_PI_2 * k as f32 / steps as f32;
            points.push((cx + rx * angle.cos(), cy + ry * angle.sin()));
        }
    };
    points.push((x + rx, y));
    points.push((x + width - rx, y));
    corner(
        x + width - rx,
        y + ry,
        -std::f32::consts::FRAC_PI_2,
        &mut points,
    );
    points.push((x + width, y + height - ry));
    corner(x + width - rx, y + height - ry, 0.0, &mut points);
    points.push((x + rx, y + height));
    corner(
        x + rx,
        y + height - ry,
        std::f32::consts::FRAC_PI_2,
        &mut points,
    );
    points.push((x, y + ry));
    corner(x + rx, y + ry, std::f32::consts::PI, &mut points);
    if let Some(first) = points.first().copied() {
        points.push(first);
    }
    vec![points]
}

fn build_ellipse(attrs: &HashMap<String, String>, circle: bool, tol: f32) -> Vec<Vec<Pt>> {
    let cx = number_attr(attrs, "cx").unwrap_or(0.0);
    let cy = number_attr(attrs, "cy").unwrap_or(0.0);
    let (rx, ry) = if circle {
        let r = number_attr(attrs, "r").unwrap_or(0.0);
        (r, r)
    } else {
        (
            number_attr(attrs, "rx").unwrap_or(0.0),
            number_attr(attrs, "ry").unwrap_or(0.0),
        )
    };
    if rx <= 0.0 || ry <= 0.0 {
        return Vec::new();
    }
    let step = arc_step(rx.max(ry), tol * 0.25);
    let steps = ((std::f32::consts::TAU / step).ceil() as usize).clamp(12, 256);
    let mut polygon = Vec::with_capacity(steps);
    for k in 0..=steps {
        let angle = std::f32::consts::TAU * k as f32 / steps as f32;
        polygon.push((cx + rx * angle.cos(), cy + ry * angle.sin()));
    }
    vec![polygon]
}

fn build_polygon(attrs: &HashMap<String, String>, closed: bool) -> Vec<Vec<Pt>> {
    let Some(raw) = attrs.get("points") else {
        return Vec::new();
    };
    let numbers = number_list(raw);
    let points: Vec<Pt> = (0..numbers.len() / 2)
        .map(|i| (numbers[2 * i], numbers[2 * i + 1]))
        .collect();
    if points.len() < 3 {
        return Vec::new();
    }
    let mut points = points;
    if closed && let Some(first) = points.first().copied() {
        points.push(first);
    }
    vec![points]
}

/// Signed area of a polygon (positive = counter-clockwise).
fn signed_area(points: &[Pt]) -> f32 {
    let mut sum = 0.0;
    for i in 0..points.len() {
        let a = points[i];
        let b = points[(i + 1) % points.len()];
        sum += a.0 * b.1 - b.0 * a.1;
    }
    sum / 2.0
}

/// Pushes a polygon normalized to counter-clockwise winding, so
/// overlapping stroke pieces union correctly under nonzero fill.
fn push_ccw(out: &mut Vec<Vec<Pt>>, mut polygon: Vec<Pt>) {
    if signed_area(&polygon) < 0.0 {
        polygon.reverse();
    }
    out.push(polygon);
}

fn circle_polygon(center: Pt, radius: f32, tol: f32) -> Vec<Pt> {
    let step = arc_step(radius, tol);
    let steps = ((std::f32::consts::TAU / step).ceil() as usize).clamp(8, 64);
    (0..steps)
        .map(|k| {
            let angle = std::f32::consts::TAU * k as f32 / steps as f32;
            (
                center.0 + radius * angle.cos(),
                center.1 + radius * angle.sin(),
            )
        })
        .collect()
}

fn segment_quad(a: Pt, b: Pt, half: f32) -> Vec<Pt> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = (dx * dx + dy * dy).sqrt();
    if len <= 1e-6 {
        return Vec::new();
    }
    let (nx, ny) = (-dy / len * half, dx / len * half);
    vec![
        (a.0 + nx, a.1 + ny),
        (b.0 + nx, b.1 + ny),
        (b.0 - nx, b.1 - ny),
        (a.0 - nx, a.1 - ny),
    ]
}

/// Approximates a stroke as the union of one quad per segment plus a
/// disc at every join (round join) and at round caps. Butt caps add
/// nothing; square caps extend the end segment by half its width.
/// Dash patterns, miter limits, and gradients are ignored.
fn stroke_outline(polys: &[Vec<Pt>], width: f32, cap: LineCap, tol: f32) -> Vec<Vec<Pt>> {
    let half = width / 2.0;
    let mut out = Vec::new();
    if half <= 0.0 {
        return out;
    }
    for poly in polys {
        let mut pts: Vec<Pt> = Vec::with_capacity(poly.len());
        for &point in poly {
            if pts.last().is_none_or(|last| dist(*last, point) > 1e-5) {
                pts.push(point);
            }
        }
        let closed = pts.len() > 2 && dist(pts[0], pts[pts.len() - 1]) <= 1e-5;
        if closed {
            pts.pop();
        }
        if pts.len() < 2 {
            continue;
        }
        let count = pts.len();
        let segments = if closed { count } else { count - 1 };
        for i in 0..segments {
            let quad = segment_quad(pts[i], pts[(i + 1) % count], half);
            if !quad.is_empty() {
                push_ccw(&mut out, quad);
            }
        }
        let joins: Vec<usize> = if closed {
            (0..count).collect()
        } else {
            (1..count - 1).collect()
        };
        for i in joins {
            push_ccw(&mut out, circle_polygon(pts[i], half, tol));
        }
        if !closed {
            match cap {
                LineCap::Butt => {}
                LineCap::Round => {
                    push_ccw(&mut out, circle_polygon(pts[0], half, tol));
                    push_ccw(&mut out, circle_polygon(pts[count - 1], half, tol));
                }
                LineCap::Square => {
                    for (end, inner) in [(pts[0], pts[1]), (pts[count - 1], pts[count - 2])] {
                        let (dx, dy) = (end.0 - inner.0, end.1 - inner.1);
                        let len = (dx * dx + dy * dy).sqrt();
                        if len <= 1e-6 {
                            continue;
                        }
                        let (ux, uy) = (dx / len, dy / len);
                        let extended = (end.0 + ux * half, end.1 + uy * half);
                        let quad = segment_quad(end, extended, half);
                        if !quad.is_empty() {
                            push_ccw(&mut out, quad);
                        }
                    }
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------
// Path flattening

struct PathTokens {
    chars: Vec<char>,
    pos: usize,
}

impl PathTokens {
    fn skip_separators(&mut self) {
        while self.pos < self.chars.len()
            && (self.chars[self.pos].is_whitespace() || self.chars[self.pos] == ',')
        {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<char> {
        self.skip_separators();
        self.chars.get(self.pos).copied()
    }

    fn next_command(&mut self) -> Option<char> {
        let c = self.peek()?;
        if c.is_ascii_alphabetic() {
            self.pos += 1;
            Some(c)
        } else {
            None
        }
    }

    fn number(&mut self) -> Option<f32> {
        self.skip_separators();
        let start = self.pos;
        if self.pos < self.chars.len()
            && (self.chars[self.pos] == '-' || self.chars[self.pos] == '+')
        {
            self.pos += 1;
        }
        let mut seen_digit = false;
        while self.pos < self.chars.len() && self.chars[self.pos].is_ascii_digit() {
            self.pos += 1;
            seen_digit = true;
        }
        if self.pos < self.chars.len() && self.chars[self.pos] == '.' {
            self.pos += 1;
            while self.pos < self.chars.len() && self.chars[self.pos].is_ascii_digit() {
                self.pos += 1;
                seen_digit = true;
            }
        }
        if !seen_digit {
            self.pos = start;
            return None;
        }
        if self.pos < self.chars.len()
            && (self.chars[self.pos] == 'e' || self.chars[self.pos] == 'E')
        {
            let save = self.pos;
            self.pos += 1;
            if self.pos < self.chars.len()
                && (self.chars[self.pos] == '-' || self.chars[self.pos] == '+')
            {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.pos < self.chars.len() && self.chars[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == exp_start {
                self.pos = save;
            }
        }
        self.chars[start..self.pos]
            .iter()
            .collect::<String>()
            .parse::<f32>()
            .ok()
    }

    fn flag(&mut self) -> Option<bool> {
        self.skip_separators();
        match self.chars.get(self.pos) {
            Some('0') => {
                self.pos += 1;
                Some(false)
            }
            Some('1') => {
                self.pos += 1;
                Some(true)
            }
            _ => None,
        }
    }
}

fn dist(a: Pt, b: Pt) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

fn flatten_cubic(out: &mut Vec<Pt>, p0: Pt, p1: Pt, p2: Pt, p3: Pt, tol: f32, depth: u32) {
    let chord = dist(p0, p3);
    let (d1, d2) = if chord > 1e-6 {
        (
            ((p1.0 - p0.0) * (p3.1 - p0.1) - (p1.1 - p0.1) * (p3.0 - p0.0)).abs() / chord,
            ((p2.0 - p0.0) * (p3.1 - p0.1) - (p2.1 - p0.1) * (p3.0 - p0.0)).abs() / chord,
        )
    } else {
        (dist(p0, p1), dist(p0, p2))
    };
    if d1.max(d2) <= tol || depth >= 10 {
        out.push(p3);
        return;
    }
    let mid = |a: Pt, b: Pt| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let m01 = mid(p0, p1);
    let m12 = mid(p1, p2);
    let m23 = mid(p2, p3);
    let m012 = mid(m01, m12);
    let m123 = mid(m12, m23);
    let m = mid(m012, m123);
    flatten_cubic(out, p0, m01, m012, m, tol, depth + 1);
    flatten_cubic(out, m, m123, m23, p3, tol, depth + 1);
}

fn flatten_quad(out: &mut Vec<Pt>, p0: Pt, p1: Pt, p2: Pt, tol: f32, depth: u32) {
    let c1 = ((p0.0 + 2.0 * p1.0) / 3.0, (p0.1 + 2.0 * p1.1) / 3.0);
    let c2 = ((p2.0 + 2.0 * p1.0) / 3.0, (p2.1 + 2.0 * p1.1) / 3.0);
    flatten_cubic(out, p0, c1, c2, p2, tol, depth);
}

/// Elliptical arc endpoints -> sampled points (spec F.6.5),
/// excluding the start point, including the end point.
#[allow(clippy::too_many_arguments)]
fn flatten_arc(
    out: &mut Vec<Pt>,
    from: Pt,
    to: Pt,
    rx_in: f32,
    ry_in: f32,
    angle_deg: f32,
    large_arc: bool,
    sweep: bool,
    tol: f32,
) {
    let (mut rx, mut ry) = (rx_in.abs(), ry_in.abs());
    if rx == 0.0 || ry == 0.0 || dist(from, to) == 0.0 {
        out.push(to);
        return;
    }
    let phi = angle_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let dx = (from.0 - to.0) / 2.0;
    let dy = (from.1 - to.1) / 2.0;
    let x1p = cos_phi * dx + sin_phi * dy;
    let y1p = -sin_phi * dx + cos_phi * dy;
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = (rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p).max(0.0);
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let mut co = (num / den.max(1e-12)).sqrt();
    if large_arc == sweep {
        co = -co;
    }
    let cxp = co * rx * y1p / ry;
    let cyp = -co * ry * x1p / rx;
    let cx = cos_phi * cxp - sin_phi * cyp + (from.0 + to.0) / 2.0;
    let cy = sin_phi * cxp + cos_phi * cyp + (from.1 + to.1) / 2.0;
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| -> f32 {
        let dot = ((ux * vx + uy * vy) / (ux.hypot(uy) * vx.hypot(vy)).max(1e-12)).clamp(-1.0, 1.0);
        let mut a = dot.acos();
        if ux * vy - uy * vx < 0.0 {
            a = -a;
        }
        a
    };
    let theta1 = angle(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut dtheta = angle(
        (x1p - cxp) / rx,
        (y1p - cyp) / ry,
        (-x1p - cxp) / rx,
        (-y1p - cyp) / ry,
    );
    if !sweep && dtheta > 0.0 {
        dtheta -= std::f32::consts::TAU;
    }
    if sweep && dtheta < 0.0 {
        dtheta += std::f32::consts::TAU;
    }
    let step = arc_step(rx.max(ry), tol * 0.5);
    let segments = ((dtheta.abs() / step).ceil() as usize).clamp(1, 256);
    for i in 1..=segments {
        let t = theta1 + dtheta * i as f32 / segments as f32;
        let (ex, ey) = (rx * t.cos(), ry * t.sin());
        out.push((
            cos_phi * ex - sin_phi * ey + cx,
            sin_phi * ex + cos_phi * ey + cy,
        ));
    }
}

/// Flattens path data into closed-for-fill subpaths (points in user space,
/// before the element/viewBox transforms).
fn flatten_path(d: &str, tol: f32) -> Vec<Vec<Pt>> {
    let mut tokens = PathTokens {
        chars: d.chars().collect(),
        pos: 0,
    };
    let mut subpaths: Vec<Vec<Pt>> = Vec::new();
    let mut current: Vec<Pt> = Vec::new();
    let mut cur: Pt = (0.0, 0.0);
    let mut start: Pt = (0.0, 0.0);
    let mut last_cubic_ctrl: Option<Pt> = None;
    let mut last_quad_ctrl: Option<Pt> = None;
    let mut cmd: Option<char> = None;

    let finish = |subpaths: &mut Vec<Vec<Pt>>, current: &mut Vec<Pt>| {
        if current.len() >= 2 {
            subpaths.push(std::mem::take(current));
        } else {
            current.clear();
        }
    };

    while let Some(c) = tokens.peek() {
        let command = if c.is_ascii_alphabetic() {
            tokens.next_command()
        } else {
            match cmd {
                Some('M') => Some('L'),
                Some('m') => Some('l'),
                // A closepath takes no operands; stray numbers would loop.
                Some('Z' | 'z') => None,
                other => other,
            }
        };
        if command.is_none() && !c.is_ascii_alphabetic() {
            break;
        }
        let Some(command) = command else { break };
        cmd = Some(command);
        let rel = command.is_lowercase();
        let pt = |x: f32, y: f32, cur: Pt| {
            if rel { (cur.0 + x, cur.1 + y) } else { (x, y) }
        };
        match command.to_ascii_uppercase() {
            'M' => {
                let (Some(x), Some(y)) = (tokens.number(), tokens.number()) else {
                    break;
                };
                finish(&mut subpaths, &mut current);
                cur = pt(x, y, cur);
                start = cur;
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            'L' => {
                let (Some(x), Some(y)) = (tokens.number(), tokens.number()) else {
                    break;
                };
                cur = pt(x, y, cur);
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            'H' => {
                let Some(x) = tokens.number() else { break };
                cur = (pt(x, cur.1, cur).0, cur.1);
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            'V' => {
                let Some(y) = tokens.number() else { break };
                cur = (cur.0, pt(cur.0, y, cur).1);
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            'C' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x3), Some(y3)) = (
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                ) else {
                    break;
                };
                let (p1, p2, p3) = (pt(x1, y1, cur), pt(x2, y2, cur), pt(x3, y3, cur));
                flatten_cubic(&mut current, cur, p1, p2, p3, tol, 0);
                last_cubic_ctrl = Some(p2);
                last_quad_ctrl = None;
                cur = p3;
            }
            'S' => {
                let (Some(x2), Some(y2), Some(x3), Some(y3)) = (
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                ) else {
                    break;
                };
                let p1 = match last_cubic_ctrl {
                    Some(ctrl) => (2.0 * cur.0 - ctrl.0, 2.0 * cur.1 - ctrl.1),
                    None => cur,
                };
                let (p2, p3) = (pt(x2, y2, cur), pt(x3, y3, cur));
                flatten_cubic(&mut current, cur, p1, p2, p3, tol, 0);
                last_cubic_ctrl = Some(p2);
                last_quad_ctrl = None;
                cur = p3;
            }
            'Q' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                ) else {
                    break;
                };
                let (p1, p2) = (pt(x1, y1, cur), pt(x2, y2, cur));
                flatten_quad(&mut current, cur, p1, p2, tol, 0);
                last_quad_ctrl = Some(p1);
                last_cubic_ctrl = None;
                cur = p2;
            }
            'T' => {
                let (Some(x2), Some(y2)) = (tokens.number(), tokens.number()) else {
                    break;
                };
                let p1 = match last_quad_ctrl {
                    Some(ctrl) => (2.0 * cur.0 - ctrl.0, 2.0 * cur.1 - ctrl.1),
                    None => cur,
                };
                let p2 = pt(x2, y2, cur);
                flatten_quad(&mut current, cur, p1, p2, tol, 0);
                last_quad_ctrl = Some(p1);
                last_cubic_ctrl = None;
                cur = p2;
            }
            'A' => {
                let (Some(rx), Some(ry), Some(rot), Some(large), Some(sweep), Some(x), Some(y)) = (
                    tokens.number(),
                    tokens.number(),
                    tokens.number(),
                    tokens.flag(),
                    tokens.flag(),
                    tokens.number(),
                    tokens.number(),
                ) else {
                    break;
                };
                let to = pt(x, y, cur);
                flatten_arc(&mut current, cur, to, rx, ry, rot, large, sweep, tol);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                cur = to;
            }
            'Z' => {
                if let Some(first) = current.first().copied()
                    && cur != first
                {
                    current.push(first);
                }
                cur = start;
                finish(&mut subpaths, &mut current);
                current.push(cur);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            _ => break,
        }
    }
    finish(&mut subpaths, &mut current);
    subpaths
}

// ---------------------------------------------------------------------
// Rasterization

/// One paintable shape in device coordinates: polygons, fill rule,
/// effective opacity, and paint color.
struct Shape {
    polygons: Vec<Vec<Pt>>,
    evenodd: bool,
    opacity: f32,
    color: Rgb,
}

/// Parses the SVG subset and rasterizes it to a cropped alpha mask
/// with `pixel_size` as its longest side.
pub(crate) fn rasterize_svg(bytes: &[u8], pixel_size: u32) -> Option<IconMask> {
    let image = rasterize_uncropped(bytes, pixel_size)?;
    let alpha = image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| px[3])
        .collect();
    crate::icon::crop_to_contents(IconMask {
        width: image.width,
        height: image.height,
        alpha,
    })
}

/// Rasterizes the SVG subset to a cropped, premultiplied RGBA image.
pub(crate) fn rasterize_svg_color(bytes: &[u8], pixel_size: u32) -> Option<IconImage> {
    crate::icon::crop_image(rasterize_uncropped(bytes, pixel_size)?)
}

/// Rasterizes to the full viewBox canvas as premultiplied RGBA. The
/// `tintable` flag reports whether every painted shape is achromatic
/// (symbolic line art that callers tint).
fn rasterize_uncropped(bytes: &[u8], pixel_size: u32) -> Option<IconImage> {
    if pixel_size == 0 || bytes.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    let roots = parse_elements(&text);
    let root = roots.iter().find(|element| element.tag == "svg")?;
    let (min_x, min_y, vb_w, vb_h) = parse_view_box(root)?;
    if vb_w <= 0.0 || vb_h <= 0.0 {
        return None;
    }

    let tol = (vb_w.min(vb_h).max(1.0) / (pixel_size as f32 * SUPERSAMPLE as f32 * 2.0))
        .clamp(0.005, 2.0);
    let gradients = gradient_colors(&roots);
    let (root_state, root_hidden, root_xform) =
        apply_element(root, StyleState::default(), Affine::IDENTITY, &gradients);
    if root_hidden {
        return None;
    }
    let mut shapes_user: SvgShapes = Vec::new();
    collect_elements(
        &root.children,
        &roots,
        &gradients,
        root_state,
        root_xform,
        tol,
        0,
        &mut shapes_user,
    );
    if shapes_user.is_empty() {
        return None;
    }

    let scale = pixel_size as f32 / vb_w.max(vb_h);
    let (out_w, out_h) = (
        ((vb_w * scale).round() as u32).max(1),
        ((vb_h * scale).round() as u32).max(1),
    );
    let to_device = |point: Pt| -> Pt {
        (
            (point.0 - min_x) * scale * SUPERSAMPLE as f32,
            (point.1 - min_y) * scale * SUPERSAMPLE as f32,
        )
    };
    let shapes: Vec<Shape> = shapes_user
        .into_iter()
        .map(|shape| Shape {
            polygons: shape
                .polygons
                .into_iter()
                .map(|polygon| polygon.into_iter().map(to_device).collect())
                .collect(),
            evenodd: shape.evenodd,
            opacity: shape.opacity,
            color: shape.color,
        })
        .collect();
    // Tintable only when every paint is achromatic: a colorful logo
    // must keep its own palette, while symbolic line art follows the
    // panel color.
    let tintable = shapes.iter().all(|shape| {
        let (r, g, b) = (shape.color[0], shape.color[1], shape.color[2]);
        r.max(g).max(b) - r.min(g).min(b) <= 0.08
    });

    let (sw, sh) = (
        (out_w * SUPERSAMPLE) as usize,
        (out_h * SUPERSAMPLE) as usize,
    );
    // Premultiplied RGBA at supersample resolution.
    let mut coverage = vec![[0f32; 4]; sw * sh];
    for shape in &shapes {
        // All subpaths of a shape fill together: evenodd holes and
        // nonzero winding only make sense across the whole shape.
        let mut edges: Vec<(Pt, Pt)> = Vec::new();
        for polygon in &shape.polygons {
            edges.extend(
                polygon
                    .iter()
                    .zip(polygon.iter().skip(1).chain(polygon.iter().take(1)))
                    .map(|(a, b)| (*a, *b)),
            );
        }
        fill_edges(
            &mut coverage,
            sw,
            sh,
            &edges,
            shape.evenodd,
            shape.opacity,
            shape.color,
        );
    }
    let mut rgba = vec![0u8; (out_w * out_h * 4) as usize];
    let ss = SUPERSAMPLE as usize;
    for y in 0..out_h as usize {
        for x in 0..out_w as usize {
            let mut sum = [0f32; 4];
            for dy in 0..ss {
                for dx in 0..ss {
                    let px = coverage[(y * ss + dy) * sw + x * ss + dx];
                    for c in 0..4 {
                        sum[c] += px[c];
                    }
                }
            }
            for c in 0..4 {
                rgba[(y * out_w as usize + x) * 4 + c] =
                    (sum[c] * 255.0 / (SUPERSAMPLE * SUPERSAMPLE) as f32).round() as u8;
            }
        }
    }
    Some(IconImage {
        width: out_w,
        height: out_h,
        rgba,
        tintable,
    })
}

fn parse_view_box(root: &Element) -> Option<(f32, f32, f32, f32)> {
    if let Some(view_box) = root.attrs.get("viewbox") {
        let numbers = number_list(view_box);
        if numbers.len() == 4 {
            return Some((numbers[0], numbers[1], numbers[2], numbers[3]));
        }
    }
    let width = number_attr(&root.attrs, "width")?;
    let height = number_attr(&root.attrs, "height")?;
    if width > 0.0 && height > 0.0 {
        Some((0.0, 0.0, width, height))
    } else {
        None
    }
}

/// Scanline-fills a shape's edges, compositing each covered span into
/// the premultiplied RGBA accumulator with `opacity` (source-over at
/// supersample resolution; the grid is downsampled afterwards).
#[allow(clippy::too_many_arguments)]
fn fill_edges(
    coverage: &mut [[f32; 4]],
    grid_w: usize,
    grid_h: usize,
    edges: &[(Pt, Pt)],
    evenodd: bool,
    opacity: f32,
    color: Rgb,
) {
    if edges.len() < 3 {
        return;
    }
    let mut crossings: Vec<(f32, i32)> = Vec::new();
    for row in 0..grid_h {
        crossings.clear();
        let yc = row as f32 + 0.5;
        for &(a, b) in edges {
            let (x0, y0) = a;
            let (x1, y1) = b;
            if (y0 <= yc && y1 > yc) || (y1 <= yc && y0 > yc) {
                let x = x0 + (yc - y0) * (x1 - x0) / (y1 - y0);
                crossings.push((x, if y1 > y0 { 1 } else { -1 }));
            }
        }
        if crossings.len() < 2 {
            continue;
        }
        crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let fill_span = |coverage: &mut [[f32; 4]], xa: f32, xb: f32| {
            let start = ((xa - 0.5).ceil() as i32).max(0);
            let end = ((xb - 0.5).ceil() as i32).min(grid_w as i32);
            for px in start..end {
                let dst = &mut coverage[row * grid_w + px as usize];
                if opacity >= 1.0 {
                    *dst = [color[0], color[1], color[2], 1.0];
                } else {
                    let inv = 1.0 - opacity;
                    for c in 0..3 {
                        dst[c] = color[c] * opacity + dst[c] * inv;
                    }
                    dst[3] = opacity + dst[3] * inv;
                }
            }
        };
        if evenodd {
            for pair in crossings.chunks(2) {
                if pair.len() == 2 {
                    fill_span(coverage, pair[0].0, pair[1].0);
                }
            }
        } else {
            let mut winding = 0i32;
            for i in 0..crossings.len() {
                winding += crossings[i].1;
                if winding != 0 && i + 1 < crossings.len() {
                    fill_span(coverage, crossings[i].0, crossings[i + 1].0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask_alpha(mask: &IconMask, x: u32, y: u32) -> u8 {
        mask.alpha[(y * mask.width + x) as usize]
    }

    #[test]
    fn defs_and_pattern_shapes_are_not_painted() {
        let svg = br#"<svg viewBox="0 0 24 24"><defs><pattern id="p"><rect width="24" height="24"/></pattern></defs><path d="M4 4H10V10H4Z"/></svg>"#;
        let mask = rasterize_svg(svg, 24).unwrap();
        assert_eq!((mask.width, mask.height), (6, 6));
    }

    #[test]
    fn nested_group_transforms_and_styles_inherit() {
        let svg = br#"<svg viewBox="0 0 24 24"><g transform="translate(4 4)" style="fill-rule:evenodd"><g transform="scale(2)"><path d="M0 0H4V4H0Z M1 1H3V3H1Z"/></g></g></svg>"#;
        let mask = rasterize_svg(svg, 24).unwrap();
        assert_eq!((mask.width, mask.height), (8, 8));
        assert_eq!(mask_alpha(&mask, 0, 0), 255);
        // Inner square is a hole via inherited evenodd.
        assert_eq!(mask_alpha(&mask, 4, 4), 0);
    }

    #[test]
    fn fill_none_without_stroke_is_skipped() {
        let svg = br#"<svg viewBox="0 0 24 24"><path style="fill:none;stroke:none" d="M0 0H24V24H0Z"/><path fill="none" d="M0 0H24V24H0Z"/><rect x="4" y="4" width="4" height="4"/></svg>"#;
        let mask = rasterize_svg(svg, 24).unwrap();
        assert_eq!((mask.width, mask.height), (4, 4));
    }

    #[test]
    fn fill_none_with_stroke_draws_the_outline() {
        // A 12x12 square outline stroked 2 wide: hollow center, painted rim.
        let svg = br##"<svg viewBox="0 0 24 24"><path fill="none" stroke="#000" stroke-width="2" d="M6 6H18V18H6Z"/></svg>"##;
        let mask = rasterize_svg(svg, 24).unwrap();
        assert_eq!((mask.width, mask.height), (14, 14));
        // Mid-edge is fully covered; the round-joined corner is
        // antialiased; the interior stays hollow.
        assert_eq!(mask_alpha(&mask, 7, 0), 255);
        assert!(mask_alpha(&mask, 0, 0) > 128);
        assert_eq!(mask_alpha(&mask, 7, 7), 0);
    }

    #[test]
    fn opacity_scales_coverage_and_groups_multiply() {
        let half = rasterize_svg(
            br#"<svg viewBox="0 0 24 24"><rect width="24" height="24" opacity="0.5"/></svg>"#,
            24,
        )
        .unwrap();
        let value = mask_alpha(&half, 12, 12);
        assert!((120..=135).contains(&value), "half opacity got {value}");

        let quarter = rasterize_svg(
            br#"<svg viewBox="0 0 24 24"><g opacity="0.5"><rect width="24" height="24" fill-opacity="0.5"/></g></svg>"#,
            24,
        )
        .unwrap();
        let value = mask_alpha(&quarter, 12, 12);
        assert!((55..=70).contains(&value), "quarter opacity got {value}");
    }

    #[test]
    fn rounded_rect_has_transparent_corners() {
        let svg =
            br#"<svg viewBox="0 0 24 24"><rect x="2" y="2" width="20" height="20" rx="5"/></svg>"#;
        let mask = rasterize_svg(svg, 24).unwrap();
        assert_eq!((mask.width, mask.height), (20, 20));
        assert_eq!(mask_alpha(&mask, 0, 0), 0);
        assert_eq!(mask_alpha(&mask, 10, 10), 255);
    }

    #[test]
    fn color_syntaxes_parse() {
        assert_eq!(parse_color("#f00"), Some([1.0, 0.0, 0.0]));
        assert_eq!(parse_color("#00ff0080"), Some([0.0, 1.0, 0.0]));
        assert_eq!(
            parse_color("rgb(0, 128, 255)"),
            Some([0.0, 128.0 / 255.0, 1.0])
        );
        assert_eq!(parse_color("white"), Some([1.0, 1.0, 1.0]));
        assert_eq!(parse_color("not-a-color"), None);
    }

    #[test]
    fn paints_carry_color_and_opacity() {
        let image = rasterize_uncropped(
            br##"<svg viewBox="0 0 4 4"><rect width="4" height="4" fill="#ff0000" fill-opacity="0.5"/></svg>"##,
            4,
        )
        .unwrap();
        // Premultiplied red at half alpha.
        assert_eq!(&image.rgba[..4], &[128, 0, 0, 128]);
        assert!(!image.tintable);
    }

    #[test]
    fn symbolic_palette_is_tintable_but_color_logos_are_not() {
        let gray = rasterize_uncropped(
            br##"<svg viewBox="0 0 4 4"><rect width="4" height="4" fill="#222"/></svg>"##,
            4,
        )
        .unwrap();
        assert!(gray.tintable);
        let red = rasterize_uncropped(
            br##"<svg viewBox="0 0 4 4"><rect width="4" height="4" fill="#ff0000"/></svg>"##,
            4,
        )
        .unwrap();
        assert!(!red.tintable);
    }

    #[test]
    fn gradient_paints_use_average_stop_color() {
        let image = rasterize_uncropped(
            br##"<svg viewBox="0 0 4 4"><defs><linearGradient id="g"><stop stop-color="#00ff00"/><stop stop-color="#00ff00"/></linearGradient></defs><rect width="4" height="4" fill="url(#g)"/></svg>"##,
            4,
        )
        .unwrap();
        assert_eq!(&image.rgba[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn current_color_resolves_through_groups() {
        let image = rasterize_uncropped(
            br##"<svg viewBox="0 0 4 4"><g color="#0000ff"><rect width="4" height="4" fill="currentColor"/></g></svg>"##,
            4,
        )
        .unwrap();
        assert_eq!(&image.rgba[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn stroke_only_shape_paints_its_stroke_color() {
        let image = rasterize_uncropped(
            br##"<svg viewBox="0 0 8 8"><path fill="none" stroke="#ff0000" stroke-width="2" d="M2 4H6"/></svg>"##,
            8,
        )
        .unwrap();
        let offset = (4 * 8 + 4) * 4;
        assert_eq!(&image.rgba[offset..offset + 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn polygon_stroke_closes_polyline_does_not() {
        let polygon = rasterize_svg(
            br##"<svg viewBox="0 0 24 24"><polygon points="2,2 22,2 12,22" fill="none" stroke="#000" stroke-width="2"/></svg>"##,
            24,
        )
        .unwrap();
        let polyline = rasterize_svg(
            br##"<svg viewBox="0 0 24 24"><polyline points="2,2 22,2 12,22" fill="none" stroke="#000" stroke-width="2"/></svg>"##,
            24,
        )
        .unwrap();
        // Midpoint of the closing edge (12,22)->(2,2): painted only for
        // the polygon.
        let px = |mask: &IconMask, x: u32, y: u32| mask_alpha(mask, x, y);
        assert!(px(&polygon, 7, 12) > 0);
        assert_eq!(px(&polyline, 7, 12), 0);
    }

    #[test]
    fn implicit_commands_after_closepath_do_not_hang() {
        // Stray numbers after Z used to repeat Z forever.
        let svg = br#"<svg viewBox="0 0 24 24"><path d="M4 4H20V20H4Z 1 1"/></svg>"#;
        let mask = rasterize_svg(svg, 24).unwrap();
        assert_eq!((mask.width, mask.height), (16, 16));
    }

    #[test]
    fn group_scale_scales_stroke_width() {
        // Stroke width is in local units, so the group scale doubles it.
        let svg = br##"<svg viewBox="0 0 24 24"><g transform="scale(2)"><path fill="none" stroke="#000" stroke-width="2" d="M3 3H8V8H3Z"/></g></svg>"##;
        let mask = rasterize_svg(svg, 24).unwrap();
        // Local 5x5 square outline, stroke 2, doubled: bbox 14x14.
        assert_eq!((mask.width, mask.height), (14, 14));
    }

    #[test]
    fn use_references_render_their_target() {
        let svg = br##"<svg viewBox="0 0 24 24"><defs><path id="sq" d="M0 0H4V4H0Z"/></defs><use href="#sq" x="5" y="6"/></svg>"##;
        let mask = rasterize_svg(svg, 24).unwrap();
        assert_eq!((mask.width, mask.height), (4, 4));
    }
}
