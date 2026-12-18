//! Direct ARGB8888 drawing for the configurable bar and panel.

use crate::content::{
    apply_state_rules, fill, metric_index, metric_value, module_content, resolve_icon,
};
use crate::{
    config::{Color, Config, ModuleConfig, ModuleKind, RenderKind, TextStyle, Zone},
    layout::{draw_nodes, draw_nodes_vertical, layout_zone, layout_zone_vertical},
    metrics::SystemMetrics,
    paint::{blend_pixel, draw_pill, draw_pill_rect, fill_rect, fill_round_rect},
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
    pub(crate) occupied: &'a [String],
    pub(crate) urgent: &'a [String],
    pub(crate) custom: &'a [String],
    pub(crate) histories: &'a [std::collections::VecDeque<u8>],
    pub(crate) hovered_module: Option<usize>,
    pub(crate) submap: &'a str,
    pub(crate) layout: &'a str,
    pub(crate) network: &'a crate::metrics::NetworkInfo,
    pub(crate) audio: crate::metrics::AudioInfo,
    pub(crate) media: &'a crate::metrics::MediaInfo,
    pub(crate) notif_latest: &'a str,
    pub(crate) tray: &'a [crate::metrics::TrayIcon],
    pub(crate) monitor: &'a str,
    pub(crate) active_by_monitor: &'a std::collections::HashMap<String, String>,
    pub(crate) occupied_by_monitor: &'a std::collections::HashMap<String, Vec<String>>,
    pub(crate) clock_cache: &'a std::collections::HashMap<String, String>,
    pub(crate) clock_fallback: &'a str,
    pub(crate) idle_active: bool,
}

/// Positions recorded while drawing, used for pointer hit testing.
/// Coordinates are buffer pixels here; `render::normalize_layout`
/// divides them by the full buffer scale (bar_scale × supersample)
/// into logical pixels before any hit-testing or panel anchoring.
/// Tray boxes store the along-bar span (x horizontal, y vertical).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BarLayout {
    /// Left and right edge of every rendered Bluetooth module.
    pub(crate) bluetooth_boxes: Vec<(u32, u32)>,
    /// One box per rendered run: module, left, top, right, bottom.
    pub(crate) module_boxes: Vec<(usize, u32, u32, u32, u32)>,
    /// One entry per tray icon: module, left, right, tray item index.
    pub(crate) tray_boxes: Vec<(usize, u32, u32, usize)>,
}

impl BarLayout {
    /// Returns true when bar-local `(x, y)` is over a Bluetooth module.
    #[cfg(test)]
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

    /// Left edge of a rendered module, used to anchor its popup.
    pub(crate) fn module_left(&self, module: Option<usize>) -> Option<u32> {
        let module = module?;
        self.module_boxes
            .iter()
            .rev()
            .find(|(index, ..)| *index == module)
            .map(|(_, left, ..)| *left)
    }

    /// Returns the module index under bar-local `(x, y)`.
    pub(crate) fn module_at(&self, x: f64, y: f64) -> Option<usize> {
        self.module_boxes
            .iter()
            .rev()
            .find(|(_, left, top, right, bottom)| {
                x >= *left as f64 && x <= *right as f64 && y >= *top as f64 && y <= *bottom as f64
            })
            .map(|(index, ..)| *index)
    }
}

/// One measured module before placement.
#[derive(Clone)]
pub(crate) struct Run {
    pub(crate) text: String,
    pub(crate) color: Color,
    pub(crate) style: TextStyle,
    pub(crate) kind: ModuleKind,
    pub(crate) gap: u32,
    /// Full pill width, including padding and expansion.
    pub(crate) width: u32,
    /// Measured text width, recorded at build time so drawing does not
    /// re-shape the same string just to measure it again.
    pub(crate) content_width: u32,
    /// Full pill height.
    pub(crate) height: u32,
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) family: Option<String>,
    pub(crate) module: usize,
    pub(crate) background: Color,
    pub(crate) hover_background: Option<Color>,
    pub(crate) hover_color: Option<Color>,
    pub(crate) border_width: u32,
    pub(crate) border_color: Color,
    pub(crate) radius: u32,
    pub(crate) padding_x: u32,
    pub(crate) padding_y: u32,
    pub(crate) icon: Option<String>,
    pub(crate) icon_color: Color,
    pub(crate) icon_width: u32,
    /// Tintable raster icon (SVG/PNG file) when the icon spec
    /// resolved to a file; glyphs use `icon` text instead.
    pub(crate) icon_mask: Option<std::rc::Rc<crate::icon::IconMask>>,
    pub(crate) hovered: bool,
    pub(crate) render: RenderKind,
    pub(crate) fraction: Option<f32>,
    pub(crate) history: std::collections::VecDeque<u8>,
    /// Enclosing group ids, outermost first. Empty for a top-level module.
    pub(crate) groups: Vec<u32>,
    pub(crate) tray_index: Option<usize>,
    pub(crate) tray_image: Option<(u32, u32, std::rc::Rc<Vec<u8>>)>,
}

/// Scales a logical-pixel value to buffer pixels (round to nearest).
fn spx(v: u32, scale: f32) -> u32 {
    (v as f32 * scale).round().max(0.0) as u32
}

