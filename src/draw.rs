//! Direct ARGB8888 drawing for the configurable bar and panel.

use crate::{
    config::{Color, Config, ModuleConfig, ModuleKind, TextStyle, Zone},
    metrics::SystemMetrics,
    text::TextRenderer,
};

/// Runtime values available to module templates.
pub(crate) struct BarData<'a> {
    pub(crate) workspace: &'a str,
    pub(crate) window_title: &'a str,
    pub(crate) window_class: &'a str,
    pub(crate) metrics: SystemMetrics,
    pub(crate) bluetooth_on: Option<bool>,
    pub(crate) notifications: u32,
}

/// Positions recorded while drawing, used for pointer hit testing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BarLayout {
    /// Left and right edge of every rendered Bluetooth module.
    pub(crate) bluetooth_boxes: Vec<(u32, u32)>,
}

impl BarLayout {
    /// Returns true when bar-local `(x, y)` is over a Bluetooth module.
    pub(crate) fn over_bluetooth(&self, x: f64, y: f64, bar_height: u32) -> bool {
        y >= 0.0
            && y < bar_height as f64
            && self
                .bluetooth_boxes
                .iter()
                .any(|(left, right)| x >= *left as f64 && x <= *right as f64)
    }

    pub(crate) fn bluetooth_trigger(&self) -> Option<u32> {
        self.bluetooth_boxes.first().map(|(left, _)| *left)
    }

    /// True when at least one Bluetooth module was actually rendered.
    pub(crate) fn has_bluetooth(&self) -> bool {
        self.bluetooth_trigger().is_some()
    }
}

/// One measured module before placement.
struct Run {
    text: String,
    color: Color,
    style: TextStyle,
    kind: ModuleKind,
    gap: u32,
    width: u32,
    height: u32,
    x: u32,
    family: Option<String>,
}

/// Paints the bar and returns the positions of interactive modules.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_bar(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    config: &Config,
    data: &BarData<'_>,
    config_error: Option<&str>,
) -> BarLayout {
    // A square, fully opaque background covers every pixel, so the clear is
    // only needed for rounded corners or transparency.
    let covers_all = config.bar.radius == 0
        && config.bar.background.a == 255
        && (config.bar.border_width == 0 || config.bar.border_color.a == 255);
    if !covers_all {
        pixels.fill(0);
    }
    draw_background(pixels, width, height, config);

    if let Some(error) = config_error.filter(|error| !error.is_empty()) {
        let style = config.font.style(None);
        let label = text.fit(
            &format!("CONFIG ERROR: {error}"),
            width.saturating_sub(2 * config.bar.padding),
            style,
            None,
        );
        let label_width = text.measure(&label, style, None);
        let x = width.saturating_sub(label_width) / 2;
        let y = height.saturating_sub(style.line_height.ceil() as u32) / 2;
        text.draw(
            pixels,
            width,
            height,
            x,
            y,
            &label,
            style,
            Color::new(255, 90, 90, 255),
            None,
        );
        return BarLayout::default();
    }

    let mut left = Vec::new();
    let mut center = Vec::new();
    let mut right = Vec::new();

    for module in &config.modules {
        let Some(run) = measure_module(text, config, module, data) else {
            continue;
        };

        match module.zone {
            Zone::Left => left.push(run),
            Zone::Center => center.push(run),
            Zone::Right => right.push(run),
        }
    }

    place_zone(&mut left, Zone::Left, width, config.bar.padding);
    place_zone(&mut center, Zone::Center, width, config.bar.padding);
    place_zone(&mut right, Zone::Right, width, config.bar.padding);

    let mut layout = BarLayout::default();

    for run in left.iter().chain(center.iter()).chain(right.iter()) {
        if run.kind.is_separator() {
            let y = height.saturating_sub(run.height) / 2;
            fill_rect(
                pixels, width, height, run.x, y, run.width, run.height, run.color,
            );
            continue;
        }

        let y = height.saturating_sub(run.style.line_height.ceil() as u32) / 2;
        text.draw(
            pixels,
            width,
            height,
            run.x,
            y,
            &run.text,
            run.style,
            run.color,
            run.family.as_deref(),
        );

        if run.kind == ModuleKind::Bluetooth {
            layout
                .bluetooth_boxes
                .push((run.x, run.x.saturating_add(run.width)));
        }
    }

    layout
}

