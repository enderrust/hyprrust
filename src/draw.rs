//! Direct ARGB8888 drawing for the configurable bar and panel.

use crate::{
    config::{Color, Config, GroupSpec, ModuleConfig, ModuleKind, RenderKind, TextStyle, Zone},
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
    pub(crate) occupied: &'a [String],
    pub(crate) urgent: &'a [String],
    pub(crate) custom: &'a [String],
    pub(crate) histories: &'a [std::collections::VecDeque<u8>],
    pub(crate) hovered_module: Option<usize>,
}

/// Positions recorded while drawing, used for pointer hit testing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BarLayout {
    /// Left and right edge of every rendered Bluetooth module.
    pub(crate) bluetooth_boxes: Vec<(u32, u32)>,
    /// One box per rendered run: module, left, top, right, bottom.
    pub(crate) module_boxes: Vec<(usize, u32, u32, u32, u32)>,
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
struct Run {
    text: String,
    color: Color,
    style: TextStyle,
    kind: ModuleKind,
    gap: u32,
    /// Full pill width, including padding and expansion.
    width: u32,
    /// Full pill height.
    height: u32,
    x: u32,
    family: Option<String>,
    module: usize,
    background: Color,
    hover_background: Option<Color>,
    hover_color: Option<Color>,
    border_width: u32,
    border_color: Color,
    radius: u32,
    padding_x: u32,
    padding_y: u32,
    icon: Option<String>,
    icon_color: Color,
    icon_width: u32,
    hovered: bool,
    render: RenderKind,
    fraction: Option<f32>,
    history: std::collections::VecDeque<u8>,
    /// Enclosing group ids, outermost first. Empty for a top-level module.
    groups: Vec<u32>,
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

    for (index, module) in config.runtime_modules.iter().enumerate() {
        let Some(mut runs) = measure_module(text, config, module, data, index) else {
            continue;
        };

        let zone = match module.zone() {
            Zone::Left => &mut left,
            Zone::Center => &mut center,
            Zone::Right => &mut right,
        };
        zone.append(&mut runs);
    }

    let padding = config.bar.padding;
    let groups = &config.groups;
    let left_nodes = layout_zone(&mut left, Zone::Left, width, padding, groups);
    let center_nodes = layout_zone(&mut center, Zone::Center, width, padding, groups);
    let right_nodes = layout_zone(&mut right, Zone::Right, width, padding, groups);

    let mut layout = BarLayout::default();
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

    layout
}

/// One placed layout node: a module leaf or a shared group pill.
struct Node {
    kind: NodeKind,
    x: u32,
    /// Full width including a container's horizontal padding.
    width: u32,
    /// Full height including a container's vertical padding.
    height: u32,
    /// Space before this node, inherited from its first leaf.
    gap: u32,
}

enum NodeKind {
    Leaf(usize),
    Group { id: u32, children: Vec<Node> },
}

/// Builds the group tree for one zone's runs.
fn build_nodes(runs: &[Run], groups: &[GroupSpec]) -> Vec<Node> {
    build_level(runs, groups, 0, runs.len(), 0)
}

/// Recursively groups consecutive runs that share the same group at `depth`.
fn build_level(
    runs: &[Run],
    groups: &[GroupSpec],
    start: usize,
    end: usize,
    depth: usize,
) -> Vec<Node> {
    let mut nodes = Vec::new();
    let mut index = start;

    while index < end {
        if let Some(&group) = runs[index].groups.get(depth) {
            let group_start = index;
            while index < end && runs[index].groups.get(depth) == Some(&group) {
                index += 1;
            }
            let children = build_level(runs, groups, group_start, index, depth + 1);
            nodes.push(make_group(group, children, groups));
        } else {
            nodes.push(Node {
                kind: NodeKind::Leaf(index),
                x: 0,
                width: runs[index].width,
                height: runs[index].height,
                gap: runs[index].gap,
            });
            index += 1;
        }
    }

    nodes
}