/// Default run for a module; callers override the fields they set.
/// Keeps the three construction sites from drifting apart.
fn base_run(module: &ModuleConfig, style: TextStyle, gap: u32, index: usize) -> Run {
    Run {
        text: String::new(),
        color: module.text_color(),
        style,
        kind: module.kind,
        gap,
        width: 0,
        content_width: 0,
        height: 0,
        x: 0,
        y: 0,
        family: None,
        module: index,
        background: Color::new(0, 0, 0, 0),
        hover_background: None,
        hover_color: None,
        border_width: 0,
        border_color: Color::new(0, 0, 0, 0),
        radius: 0,
        padding_x: 0,
        padding_y: 0,
        icon: None,
        icon_color: module.text_color(),
        icon_width: 0,
        icon_mask: None,
        hovered: false,
        render: RenderKind::Label,
        fraction: None,
        history: std::collections::VecDeque::new(),
        groups: module.group_stack.clone(),
        tray_index: None,
        tray_image: None,
    }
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
    scale: f32,
    vertical: bool,
) -> BarLayout {
    let scale = scale.max(1.0);
    // A square, fully opaque background covers every pixel, so the clear is
    // only needed for rounded corners or transparency.
    let covers_all = config.bar.radius == 0
        && config.bar.background.a == 255
        && (config.bar.border_width == 0 || config.bar.border_color.a == 255);
    if !covers_all {
        pixels.fill(0);
    }
    draw_background(pixels, width, height, config, scale);

    if let Some(error) = config_error.filter(|error| !error.is_empty()) {
        let mut style = config.font.style(None);
        style.size *= scale;
        style.line_height *= scale;
        let max_width = width.saturating_sub(2 * config.bar.padding);
        let full = format!("CONFIG ERROR: {error}");
        // Vertical bars are too narrow for one line: wrap by words and
        // stack lines instead of truncating to "CON…".
        let lines: Vec<String> = if vertical {
            let mut lines = Vec::new();
            let mut current = String::new();
            for word in full.split_whitespace() {
                let candidate = if current.is_empty() {
                    text.fit(word, max_width, style, None)
                } else {
                    format!("{current} {word}")
                };
                if !candidate.is_empty() && text.measure(&candidate, style, None) <= max_width {
                    current = candidate;
                } else {
                    if !current.is_empty() {
                        lines.push(std::mem::take(&mut current));
                    }
                    current = text.fit(word, max_width, style, None);
                }
            }
            if !current.is_empty() {
                lines.push(current);
            }
            lines
        } else {
            vec![text.fit(&full, max_width, style, None)]
        };
        let line_height = style.line_height.ceil() as u32;
        let total_height = line_height * lines.len() as u32;
        let mut y = height.saturating_sub(total_height) / 2;
        for line in &lines {
            let label_width = text.measure(line, style, None);
            let x = width.saturating_sub(label_width) / 2;
            text.draw(
                pixels,
                width,
                height,
                x,
                y,
                line,
                style,
                Color::new(255, 90, 90, 255),
                None,
            );
            y = y.saturating_add(line_height);
        }
        return BarLayout::default();
    }

    let mut left = Vec::new();
    let mut center = Vec::new();
    let mut right = Vec::new();

    for (index, module) in config.runtime_modules.iter().enumerate() {
        let Some(mut runs) = measure_module(text, config, module, data, index, scale) else {
            continue;
        };

        let zone = match module.zone() {
            Zone::Left => &mut left,
            Zone::Center => &mut center,
            Zone::Right => &mut right,
        };
        zone.append(&mut runs);
    }

    let padding = spx(config.bar.padding, scale);
    let groups = &config.groups;
    let left_nodes = if vertical {
        layout_zone_vertical(&mut left, Zone::Left, height, width, padding, groups)
    } else {
        layout_zone(&mut left, Zone::Left, width, padding, groups)
    };
    let center_nodes = if vertical {
        layout_zone_vertical(&mut center, Zone::Center, height, width, padding, groups)
    } else {
        layout_zone(&mut center, Zone::Center, width, padding, groups)
    };
    let right_nodes = if vertical {
        layout_zone_vertical(&mut right, Zone::Right, height, width, padding, groups)
    } else {
        layout_zone(&mut right, Zone::Right, width, padding, groups)
    };

    let mut layout = BarLayout::default();
    if vertical {
        draw_nodes_vertical(
            &left,
            &left_nodes,
            pixels,
            width,
            height,
            text,
            &mut layout,
            groups,
        );
    } else {
        draw_nodes(
            &left,
            &left_nodes,
            pixels,
            width,
            height,
            text,
            &mut layout,
            groups,
        );
    }
    if vertical {
        draw_nodes_vertical(
            &center,
            &center_nodes,
            pixels,
            width,
            height,
            text,
            &mut layout,
            groups,
        );
    } else {
        draw_nodes(
            &center,
            &center_nodes,
            pixels,
            width,
            height,
            text,
            &mut layout,
            groups,
        );
    }
    if vertical {
        draw_nodes_vertical(
            &right,
            &right_nodes,
            pixels,
            width,
            height,
            text,
            &mut layout,
            groups,
        );
    } else {
        draw_nodes(
            &right,
            &right_nodes,
            pixels,
            width,
            height,
            text,
            &mut layout,
            groups,
        );
    }

    layout
}