/// Measures one module and applies its template and truncation rules.
fn measure_module(
    text: &mut TextRenderer,
    config: &Config,
    module: &ModuleConfig,
    data: &BarData<'_>,
) -> Option<Run> {
    let style = config.font.style(Some(module));
    let gap = module.gap.unwrap_or(config.bar.gap);

    if module.kind.is_separator() {
        return Some(Run {
            text: String::new(),
            color: module.text_color(),
            style,
            kind: module.kind,
            gap,
            width: module.width.unwrap_or(1),
            height: module
                .height
                .unwrap_or(config.bar.height.saturating_sub(2 * config.bar.padding)),
            x: 0,
            family: None,
        });
    }

    let content = module_content(module, data)?;
    if content.is_empty() {
        return None;
    }

    let content = match module.max_width {
        Some(max_width) => text.fit(&content, max_width, style, module.family.as_deref()),
        None => content,
    };
    let width = text.measure(&content, style, module.family.as_deref());

    if width == 0 {
        return None;
    }

    Some(Run {
        text: content,
        color: module.text_color(),
        style,
        kind: module.kind,
        gap,
        width,
        height: style.line_height.ceil() as u32,
        x: 0,
        family: module.family.clone(),
    })
}

/// Renders a module's text, or `None` when it should be hidden.
fn module_content(module: &ModuleConfig, data: &BarData<'_>) -> Option<String> {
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
        ModuleKind::Clock => Some(crate::metrics::format_clock(format)),
        ModuleKind::Cpu => metric(format, data.metrics.cpu, module.hide_if_missing),
        ModuleKind::Ram => metric(format, data.metrics.ram, module.hide_if_missing),
        ModuleKind::Temp => metric(format, data.metrics.temp, module.hide_if_missing),
        ModuleKind::Storage => metric(format, data.metrics.storage, module.hide_if_missing),
        ModuleKind::Battery => metric(format, data.metrics.battery, module.hide_if_missing),
        ModuleKind::Bluetooth => {
            let state = match data.bluetooth_on {
                Some(true) => "ON",
                Some(false) => "OFF",
                None => "--",
            };
            Some(fill(format, &[("state", state)]))
        }
        ModuleKind::Notifications => {
            Some(fill(format, &[("count", &data.notifications.to_string())]))
        }
        ModuleKind::Text => Some(transform_with(
            module,
            module.text.as_deref().unwrap_or(format),
            false,
        )),
        ModuleKind::Separator => None,
    }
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
    text.chars().take(module.max_chars.unwrap_or(64)).collect()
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
fn fill(template: &str, values: &[(&str, &str)]) -> String {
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

/// Assigns x positions inside one zone.
fn place_zone(runs: &mut [Run], zone: Zone, bar_width: u32, padding: u32) {
    let total = runs.iter().enumerate().fold(0u32, |sum, (index, run)| {
        sum.saturating_add(run.width)
            .saturating_add(if index == 0 { 0 } else { run.gap })
    });

    let mut x = match zone {
        Zone::Left => padding,
        Zone::Center => bar_width.saturating_sub(total) / 2,
        Zone::Right => bar_width.saturating_sub(padding.saturating_add(total)),
    };

    for (index, run) in runs.iter_mut().enumerate() {
        if index > 0 {
            x = x.saturating_add(run.gap);
        }
        run.x = x;
        x = x.saturating_add(run.width);
    }
}

/// Paints the bar background and optional border.
fn draw_background(pixels: &mut [u8], width: u32, height: u32, config: &Config) {
    let bar = &config.bar;

    if bar.border_width > 0 {
        fill_round_rect(
            pixels,
            width,
            height,
            0,
            0,
            width,
            height,
            bar.radius,
            bar.border_color,
        );

        let inset = bar.border_width;
        let inner_radius = bar.radius.saturating_sub(inset);
        fill_round_rect(
            pixels,
            width,
            height,
            inset,
            inset,
            width.saturating_sub(2 * inset),
            height.saturating_sub(2 * inset),
            inner_radius,
            bar.background,
        );
    } else {
        fill_round_rect(
            pixels,
            width,
            height,
            0,
            0,
            width,
            height,
            bar.radius,
            bar.background,
        );
    }
}

/// Paints the Bluetooth panel overlay into an ARGB8888 pixel slice.
///
/// The panel is a separate surface so the bar itself stays short. The
/// `progress` value (0.0..1.0) controls the animated reveal height.
pub(crate) fn draw_panel(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    progress: f32,
    config: &Config,
    devices: &[String],
) {
    // Clear first so a zero-progress frame is fully transparent. A fully open
    // opaque panel already covers every pixel.
    if !(progress >= 1.0 && config.panel.background.a == 255) {
        pixels.fill(0);
    }

    let panel = &config.panel;
    let style = config.font.style(None);
    let line_height = style.line_height.ceil() as u32;
    let visible_height = (height as f32 * progress) as u32;

    fill_rect(
        pixels,
        width,
        height,
        0,
        0,
        width,
        visible_height,
        panel.background,
    );

    if progress <= 0.3 {
        return;
    }

    let mut y = panel.padding_y;

    if !panel.title.is_empty() {
        text.draw(
            pixels,
            width,
            height,
            panel.padding_x,
            y,
            &panel.title,
            style,
            panel.title_color,
            None,
        );
        y = y.saturating_add(line_height + panel.title_gap);
    }

    if progress <= 0.6 {
        return;
    }

    let max_text_width = width.saturating_sub(2 * panel.padding_x);
    if devices.is_empty() {
        let label = text.fit(&panel.empty, max_text_width, style, None);
        text.draw(
            pixels,
            width,
            height,
            panel.padding_x,
            y,
            &label,
            style,
            panel.muted_color,
            None,
        );
        return;
    }

    for (index, device) in devices.iter().take(panel.max_rows).enumerate() {
        let row_y = y + index as u32 * (line_height + panel.row_gap);
        if row_y + line_height > visible_height {
            break;
        }

        let raw = fill(&panel.format, &[("name", device)]);
        let label = text.fit(&raw, max_text_width, style, None);
        text.draw(
            pixels,
            width,
            height,
            panel.padding_x,
            row_y,
            &label,
            style,
            panel.item_color,
            None,
        );
    }
}

/// Fills a rounded rectangle with a color, clipping to the buffer.
fn fill_round_rect(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    radius: u32,
    color: Color,
) {
    let radius = radius.min(width / 2).min(height / 2);
    if radius == 0 {
        fill_rect(
            pixels,
            buffer_width,
            buffer_height,
            x,
            y,
            width,
            height,
            color,
        );
        return;
    }

    let max_y = y.saturating_add(height).min(buffer_height);
    let max_x = x.saturating_add(width).min(buffer_width);

    for py in y.min(buffer_height)..max_y {
        for px in x.min(buffer_width)..max_x {
            let dx = if px < x + radius {
                x + radius - px
            } else if px >= x + width - radius {
                px - (x + width - radius - 1)
            } else {
                0
            };

            let dy = if py < y + radius {
                y + radius - py
            } else if py >= y + height - radius {
                py - (y + height - radius - 1)
            } else {
                0
            };

            if dx * dx + dy * dy > radius * radius {
                continue;
            }

            blend_pixel(
                pixels,
                buffer_width,
                buffer_height,
                px as i32,
                py as i32,
                color,
            );
        }
    }
}

/// Fills a rectangle with a color, clipping to the buffer.
fn fill_rect(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    color: Color,
) {
    let x0 = x.min(buffer_width);
    let max_x = x.saturating_add(width).min(buffer_width);
    let max_y = y.saturating_add(height).min(buffer_height);

    for py in y.min(buffer_height)..max_y {
        let start = ((py * buffer_width + x0) as usize) * 4;
        let end = ((py * buffer_width + max_x) as usize) * 4;

        if color.a == 255 {
            let pixel = [color.b, color.g, color.r, 255];
            for destination in pixels[start..end].chunks_exact_mut(4) {
                destination.copy_from_slice(&pixel);
            }
        } else {
            for px in x0..max_x {
                blend_pixel(
                    pixels,
                    buffer_width,
                    buffer_height,
                    px as i32,
                    py as i32,
                    color,
                );
            }
        }
    }
}

/// Source-over blends one non-premultiplied RGBA color into a BGRA slice.
///
/// Fully transparent pixels are skipped so a transparent fill leaves the
/// destination untouched instead of painting black. Out-of-bounds pixels are
/// clipped, which lets text glyphs overhang the buffer safely.
pub(crate) fn blend_pixel(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: i32,
    y: i32,
    color: Color,
) {
    if color.a == 0 || x < 0 || y < 0 || x >= buffer_width as i32 || y >= buffer_height as i32 {
        return;
    }

    let offset = ((y as u32 * buffer_width + x as u32) * 4) as usize;
    let alpha = color.a as u32;

    if alpha == 255 {
        pixels[offset..offset + 4].copy_from_slice(&[color.b, color.g, color.r, 255]);
        return;
    }

    let inverse = 255 - alpha;
    for (index, source) in [color.b, color.g, color.r].into_iter().enumerate() {
        let destination = pixels[offset + index] as u32;
        pixels[offset + index] =
            ((source as u32 * alpha + destination * inverse + 127) / 255) as u8;
    }
    pixels[offset + 3] = (alpha + (pixels[offset + 3] as u32 * inverse + 127) / 255).min(255) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(width: u32, gap: u32) -> Run {
        Run {
            text: String::new(),
            color: Color::new(0, 0, 0, 255),
            style: TextStyle {
                size: 10.0,
                line_height: 12.0,
                weight: 400,
            },
            kind: ModuleKind::Text,
            gap,
            width,
            height: 12,
            x: 0,
            family: None,
        }
    }

    #[test]
    fn zones_place_runs_at_expected_edges() {
        let mut left = [run(10, 0), run(10, 4)];
        place_zone(&mut left, Zone::Left, 100, 12);
        assert_eq!(left[0].x, 12);
        assert_eq!(left[1].x, 26);

        let mut center = [run(20, 0)];
        place_zone(&mut center, Zone::Center, 100, 12);
        assert_eq!(center[0].x, 40);

        let mut right = [run(10, 0), run(10, 4)];
        place_zone(&mut right, Zone::Right, 100, 12);
        assert_eq!(right[0].x, 64);
        assert_eq!(right[1].x, 78);
    }

    #[test]
    fn fill_replaces_every_known_key() {
        assert_eq!(
            fill("WS {name} {title}", &[("name", "3"), ("title", "EDITOR")]),
            "WS 3 EDITOR"
        );
    }

    #[test]
    fn bluetooth_hit_box_checks_y_and_edges() {
        let layout = BarLayout {
            bluetooth_boxes: vec![(560, 620)],
        };
        assert!(layout.over_bluetooth(560.0, 4.0, 32));
        assert!(layout.over_bluetooth(620.0, 31.0, 32));
        assert!(!layout.over_bluetooth(621.0, 4.0, 32));
        assert!(!layout.over_bluetooth(560.0, 32.0, 32));
        assert_eq!(layout.bluetooth_trigger(), Some(560));
    }

    #[test]
    fn empty_layout_rejects_bluetooth_hit_testing() {
        let layout = BarLayout::default();
        assert!(!layout.over_bluetooth(0.0, 0.0, 32));
        assert_eq!(layout.bluetooth_trigger(), None);
    }

    #[test]
    fn blend_uses_source_over_and_skips_transparent() {
        let mut pixels = [10u8, 20, 30, 255, 10, 20, 30, 255];

        blend_pixel(&mut pixels, 2, 1, 0, 0, Color::new(255, 255, 255, 128));
        assert_eq!(pixels[..4], [133, 138, 143, 255]);

        // A fully transparent fill must not touch the destination.
        blend_pixel(&mut pixels, 2, 1, 1, 0, Color::new(0, 0, 0, 0));
        assert_eq!(pixels[4..8], [10, 20, 30, 255]);

        // Out-of-bounds writes are clipped.
        blend_pixel(&mut pixels, 2, 1, -1, 0, Color::new(255, 0, 0, 255));
        blend_pixel(&mut pixels, 2, 1, 2, 0, Color::new(255, 0, 0, 255));
        assert_eq!(pixels[4..8], [10, 20, 30, 255]);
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