/// Measures a group node from its children and its group spec.
fn make_group(id: u32, children: Vec<Node>, groups: &[GroupSpec]) -> Node {
    let spec = groups.get(id as usize);
    let padding_x = spec
        .filter(|spec| spec.styled)
        .map(|spec| spec.padding_x)
        .unwrap_or(0);
    let padding_y = spec
        .filter(|spec| spec.styled)
        .map(|spec| spec.padding_y)
        .unwrap_or(0);

    let mut width = 2 * padding_x;
    let mut height = 0;
    for (index, child) in children.iter().enumerate() {
        if index > 0 {
            width = width.saturating_add(child.gap);
        }
        width = width.saturating_add(child.width);
        height = height.max(child.height);
    }
    height = height.saturating_add(2 * padding_y);

    let gap = children.first().map(|child| child.gap).unwrap_or(0);

    Node {
        kind: NodeKind::Group { id, children },
        x: 0,
        width,
        height,
        gap,
    }
}

/// Assigns x positions inside one zone and returns the placed tree.
fn layout_zone(
    runs: &mut [Run],
    zone: Zone,
    bar_width: u32,
    padding: u32,
    groups: &[GroupSpec],
) -> Vec<Node> {
    // Preserve the allocation-free path for the common flat module layout.
    if runs.iter().all(|run| run.groups.is_empty()) {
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
        return Vec::new();
    }

    let mut nodes = build_nodes(runs, groups);
    let total = nodes.iter().enumerate().fold(0u32, |sum, (index, node)| {
        sum.saturating_add(node.width)
            .saturating_add(if index == 0 { 0 } else { node.gap })
    });

    let mut x = match zone {
        Zone::Left => padding,
        Zone::Center => bar_width.saturating_sub(total) / 2,
        Zone::Right => bar_width.saturating_sub(padding.saturating_add(total)),
    };

    for (index, node) in nodes.iter_mut().enumerate() {
        if index > 0 {
            x = x.saturating_add(node.gap);
        }
        place_node(runs, node, x, groups);
        x = x.saturating_add(node.width);
    }

    nodes
}

/// Places one node and, for a group, its children.
fn place_node(runs: &mut [Run], node: &mut Node, x: u32, groups: &[GroupSpec]) {
    node.x = x;

    let NodeKind::Group { id, children } = &mut node.kind else {
        if let NodeKind::Leaf(index) = &node.kind {
            runs[*index].x = x;
        }
        return;
    };

    let padding_x = groups
        .get(*id as usize)
        .filter(|spec| spec.styled)
        .map(|spec| spec.padding_x)
        .unwrap_or(0);
    let mut child_x = x.saturating_add(padding_x);
    for (index, child) in children.iter_mut().enumerate() {
        if index > 0 {
            child_x = child_x.saturating_add(child.gap);
        }
        place_node(runs, child, child_x, groups);
        child_x = child_x.saturating_add(child.width);
    }
}

/// Draws one zone: group pills first, then each leaf's pill and text.
#[allow(clippy::too_many_arguments)]
fn draw_nodes(
    runs: &[Run],
    nodes: &[Node],
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    layout: &mut BarLayout,
    groups: &[GroupSpec],
) {
    if nodes.is_empty() {
        for run in runs {
            draw_run(run, pixels, width, height, text, layout);
        }
        return;
    }
    for node in nodes {
        draw_node(runs, node, pixels, width, height, text, layout, groups);
    }
}

/// Draws a group pill and its children, or one module leaf.
#[allow(clippy::too_many_arguments)]
fn draw_node(
    runs: &[Run],
    node: &Node,
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    layout: &mut BarLayout,
    groups: &[GroupSpec],
) {
    match &node.kind {
        NodeKind::Group { id, children } => {
            let first = &runs[first_leaf(children)];
            let spec = groups.get(*id as usize);
            let hovered = node_hovered(node, runs);

            let background = spec
                .and_then(|spec| spec.background)
                .unwrap_or(first.background);
            let background = if hovered {
                spec.and_then(|spec| spec.hover_background)
                    .unwrap_or(background)
            } else {
                background
            };
            let border_width = spec
                .and_then(|spec| spec.border_width)
                .unwrap_or(first.border_width);
            let border_color = spec
                .and_then(|spec| spec.border_color)
                .unwrap_or(first.border_color);
            let radius = spec.and_then(|spec| spec.radius).unwrap_or(first.radius);
            let y = height.saturating_sub(node.height) / 2;

            draw_pill_rect(
                pixels,
                width,
                height,
                node.x,
                y,
                node.width,
                node.height,
                background,
                border_color,
                border_width,
                radius,
            );

            for child in children {
                draw_node(runs, child, pixels, width, height, text, layout, groups);
            }
        }
        NodeKind::Leaf(index) => draw_run(&runs[*index], pixels, width, height, text, layout),
    }
}