/// Draws one module leaf: optional own pill, text, bar, or graph.
pub(crate) fn draw_run(
    run: &Run,
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    layout: &mut BarLayout,
    vertical: bool,
) {
    let pill_y = if vertical {
        run.y
    } else {
        height.saturating_sub(run.height) / 2
    };

    if run.kind == ModuleKind::Separator {
        fill_rect(
            pixels, width, height, run.x, pill_y, run.width, run.height, run.color,
        );
        layout.module_boxes.push((
            run.module,
            run.x,
            pill_y,
            run.x.saturating_add(run.width),
            pill_y.saturating_add(run.height),
        ));
        return;
    }

    if run.groups.is_empty() || (run.kind == ModuleKind::Workspace && run.background.a > 0) {
        let background = if run.hovered {
            run.hover_background.unwrap_or(run.background)
        } else {
            run.background
        };
        if vertical {
            draw_pill_rect(
                pixels,
                width,
                height,
                run.x,
                run.y,
                run.width,
                run.height,
                background,
                run.border_color,
                run.border_width,
                run.radius,
            );
        } else {
            draw_pill(
                pixels,
                width,
                height,
                run.x,
                run,
                run.width,
                background,
                run.border_color,
                run.border_width,
                run.radius,
            );
        }
    }

    if let (Some(item), Some((src_w, src_h, rgba))) = (run.tray_index, run.tray_image.as_ref()) {
        draw_image(
            pixels, width, height, run.x, pill_y, run.width, run.height, *src_w, *src_h, rgba,
        );
        layout.module_boxes.push((
            run.module,
            run.x,
            pill_y,
            run.x.saturating_add(run.width),
            pill_y.saturating_add(run.height),
        ));
        // Tray boxes store the along-bar span (x on horizontal bars,
        // y on vertical) — see `pointer_tray_hit`.
        let (axis_lo, axis_hi) = if vertical {
            (run.y, run.y.saturating_add(run.height))
        } else {
            (run.x, run.x.saturating_add(run.width))
        };
        layout.tray_boxes.push((run.module, axis_lo, axis_hi, item));
        return;
    }

    let line_height = run.style.line_height.ceil() as u32;
    let text_y = if vertical {
        run.y
            .saturating_add(run.height.saturating_sub(line_height) / 2)
    } else {
        height.saturating_sub(line_height) / 2
    };
    let color = if run.hovered {
        run.hover_color.unwrap_or(run.color)
    } else {
        run.color
    };
    let mut text_x = if vertical {
        let label_w = if matches!(run.render, RenderKind::Label | RenderKind::Circle) {
            run.content_width
        } else {
            0
        };
        let total = run.icon_width.saturating_add(label_w);
        run.x.saturating_add(run.width.saturating_sub(total) / 2)
    } else {
        run.x.saturating_add(run.padding_x)
    };

    // Icon-only rows (and circle rows) are centered by advance width
    // above, but nerd-font glyphs ink wider/narrower than their advance,
    // which leaves the icon visibly off-center in its pill (and pushes
    // circle rings across the pill border). Re-center on the ink box.
    if vertical
        && run.icon_mask.is_none()
        && (run.text.trim().is_empty() || run.render == RenderKind::Circle)
        && let Some(icon) = run.icon.as_deref().filter(|icon| !icon.is_empty())
        && let Some((ink_left, ink_w)) = text.glyph_ink_box(icon, run.style, run.family.as_deref())
    {
        let ink_cx = text_x as i32 + ink_left + ink_w / 2;
        let run_cx = run.x as i32 + run.width as i32 / 2;
        text_x = (text_x as i32 + (run_cx - ink_cx)).max(0) as u32;
    }

    if run.render == RenderKind::Circle && run.icon_width > 0 {
        // Ring around the icon's ink box (drawn first, icon in the middle).
        // Center/radius come from the rasterized glyph itself, not its
        // advance box — nerd-font icons ink wider than their advance.
        let thickness = ((line_height / 6).max(2)) as i32;
        let center = if let Some(mask) = &run.icon_mask {
            Some((
                text_x as i32 + mask.width as i32 / 2,
                text_y as i32 + line_height as i32 / 2,
                ((mask.width + mask.height) / 4).max(1) as i32,
            ))
        } else if let Some(icon_text) = run.icon.as_deref().filter(|i| !i.is_empty()) {
            text.glyph_ink_center(icon_text, run.style, run.family.as_deref(), text_x, text_y)
        } else {
            None
        };
        if let Some((cx, cy, half_diag)) = center {
            // Clamp to the run box so the ring never peaks outside.
            let fit = [
                cx - run.x as i32,
                (run.x + run.width) as i32 - cx,
                cy - pill_y as i32,
                (pill_y + run.height) as i32 - cy,
            ]
            .into_iter()
            .min()
            .unwrap_or(0)
            .max(0);
            // Size the ring to the run box (icon sits small in the
            // middle, quickshell-style), not hugging the glyph.
            // Fall back to hugging the glyph if the box is smaller.
            let need = half_diag + thickness + 1;
            let radius = if fit > need { fit - 2 } else { need };
            crate::paint::draw_arc_ring(
                pixels,
                width,
                height,
                cx,
                cy,
                radius,
                thickness,
                run.fraction.unwrap_or(0.0),
                color,
            );
        }
    }

    if let Some(mask) = &run.icon_mask {
        let mask_y = text_y as i32 + (line_height as i32 - mask.height as i32) / 2;
        crate::paint::draw_alpha_mask(
            pixels,
            width,
            height,
            text_x as i32,
            mask_y,
            mask,
            run.icon_color,
        );
        text_x = text_x.saturating_add(run.icon_width);
    } else if let Some(icon) = run.icon.as_deref().filter(|icon| !icon.is_empty()) {
        text.draw(
            pixels,
            width,
            height,
            text_x,
            text_y,
            icon,
            run.style,
            run.icon_color,
            run.family.as_deref(),
        );
        text_x = text_x.saturating_add(run.icon_width);
    }

    draw_value(
        run, pixels, width, height, text, text_x, text_y, color, vertical,
    );

    layout.module_boxes.push((
        run.module,
        run.x,
        pill_y,
        run.x.saturating_add(run.width),
        pill_y.saturating_add(run.height),
    ));

    if run.kind == ModuleKind::Bluetooth {
        if vertical {
            layout
                .bluetooth_boxes
                .push((run.y, run.y.saturating_add(run.height)));
        } else {
            layout
                .bluetooth_boxes
                .push((run.x, run.x.saturating_add(run.width)));
        }
    }
}

/// Draws the text, bar, or sparkline for one run.
#[allow(clippy::too_many_arguments)]
fn draw_value(
    run: &Run,
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    x: u32,
    text_y: u32,
    color: Color,
    vertical: bool,
) {
    if vertical && !matches!(run.render, RenderKind::Label | RenderKind::Circle) {
        let area_x = run.x.saturating_add(run.padding_x);
        let area_y = run.y.saturating_add(run.padding_y);
        let area_w = run.width.saturating_sub(2 * run.padding_x);
        let area_h = run.height.saturating_sub(2 * run.padding_y);
        let radius = area_w.min(area_h) / 2;
        match run.render {
            RenderKind::Bar => {
                fill_round_rect(
                    pixels,
                    width,
                    height,
                    area_x,
                    area_y,
                    area_w,
                    area_h,
                    radius,
                    Color::new(color.r, color.g, color.b, 48),
                );
                let filled_h =
                    (area_h as f32 * run.fraction.unwrap_or(0.0).clamp(0.0, 1.0)).round() as u32;
                if filled_h > 0 {
                    fill_round_rect(
                        pixels,
                        width,
                        height,
                        area_x,
                        area_y.saturating_add(area_h.saturating_sub(filled_h)),
                        area_w.max(1),
                        filled_h,
                        radius,
                        color,
                    );
                }
            }
            RenderKind::Graph => {
                let n = run.history.len();
                if n == 0 {
                    return;
                }
                let step = if n > 1 {
                    area_h as f32 / (n - 1) as f32
                } else {
                    area_h as f32
                };
                for (index, value) in run.history.iter().enumerate() {
                    let frac = (*value as f32 / 100.0).clamp(0.0, 1.0);
                    let w = (area_w as f32 * frac).round() as u32;
                    if w == 0 {
                        continue;
                    }
                    let y = area_y.saturating_add((index as f32 * step).round() as u32);
                    fill_rect(
                        pixels,
                        width,
                        height,
                        area_x,
                        y,
                        w,
                        step.ceil() as u32,
                        color,
                    );
                }
            }
            RenderKind::Label | RenderKind::Circle => unreachable!(),
        }
        return;
    }
    let line_height = run.style.line_height.ceil() as u32;
    let content_width = run
        .width
        .saturating_sub(2 * run.padding_x)
        .saturating_sub(run.icon_width)
        .max(run.content_width);

    match run.render {
        RenderKind::Bar => {
            let bar_height = run
                .height
                .saturating_sub(2 * run.padding_y)
                .max(4)
                .min(line_height);
            let y = height.saturating_sub(bar_height) / 2;
            fill_round_rect(
                pixels,
                width,
                height,
                x,
                y,
                content_width,
                bar_height,
                bar_height / 2,
                Color::new(color.r, color.g, color.b, 48),
            );
            let filled =
                (content_width as f32 * run.fraction.unwrap_or(0.0).clamp(0.0, 1.0)) as u32;
            if filled > 0 {
                fill_round_rect(
                    pixels,
                    width,
                    height,
                    x,
                    y,
                    filled.max(bar_height),
                    bar_height,
                    bar_height / 2,
                    color,
                );
            }
        }
        RenderKind::Graph => {
            let bar_height = run
                .height
                .saturating_sub(2 * run.padding_y)
                .max(4)
                .min(line_height);
            let baseline = height.saturating_sub(bar_height) / 2 + bar_height;
            let step = if run.history.len() > 1 {
                content_width as f32 / (run.history.len() - 1) as f32
            } else {
                content_width as f32
            };
            for (index, value) in run.history.iter().enumerate() {
                let px = x as f32 + index as f32 * step;
                let levels = (*value as f32 / 100.0).clamp(0.0, 1.0) * bar_height as f32;
                let top = baseline.saturating_sub(levels as u32);
                fill_rect(
                    pixels,
                    width,
                    height,
                    px as u32,
                    top,
                    step.ceil() as u32,
                    baseline.saturating_sub(top),
                    color,
                );
            }
        }
        RenderKind::Label | RenderKind::Circle => {
            text.draw(
                pixels,
                width,
                height,
                x,
                text_y,
                &run.text,
                run.style,
                color,
                run.family.as_deref(),
            );
        }
    }
}

/// Measures one module and applies its template and truncation rules.
fn measure_module(
    text: &mut TextRenderer,
    config: &Config,
    module: &ModuleConfig,
    data: &BarData<'_>,
    index: usize,
    scale: f32,
) -> Option<Vec<Run>> {
    let scale = scale.max(1.0);
    let mut style = config.font.style(Some(module));
    style.size *= scale;
    style.line_height *= scale;
    let gap = spx(module.gap.unwrap_or(config.bar.gap), scale);

    if module.kind.is_separator() {
        let mut run = base_run(module, style, gap, index);
        run.width = spx(module.width.unwrap_or(1), scale);
        run.height = module.height.map(|h| spx(h, scale)).unwrap_or_else(|| {
            spx(config.bar.height, scale).saturating_sub(2 * spx(config.bar.padding, scale))
        });
        return Some(vec![run]);
    }

    if module.kind == ModuleKind::Tray {
        return tray_runs(module, data, index, style, gap);
    }

    if module.workspace_pills() {
        return workspace_runs(text, module, data, index, style, gap, scale);
    }

    let content = module_content(module, data, index)?;
    if content.is_empty() {
        return None;
    }

    let content = match module.max_width {
        Some(max_width) => text.fit(
            &content,
            spx(max_width, scale),
            style,
            module.family.as_deref(),
        ),
        None => content,
    };

    let run = build_run(
        text,
        module,
        data,
        index,
        style,
        gap,
        content,
        module.text_color(),
        module.background.unwrap_or(Color::new(0, 0, 0, 0)),
        0,
        scale,
    );

    if run.width <= 2 * run.padding_x {
        return None;
    }

    Some(vec![run])
}

/// Resolves a run icon spec to (tintable mask, advance width incl.
/// the usual 4px gap). File paths and themed names that resolve to
/// an icon file become masks; glyphs and unresolved names stay text.
fn resolve_run_icon(
    text: &mut TextRenderer,
    spec: Option<&str>,
    style: TextStyle,
    family: Option<&str>,
) -> (Option<std::rc::Rc<crate::icon::IconMask>>, u32) {
    let Some(spec) = spec.filter(|s| !s.is_empty()) else {
        return (None, 0);
    };
    // Single glyphs are text; multi-char specs may be files/names.
    if spec.chars().count() > 1 || spec.contains('/') {
        let pixel_size = (style.size.ceil() as u32).clamp(1, 256);
        if let Some(mask) = text.icon_mask(spec, pixel_size) {
            let width = mask.width + 4;
            return (Some(mask), width);
        }
    }
    (None, text.measure(spec, style, family) + 4)
}