/// First leaf of a node. Groups are never empty.
fn first_leaf(children: &[Node]) -> usize {
    match &children[0].kind {
        NodeKind::Leaf(index) => *index,
        NodeKind::Group { children, .. } => first_leaf(children),
    }
}

/// True when any leaf inside this node is hovered.
fn node_hovered(node: &Node, runs: &[Run]) -> bool {
    match &node.kind {
        NodeKind::Leaf(index) => runs[*index].hovered,
        NodeKind::Group { children, .. } => children.iter().any(|child| node_hovered(child, runs)),
    }
}

/// Draws one module leaf: optional own pill, text, bar, or graph.
fn draw_run(
    run: &Run,
    pixels: &mut [u8],
    width: u32,
    height: u32,
    text: &mut TextRenderer,
    layout: &mut BarLayout,
) {
    let pill_y = height.saturating_sub(run.height) / 2;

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

    if run.groups.is_empty() {
        let background = if run.hovered {
            run.hover_background.unwrap_or(run.background)
        } else {
            run.background
        };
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

    let line_height = run.style.line_height.ceil() as u32;
    let text_y = height.saturating_sub(line_height) / 2;
    let color = if run.hovered {
        run.hover_color.unwrap_or(run.color)
    } else {
        run.color
    };
    let mut text_x = run.x.saturating_add(run.padding_x);

    if let Some(icon) = run.icon.as_deref().filter(|icon| !icon.is_empty()) {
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

    draw_value(run, pixels, width, height, text, text_x, text_y, color);

    layout.module_boxes.push((
        run.module,
        run.x,
        pill_y,
        run.x.saturating_add(run.width),
        pill_y.saturating_add(run.height),
    ));

    if run.kind == ModuleKind::Bluetooth {
        layout
            .bluetooth_boxes
            .push((run.x, run.x.saturating_add(run.width)));
    }
}

/// Paints one optional pill background and border.
#[allow(clippy::too_many_arguments)]
fn draw_pill(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    run: &Run,
    pill_width: u32,
    background: Color,
    border_color: Color,
    border_width: u32,
    radius: u32,
) {
    let pill_height = run
        .height
        .max(run.style.line_height.ceil() as u32 + 2 * run.padding_y);
    let y = height.saturating_sub(pill_height) / 2;

    draw_pill_rect(
        pixels,
        width,
        height,
        x,
        y,
        pill_width,
        pill_height,
        background,
        border_color,
        border_width,
        radius,
    );
}

/// Fills one already-positioned rounded rectangle with border.
#[allow(clippy::too_many_arguments)]
fn draw_pill_rect(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    pill_width: u32,
    pill_height: u32,
    background: Color,
    border_color: Color,
    border_width: u32,
    radius: u32,
) {
    if border_width > 0 && border_color.a > 0 {
        fill_round_rect(
            pixels,
            width,
            height,
            x,
            y,
            pill_width,
            pill_height,
            radius,
            border_color,
        );
        let inset = border_width;
        if background.a > 0 {
            fill_round_rect(
                pixels,
                width,
                height,
                x.saturating_add(inset),
                y.saturating_add(inset),
                pill_width.saturating_sub(2 * inset),
                pill_height.saturating_sub(2 * inset),
                radius.saturating_sub(inset),
                background,
            );
        }
    } else if background.a > 0 {
        fill_round_rect(
            pixels,
            width,
            height,
            x,
            y,
            pill_width,
            pill_height,
            radius,
            background,
        );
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
) {
    let line_height = run.style.line_height.ceil() as u32;
    let content_width = run
        .width
        .saturating_sub(2 * run.padding_x)
        .saturating_sub(run.icon_width)
        .max(text.measure(&run.text, run.style, run.family.as_deref()));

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
        RenderKind::Label => {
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
) -> Option<Vec<Run>> {
    let style = config.font.style(Some(module));
    let gap = module.gap.unwrap_or(config.bar.gap);

    if module.kind.is_separator() {
        return Some(vec![Run {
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
            hovered: false,
            render: RenderKind::Label,
            fraction: None,
            history: std::collections::VecDeque::new(),
            groups: module.group_stack.clone(),
        }]);
    }

    if module.workspace_pills() {
        return workspace_runs(text, module, data, index, style, gap);
    }

    let content = module_content(module, data, index)?;
    if content.is_empty() {
        return None;
    }

    let content = match module.max_width {
        Some(max_width) => text.fit(&content, max_width, style, module.family.as_deref()),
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
    );

    if run.width <= 2 * run.padding_x {
        return None;
    }

    Some(vec![run])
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
) -> Run {
    let padding_x = module.padding_x.unwrap_or(0);
    let padding_y = module.padding_y.unwrap_or(0);
    let icon = resolve_icon(module, data);
    let icon_width = icon
        .as_deref()
        .filter(|icon| !icon.is_empty())
        .map(|icon| text.measure(icon, style, module.family.as_deref()) + 4)
        .unwrap_or(0);
    let content_width = text.measure(&content, style, module.family.as_deref());
    let render = module.render.unwrap_or(RenderKind::Label);
    let graph_width = match render {
        RenderKind::Label => 0,
        RenderKind::Bar | RenderKind::Graph => module.width.unwrap_or(80),
    };
    let width = content_width
        .max(graph_width)
        .saturating_add(icon_width)
        .saturating_add(2 * padding_x)
        .saturating_add(extra_width);
    let height = (style.line_height.ceil() as u32)
        .saturating_add(2 * padding_y)
        .max(module.bar_height.unwrap_or(0));

    let value = metric_value(module, data);
    let named = match module.kind {
        ModuleKind::Bluetooth => data.bluetooth_on.map(|on| if on { "on" } else { "off" }),
        _ => None,
    };
    let history = metric_index(module)
        .and_then(|index| data.histories.get(index))
        .cloned()
        .unwrap_or_default();
    let fraction = value.map(|value| (value as f32 / 100.0).clamp(0.0, 1.0));

    let mut run = Run {
        text: content,
        color,
        style,
        kind: module.kind,
        gap,
        width,
        height,
        x: 0,
        family: module.family.clone(),
        module: index,
        background,
        hover_background: module.hover_background,
        hover_color: module.hover_color,
        border_width: module.border_width.unwrap_or(0),
        border_color: module.border_color.unwrap_or(Color::new(0, 0, 0, 0)),
        radius: module.radius.unwrap_or(0),
        padding_x,
        padding_y,
        icon,
        icon_color: module.icon_color.unwrap_or(color),
        icon_width,
        hovered: data.hovered_module == Some(index),
        render,
        fraction,
        history,
        groups: module.group_stack.clone(),
    };
    apply_state_rules(module, &mut run, value, named);
    run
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
) -> Option<Vec<Run>> {
    let mut names = data.occupied.to_vec();
    let count = module.workspace_count.unwrap_or(10);

    if module.persistent {
        for number in 1..=count {
            let name = number.to_string();
            if !names.iter().any(|entry| entry == &name) {
                names.push(name);
            }
        }
    }
    if !data.workspace.is_empty()
        && data.workspace != "?"
        && !names.iter().any(|entry| entry == data.workspace)
    {
        names.push(data.workspace.to_string());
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
        let active = name == data.workspace;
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
            text, module, data, index, style, gap, content, color, background, extra,
        ));
    }

    Some(runs)
}

/// Resolves an icon prefix, including fixed level ramps and `{value}`.
fn resolve_icon(module: &ModuleConfig, data: &BarData<'_>) -> Option<String> {
    if let Some(levels) = module
        .icon_levels
        .as_ref()
        .filter(|levels| !levels.is_empty())
    {
        let level = metric_value(module, data)
            .map(|value| (value / 10) as usize)
            .unwrap_or(0)
            .min(levels.len() - 1);
        return Some(levels[level].clone());
    }

    let icon = module.icon.as_deref()?;
    let value = metric_value(module, data)
        .map(|value| value.to_string())
        .unwrap_or_default();
    Some(fill(icon, &[("value", &value)]))
}

/// Numeric value of a module, from its built-in kind or `source`.
fn metric_value(module: &ModuleConfig, data: &BarData<'_>) -> Option<u32> {
    if let Some(source) = module.source.as_deref() {
        return match source {
            "sys.cpu" => data.metrics.cpu,
            "sys.ram" => data.metrics.ram,
            "sys.temp" => data.metrics.temp,
            "sys.storage" => data.metrics.storage,
            "sys.battery" => data.metrics.battery,
            _ => None,
        };
    }

    match module.kind {
        ModuleKind::Cpu => data.metrics.cpu,
        ModuleKind::Ram => data.metrics.ram,
        ModuleKind::Temp => data.metrics.temp,
        ModuleKind::Storage => data.metrics.storage,
        ModuleKind::Battery => data.metrics.battery,
        _ => None,
    }
}

/// Index into `BarData::histories` for graph modules.
fn metric_index(module: &ModuleConfig) -> Option<usize> {
    let source = module.source.as_deref();
    if matches!(source, Some("sys.cpu")) || module.kind == ModuleKind::Cpu {
        Some(0)
    } else if matches!(source, Some("sys.ram")) || module.kind == ModuleKind::Ram {
        Some(1)
    } else if matches!(source, Some("sys.temp")) || module.kind == ModuleKind::Temp {
        Some(2)
    } else if matches!(source, Some("sys.storage")) || module.kind == ModuleKind::Storage {
        Some(3)
    } else if matches!(source, Some("sys.battery")) || module.kind == ModuleKind::Battery {
        Some(4)
    } else {
        None
    }
}

/// Applies `[[module.state]]` rules in order; the last match wins.
fn apply_state_rules(
    module: &ModuleConfig,
    run: &mut Run,
    value: Option<u32>,
    named: Option<&str>,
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
    }
}

/// Evaluates the small predicate language used by state rules.
fn predicate_matches(when: &str, value: Option<u32>, named: Option<&str>) -> bool {
    let when = when.trim();

    if let Some((left, right)) = when.split_once("==") {
        let left = left.trim();
        let right = right.trim().trim_matches('"');
        if left == "state" {
            return named == Some(right);
        }
        if let Some(value) = value {
            return value.to_string() == right;
        }
        return false;
    }

    if let Some((left, right)) = when.split_once("!=") {
        let left = left.trim();
        let right = right.trim().trim_matches('"');
        if left == "state" {
            return named != Some(right);
        }
        if let Some(value) = value {
            return value.to_string() != right;
        }
        return false;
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
fn module_content(module: &ModuleConfig, data: &BarData<'_>, index: usize) -> Option<String> {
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
        "wm.workspace" => return Some(fill(format, &[("name", data.workspace)])),
        "wm.title" => return Some(fill(format, &[("title", data.window_title)])),
        "wm.class" => return Some(fill(format, &[("class", data.window_class)])),
        _ => {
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
) {
    // Clear first so a zero-progress frame is fully transparent. A fully open
    // opaque panel already covers every pixel.
    if !(progress >= 1.0 && panel.background.a == 255) {
        pixels.fill(0);
    }

    let style = config.font.style(None);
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

    let max_text_width = content_width.saturating_sub(2 * panel.padding_x);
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
    for (index, row) in rows.iter().take(panel.max_rows).enumerate() {
        let row_y = y + index as u32 * (line_height + panel.row_gap);
        if row_y + line_height > clip_bottom {
            break;
        }

        let raw = crate::panel::fill_row(&panel.format, row, index);
        let label = text.fit(&raw, max_text_width, style, None);
        text.draw(
            pixels,
            width,
            height,
            margin.saturating_add(panel.padding_x),
            row_y,
            &label,
            style,
            panel.item_color,
            None,
        );
    }
}

/// Fills a rounded rectangle with a color, clipping to the buffer.
#[allow(clippy::too_many_arguments)]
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
#[allow(clippy::too_many_arguments)]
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
            for destination in pixels[start..end].as_chunks_mut::<4>().0 {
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
            hovered: false,
            render: RenderKind::Label,
            fraction: None,
            history: std::collections::VecDeque::new(),
            groups: Vec::new(),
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
    fn state_predicates_compare_values_and_named_states() {
        assert!(predicate_matches("value < 15", Some(10), None));
        assert!(!predicate_matches("value < 15", Some(15), None));
        assert!(predicate_matches("value >= 90", Some(90), None));
        assert!(!predicate_matches("value > 90", None, None));
        assert!(predicate_matches("state == \"on\"", None, Some("on")));
        assert!(predicate_matches("state != \"off\"", None, Some("on")));
        assert!(!predicate_matches("nonsense", Some(1), None));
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