/// Builds one run from already-formatted text.
#[allow(clippy::too_many_arguments)]
fn build_run(
    text: &mut TextRenderer,
    module: &ModuleConfig,
    data: &BarData<'_>,
    index: usize,
    style: TextStyle,
    gap: u32,
    content: String,
    color: Color,
    background: Color,
    extra_width: u32,
    scale: f32,
) -> Run {
    let scale = scale.max(1.0);
    let padding_x = spx(module.padding_x.unwrap_or(0), scale);
    let padding_y = spx(module.padding_y.unwrap_or(0), scale);
    let value = metric_value(module, data);
    let icon = resolve_icon(module, data, value);
    let (icon_mask, icon_width) =
        resolve_run_icon(text, icon.as_deref(), style, module.family.as_deref());
    let content_width = text.measure(&content, style, module.family.as_deref());
    let render = module.render.unwrap_or(RenderKind::Label);
    let graph_width = match render {
        RenderKind::Label => 0,
        RenderKind::Bar | RenderKind::Graph => spx(module.width.unwrap_or(80), scale),
        RenderKind::Circle => 0,
    };
    let width = content_width
        .max(graph_width)
        .saturating_add(icon_width)
        .saturating_add(2 * padding_x)
        .saturating_add(extra_width);
    let height = (style.line_height.ceil() as u32)
        .saturating_add(2 * padding_y)
        .max(spx(module.bar_height.unwrap_or(0), scale));
    // Circle rows need room for the ring around the icon.
    let height = if render == RenderKind::Circle {
        height.max((style.size * 2.4).ceil() as u32)
    } else {
        height
    };

    // Named values for state-rule predicates (icon swaps etc.).
    let strength = data.network.strength.to_string();
    let named_values: Vec<(&str, &str)> = match module.kind {
        ModuleKind::Bluetooth => match data.bluetooth_on {
            Some(true) => vec![("state", "on")],
            Some(false) => vec![("state", "off")],
            None => Vec::new(),
        },
        ModuleKind::Network => vec![
            ("state", data.network.state.as_str()),
            ("interface", data.network.interface.as_str()),
            ("ssid", data.network.ssid.as_str()),
            ("strength", strength.as_str()),
        ],
        ModuleKind::Media => vec![
            ("state", data.media.status.as_str()),
            ("title", data.media.title.as_str()),
            ("artist", data.media.artist.as_str()),
            ("player", data.media.player.as_str()),
        ],
        _ => Vec::new(),
    };
    let history = metric_index(module)
        .and_then(|index| data.histories.get(index))
        .cloned()
        .unwrap_or_default();
    // Media circles show playback progress (quickshell VerticalMedia);
    // metrics use their 0-100 value.
    let fraction = if module.kind == ModuleKind::Media && data.media.length > 0.0 {
        Some((data.media.position / data.media.length).clamp(0.0, 1.0) as f32)
    } else {
        value.map(|value| (value as f32 / 100.0).clamp(0.0, 1.0))
    };

    let mut run = base_run(module, style, gap, index);
    run.text = content;
    run.color = color;
    run.width = width;
    run.content_width = content_width;
    run.height = height;
    run.family = module.family.clone();
    run.background = background;
    run.hover_background = module.hover_background;
    run.hover_color = module.hover_color;
    run.border_width = module.border_width.unwrap_or(0);
    run.border_color = module.border_color.unwrap_or(Color::new(0, 0, 0, 0));
    run.radius = module.radius.unwrap_or(0);
    run.padding_x = padding_x;
    run.padding_y = padding_y;
    run.icon = icon.clone();
    run.icon_mask = icon_mask;
    run.icon_color = module.icon_color.unwrap_or(color);
    run.icon_width = icon_width;
    run.hovered = data.hovered_module == Some(index);
    run.render = render;
    run.fraction = fraction;
    run.history = history;
    apply_state_rules(module, &mut run, value, &named_values);
    // A state rule may have swapped the icon; re-measure so centering
    // and spacing follow the glyph actually drawn.
    if run.icon != icon {
        let (mask, width) =
            resolve_run_icon(text, run.icon.as_deref(), style, module.family.as_deref());
        run.icon_mask = mask;
        run.icon_width = width;
    }
    run
}

/// One square run per tray icon, sized to the line height.
fn tray_runs(
    module: &ModuleConfig,
    data: &BarData<'_>,
    index: usize,
    style: TextStyle,
    gap: u32,
) -> Option<Vec<Run>> {
    if data.tray.is_empty() {
        return None;
    }
    let size = (style.line_height.ceil() as u32).max(8);
    let runs = data
        .tray
        .iter()
        .enumerate()
        .map(|(item, icon)| {
            let mut run = base_run(module, style, gap, index);
            run.text = icon.title.clone();
            run.width = size;
            run.content_width = size;
            run.height = size;
            run.hovered = data.hovered_module == Some(index);
            run.tray_index = Some(item);
            run.tray_image = Some((icon.width.max(1), icon.height.max(1), icon.rgba.clone()));
            run
        })
        .collect();
    Some(runs)
}

/// Draws an RGBA pixmap into a box with nearest-neighbor scaling,
/// un-premultiplying alpha approximately (SNI pixmaps are premultiplied).
#[allow(clippy::too_many_arguments)]
fn draw_image(
    pixels: &mut [u8],
    buffer_width: u32,
    buffer_height: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    src_w: u32,
    src_h: u32,
    rgba: &[u8],
) {
    if w == 0 || h == 0 || src_w == 0 || src_h == 0 {
        return;
    }
    // Preserve source aspect: fit inside the box, centered. (Vertical
    // layout widens runs to the pill width, which previously stretched
    // square tray icons into wide ellipses.)
    let scale = (w as f32 / src_w as f32).min(h as f32 / src_h as f32);
    let dw = (((src_w as f32 * scale).round() as u32).max(1)).min(w);
    let dh = (((src_h as f32 * scale).round() as u32).max(1)).min(h);
    let ox = x + (w - dw) / 2;
    let oy = y + (h - dh) / 2;
    for dy in 0..dh {
        let sy = ((dy as u64 * src_h as u64) / dh as u64) as u32;
        for dx in 0..dw {
            let sx = ((dx as u64 * src_w as u64) / dw as u64) as u32;
            let off = ((sy * src_w + sx) * 4) as usize;
            let Some(px) = rgba.get(off..off + 4) else {
                continue;
            };
            let a = px[3] as u32;
            if a == 0 {
                continue;
            }
            let un = |c: u8| -> u8 {
                if a == 255 {
                    c
                } else {
                    ((c as u32 * 255) / a).min(255) as u8
                }
            };
            blend_pixel(
                pixels,
                buffer_width,
                buffer_height,
                (ox + dx) as i32,
                (oy + dy) as i32,
                Color::new(un(px[0]), un(px[1]), un(px[2]), px[3]),
            );
        }
    }
}

/// Renders one pill per workspace with state-aware colors.
#[allow(clippy::too_many_arguments)]
fn workspace_runs(
    text: &mut TextRenderer,
    module: &ModuleConfig,
    data: &BarData<'_>,
    index: usize,
    style: TextStyle,
    gap: u32,
    scale: f32,
) -> Option<Vec<Run>> {
    let mut names = data
        .occupied_by_monitor
        .get(data.monitor)
        .cloned()
        .unwrap_or_else(|| data.occupied.to_vec());
    let active_name = data
        .active_by_monitor
        .get(data.monitor)
        .map(|s| s.as_str())
        .unwrap_or(data.workspace);
    let count = module.workspace_count.unwrap_or(10);

    if module.persistent {
        for number in 1..=count {
            let name = number.to_string();
            if !names.iter().any(|entry| entry == &name) {
                names.push(name);
            }
        }
    }
    if !active_name.is_empty()
        && active_name != "?"
        && !names.iter().any(|entry| entry == active_name)
    {
        names.push(active_name.to_string());
    }

    if names.is_empty() {
        return None;
    }

    names.sort_by(
        |a, b| match (a.parse::<u32>().ok(), b.parse::<u32>().ok()) {
            (Some(left), Some(right)) => left.cmp(&right),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b),
        },
    );
    names.dedup();

    let format = module.text_format();
    let mut runs = Vec::with_capacity(names.len());

    for name in names {
        let active = name == active_name;
        let urgent = data.urgent.iter().any(|entry| entry == &name);
        let occupied = data.occupied.iter().any(|entry| entry == &name);
        let label = module
            .labels
            .as_ref()
            .and_then(|labels| labels.get(&name))
            .cloned()
            .unwrap_or_else(|| name.clone());
        let content = fill(format, &[("name", &label), ("title", "")])
            .trim_end()
            .to_string();

        let color = if urgent {
            module.urgent_color
        } else if active {
            module.active_color
        } else if occupied {
            module.occupied_color
        } else {
            module.empty_color
        }
        .unwrap_or_else(|| module.text_color());
        let background = if urgent {
            module.urgent_background
        } else if active {
            module.active_background
        } else if occupied {
            module.occupied_background
        } else {
            module.empty_background
        }
        .unwrap_or_else(|| module.background.unwrap_or(Color::new(0, 0, 0, 0)));
        let extra = if active {
            module.active_width.unwrap_or(0)
        } else {
            0
        };
        runs.push(build_run(
            text,
            module,
            data,
            index,
            style,
            gap,
            content,
            color,
            background,
            spx(extra, scale),
            scale,
        ));
    }

    Some(runs)
}

/// Paints the bar background and optional border.
fn draw_background(pixels: &mut [u8], width: u32, height: u32, config: &Config, scale: f32) {
    let bar = &config.bar;
    let radius = spx(bar.radius, scale);
    let border_width = spx(bar.border_width, scale);

    if border_width > 0 {
        fill_round_rect(
            pixels,
            width,
            height,
            0,
            0,
            width,
            height,
            radius,
            bar.border_color,
        );

        let inset = border_width;
        let inner_radius = radius.saturating_sub(inset);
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
            radius,
            bar.background,
        );
    }
}

/// Paints the Bluetooth panel overlay into an ARGB8888 pixel slice.
///
/// The panel is a separate surface so the bar itself stays short. The
/// `progress` value (0.0..1.0) controls the animated reveal height.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_panel(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    progress: f32,
    config: &Config,
    panel: &crate::config::PanelConfig,
    rows: &[String],
    scale: f32,
    selected: usize,
    thumbs: Option<&[Option<crate::metrics::TrayIcon>]>,
    // Draw a neutral placeholder for missing entries (wallpaper
    // previews still decoding); false leaves the cell blank.
    thumb_placeholders: bool,
    scroll_offset: usize,
    color_filter: Option<&'static str>,
    // `Some` only for the wallpaper chooser: enables its color-filter
    // swatch bar (an empty slice still draws the "all" reset ring).
    present_colors: Option<&[&'static str]>,
) {
    let scale = scale.max(1.0);
    let mut scaled_panel;
    let panel = if scale > 1.0 {
        scaled_panel = panel.clone();
        scaled_panel.padding_x = spx(scaled_panel.padding_x, scale);
        scaled_panel.padding_y = spx(scaled_panel.padding_y, scale);
        scaled_panel.title_gap = spx(scaled_panel.title_gap, scale);
        scaled_panel.row_gap = spx(scaled_panel.row_gap, scale);
        scaled_panel.radius = spx(scaled_panel.radius, scale);
        scaled_panel.border_width = spx(scaled_panel.border_width, scale);
        scaled_panel.shadow_size = spx(scaled_panel.shadow_size, scale);
        scaled_panel.shadow_offset_y = (scaled_panel.shadow_offset_y as f32 * scale).round() as i32;
        &scaled_panel
    } else {
        panel
    };
    // Clear first so a zero-progress frame is fully transparent. A fully open
    // opaque panel already covers every pixel.
    if !(progress >= 1.0 && panel.background.a == 255) {
        pixels.fill(0);
    }

    let mut style = config.font.style(None);
    let font_factor = panel.font_factor(config.font.size);
    style.size *= scale * font_factor;
    style.line_height *= scale * font_factor;
    let line_height = style.line_height.ceil() as u32;
    let margin = panel.shadow_size;
    let content_width = width.saturating_sub(2 * margin);
    let content_height = height.saturating_sub(2 * margin);
    let visible_height = (content_height as f32 * progress) as u32;

    if margin > 0 && panel.shadow_color.a > 0 && visible_height > 0 {
        let shadow_y = margin
            .saturating_add_signed(panel.shadow_offset_y)
            .min(height.saturating_sub(visible_height.min(height)));
        fill_round_rect(
            pixels,
            width,
            height,
            margin,
            shadow_y,
            content_width,
            visible_height,
            panel.radius,
            panel.shadow_color,
        );
    }

    if panel.border_width > 0 && panel.border_color.a > 0 {
        fill_round_rect(
            pixels,
            width,
            height,
            margin,
            margin,
            content_width,
            visible_height,
            panel.radius,
            panel.border_color,
        );
        let inset = panel.border_width;
        if panel.background.a > 0 {
            fill_round_rect(
                pixels,
                width,
                height,
                margin.saturating_add(inset),
                margin.saturating_add(inset),
                content_width.saturating_sub(2 * inset),
                visible_height.saturating_sub(2 * inset),
                panel.radius.saturating_sub(inset),
                panel.background,
            );
        }
    } else if panel.background.a > 0 {
        fill_round_rect(
            pixels,
            width,
            height,
            margin,
            margin,
            content_width,
            visible_height,
            panel.radius,
            panel.background,
        );
    }

    if progress <= 0.3 {
        return;
    }

    let mut y = margin.saturating_add(panel.padding_y);

    if !panel.title.is_empty() {
        text.draw(
            pixels,
            width,
            height,
            margin.saturating_add(panel.padding_x),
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

    // Optional thumbnail column (wallpaper chooser): each row gets a
    // 2×line_height-wide preview before its label.
    let thumb_w = if thumbs.is_some() { line_height * 2 } else { 0 };
    let thumb_advance = if thumbs.is_some() {
        thumb_w + spx(8, scale)
    } else {
        0
    };
    let max_text_width = content_width
        .saturating_sub(2 * panel.padding_x)
        .saturating_sub(thumb_advance);
    // Color-filter swatches (wallpaper chooser): an "all" reset
    // ring followed by one filled circle per present category.
    // Drawn even with no matching rows so the filter stays
    // clearable. Geometry mirrors panel::wallpaper_filter_at.
    if thumbs.is_some()
        && let Some(present_colors) = present_colors
    {
        let swatches =
            crate::panel::wallpaper_swatches(panel, line_height, spx(8, scale), present_colors);
        for sw in &swatches {
            let size = sw.size.max(1);
            let radius = size / 2;
            match sw.color {
                None => {
                    let col = panel.item_color;
                    crate::paint::draw_arc_ring(
                        pixels,
                        width,
                        height,
                        (sw.x + size / 2) as i32,
                        (sw.y + size / 2) as i32,
                        radius.saturating_sub(1).max(1) as i32,
                        spx(2, scale).max(1) as i32,
                        1.0,
                        Color::new(
                            col.r,
                            col.g,
                            col.b,
                            if color_filter.is_none() { 255 } else { 120 },
                        ),
                    );
                }
                Some(category) => {
                    let (r, g, b) = crate::wallpaper::color_rgb(category);
                    let active = color_filter == sw.color;
                    if active {
                        fill_round_rect(
                            pixels,
                            width,
                            height,
                            sw.x.saturating_sub(2),
                            sw.y.saturating_sub(2),
                            size + 4,
                            size + 4,
                            radius + 2,
                            Color::new(255, 255, 255, 255),
                        );
                    }
                    fill_round_rect(
                        pixels,
                        width,
                        height,
                        sw.x,
                        sw.y,
                        size,
                        size,
                        radius,
                        Color::new(r, g, b, if active { 255 } else { 110 }),
                    );
                }
            }
        }
        y = y.saturating_add(line_height + panel.row_gap);
    }
    if rows.is_empty() {
        let label = text.fit(&panel.empty, max_text_width, style, None);
        text.draw(
            pixels,
            width,
            height,
            margin.saturating_add(panel.padding_x),
            y,
            &label,
            style,
            panel.muted_color,
            None,
        );
        return;
    }

    let clip_bottom = margin.saturating_add(visible_height);
    for (visible_index, row) in rows
        .iter()
        .skip(scroll_offset)
        .take(panel.max_rows)
        .enumerate()
    {
        let index = scroll_offset + visible_index;
        let row_y = y + visible_index as u32 * (line_height + panel.row_gap);
        if row_y + line_height > clip_bottom {
            break;
        }
        if index == selected {
            let hl = panel.selected_color.unwrap_or(panel.title_color);
            fill_rect(
                pixels,
                width,
                height,
                margin.saturating_add(panel.padding_x),
                row_y,
                content_width.saturating_sub(2 * panel.padding_x),
                line_height,
                Color::new(hl.r, hl.g, hl.b, 56),
            );
        }

        let text_x = margin
            .saturating_add(panel.padding_x)
            .saturating_add(thumb_advance);
        if let Some(thumbs) = thumbs {
            let thumb_x = margin.saturating_add(panel.padding_x);
            match thumbs.get(index).and_then(|t| t.as_ref()) {
                Some(icon) => draw_image(
                    pixels,
                    width,
                    height,
                    thumb_x,
                    row_y,
                    thumb_w,
                    line_height,
                    icon.width,
                    icon.height,
                    &icon.rgba,
                ),
                None if thumb_placeholders => fill_rect(
                    pixels,
                    width,
                    height,
                    thumb_x,
                    row_y,
                    thumb_w,
                    line_height,
                    Color::new(255, 255, 255, 24),
                ),
                None => {}
            }
        }

        let raw = crate::panel::fill_row(&panel.format, row, index);
        let label = text.fit(&raw, max_text_width, style, None);
        text.draw(
            pixels,
            width,
            height,
            text_x,
            row_y,
            &label,
            style,
            panel.item_color,
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GroupSpec;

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
            content_width: 0,
            height: 12,
            x: 0,
            y: 0,
            family: None,
            module: 0,
            background: Color::new(0, 0, 0, 0),
            hover_background: None,
            hover_color: None,
            border_width: 0,
            border_color: Color::new(0, 0, 0, 0),
            radius: 0,
            padding_x: 0,
            padding_y: 0,
            icon: None,
            icon_color: Color::new(0, 0, 0, 255),
            icon_width: 0,
            icon_mask: None,
            hovered: false,
            render: RenderKind::Label,
            fraction: None,
            history: std::collections::VecDeque::new(),
            groups: Vec::new(),
            tray_index: None,
            tray_image: None,
        }
    }

    #[test]
    fn zones_place_runs_at_expected_edges() {
        let mut left = [run(10, 0), run(10, 4)];
        layout_zone(&mut left, Zone::Left, 100, 12, &[]);
        assert_eq!(left[0].x, 12);
        assert_eq!(left[1].x, 26);

        let mut center = [run(20, 0)];
        layout_zone(&mut center, Zone::Center, 100, 12, &[]);
        assert_eq!(center[0].x, 40);

        let mut right = [run(10, 0), run(10, 4)];
        layout_zone(&mut right, Zone::Right, 100, 12, &[]);
        assert_eq!(right[0].x, 64);
        assert_eq!(right[1].x, 78);
    }

    #[test]
    fn nested_groups_add_padding_and_inner_gaps() {
        let mut outer = run(10, 0);
        outer.groups = vec![0];
        let mut first = run(10, 3);
        first.groups = vec![0, 1];
        let mut second = run(10, 6);
        second.groups = vec![0, 1];

        let groups = [
            GroupSpec {
                styled: true,
                padding_x: 5,
                padding_y: 3,
                ..GroupSpec::default()
            },
            GroupSpec {
                styled: true,
                padding_x: 2,
                ..GroupSpec::default()
            },
        ];
        let mut runs = [outer, first, second];
        let nodes = layout_zone(&mut runs, Zone::Left, 200, 12, &groups);

        // Outer group: 5px padding, then leaf, 3px gap, inner group.
        assert_eq!(runs[0].x, 17);
        assert_eq!(runs[1].x, 32);
        assert_eq!(runs[2].x, 48);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].x, 12);
        assert_eq!(nodes[0].width, 53);
    }

    #[test]
    fn bluetooth_hit_box_checks_y_and_edges() {
        let layout = BarLayout {
            bluetooth_boxes: vec![(560, 620)],
            ..BarLayout::default()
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
    fn draw_image_preserves_aspect_in_wide_box() {
        // Square 4x4 source into a 16x8 box: fitted 8x8 centered at x=4.
        let src = [255u8, 0, 0, 255].repeat(16);
        let mut pixels = vec![0u8; 16 * 8 * 4];
        draw_image(&mut pixels, 16, 8, 0, 0, 16, 8, 4, 4, &src);
        let px = |x: usize, y: usize| &pixels[(y * 16 + x) * 4..(y * 16 + x) * 4 + 4];
        assert_eq!(px(0, 0), &[0, 0, 0, 0]); // letterbox left
        assert_eq!(px(3, 4), &[0, 0, 0, 0]);
        assert_ne!(px(4, 0), &[0, 0, 0, 0]); // fitted area starts
        assert_ne!(px(11, 7), &[0, 0, 0, 0]);
        assert_eq!(px(12, 4), &[0, 0, 0, 0]); // letterbox right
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
mod vertical_widget_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn vertical_nested_widget_rows_all_draw() {
        let dir = std::env::temp_dir().join(format!("hyprrust-vtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("w.toml"),
            "[[row]]\nsource=\"sys.cpu\"\nformat=\"{value}%\"\n\n[[row]]\nsource=\"sys.ram\"\nformat=\"{value}%\"\n\n[[row]]\nsource=\"sys.temp\"\nformat=\"{value}\"\n\n[[row]]\nsource=\"sys.storage\"\nformat=\"{value}%\"\n",
        )
        .unwrap();
        let cfg_path = dir.join("c.toml");
        std::fs::write(
            &cfg_path,
            "[bar]\nwidth=48\nheight=400\nposition=\"left\"\n[[module]]\nzone=\"center\"\ntype=\"group\"\nbackground=\"#111111\"\n[[module.modules]]\ntype=\"group\"\nwidget=\"w.toml\"\nbackground=\"#00000000\"\n[[module.modules]]\ntype=\"clock\"\nformat=\"%H\"\n",
        )
        .unwrap();
        let config = crate::config::Config::load_from(&cfg_path).unwrap();
        let mut text = TextRenderer::new(&config.font);
        let histories = vec![std::collections::VecDeque::new(); 8];
        let custom = vec![String::new(); config.runtime_modules.len()];
        let occupied: Vec<String> = vec!["1".into()];
        let network = crate::metrics::NetworkInfo::default();
        let media = crate::metrics::MediaInfo::default();
        let active_by_monitor: HashMap<String, String> = HashMap::new();
        let occupied_by_monitor: HashMap<String, Vec<String>> = HashMap::new();
        let clock_cache: HashMap<String, String> = HashMap::new();
        let data = BarData {
            workspace: "1",
            window_title: "",
            window_class: "",
            metrics: crate::metrics::SystemMetrics {
                cpu: Some(10),
                ram: Some(20),
                temp: Some(30),
                storage: Some(40),
                battery: None,
                brightness: None,
                gpu: None,
                cpu_freq: None,
                privacy_camera: false,
            },
            bluetooth_on: Some(true),
            notifications: 0,
            submap: "",
            layout: "",
            network: &network,
            audio: Default::default(),
            media: &media,
            notif_latest: "",
            tray: &[],
            occupied: &occupied,
            urgent: &[],
            custom: &custom,
            histories: &histories,
            hovered_module: None,
            monitor: "",
            active_by_monitor: &active_by_monitor,
            occupied_by_monitor: &occupied_by_monitor,
            clock_cache: &clock_cache,
            clock_fallback: "--:--:--",
            idle_active: false,
        };
        let mut buf = vec![0u8; 48 * 400 * 4];
        let layout = draw_bar(
            &mut buf, 48, 400, &mut text, &config, &data, None, 1.0, true,
        );
        eprintln!(
            "modules={} boxes={:?}",
            config.runtime_modules.len(),
            layout
                .module_boxes
                .iter()
                .map(|(m, _, y, _, _)| (*m, *y))
                .collect::<Vec<_>>()
        );
        assert!(
            layout.module_boxes.len() >= 5,
            "expected widget rows + clock boxed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
