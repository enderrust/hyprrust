//! Group-tree layout: consecutive runs sharing a group stack become
//! pill nodes; positions are assigned per zone, then nodes draw.

use crate::{
    config::{GroupSpec, Zone},
    draw::{BarLayout, Run, draw_run},
    paint::draw_pill_rect,
    text::TextRenderer,
};

/// One placed layout node: a module leaf or a shared group pill.
pub(crate) struct Node {
    pub(crate) kind: NodeKind,
    pub(crate) x: u32,
    pub(crate) y: u32,
    /// Full width including a container's horizontal padding.
    pub(crate) width: u32,
    /// Full height including a container's vertical padding.
    pub(crate) height: u32,
    /// Space before this node, inherited from its first leaf.
    pub(crate) gap: u32,
}

pub(crate) enum NodeKind {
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
                y: 0,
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
        y: 0,
        width,
        height,
        gap,
    }
}

/// Assigns x positions inside one zone and returns the placed tree.
pub(crate) fn layout_zone(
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
pub(crate) fn draw_nodes(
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
            draw_run(run, pixels, width, height, text, layout, false);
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
        NodeKind::Leaf(index) => {
            draw_run(&runs[*index], pixels, width, height, text, layout, false)
        }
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

/// Vertical-bar layout: zones stack along the length (`y`), runs span the
/// thickness (`x`). Mirrors `layout_zone` with axes swapped.
pub(crate) fn layout_zone_vertical(
    runs: &mut [Run],
    zone: Zone,
    bar_length: u32,
    thickness: u32,
    padding: u32,
    groups: &[GroupSpec],
) -> Vec<Node> {
    let avail_w = thickness.saturating_sub(2 * padding);
    if runs.iter().all(|run| run.groups.is_empty()) {
        for run in runs.iter_mut() {
            run.x = padding;
            run.width = avail_w;
        }
        let total = runs.iter().enumerate().fold(0u32, |sum, (index, run)| {
            sum.saturating_add(run.height)
                .saturating_add(if index == 0 { 0 } else { run.gap })
        });
        let mut y = match zone {
            Zone::Left => padding,
            Zone::Center => bar_length.saturating_sub(total) / 2,
            Zone::Right => bar_length.saturating_sub(padding.saturating_add(total)),
        };
        for (index, run) in runs.iter_mut().enumerate() {
            if index > 0 {
                y = y.saturating_add(run.gap);
            }
            run.y = y;
            y = y.saturating_add(run.height);
        }
        return Vec::new();
    }

    let mut nodes = build_nodes(runs, groups);
    for node in &mut nodes {
        measure_vertical(runs, node, avail_w, groups);
    }
    let total = nodes.iter().enumerate().fold(0u32, |sum, (index, node)| {
        sum.saturating_add(node.height)
            .saturating_add(if index == 0 { 0 } else { node.gap })
    });
    let mut y = match zone {
        Zone::Left => padding,
        Zone::Center => bar_length.saturating_sub(total) / 2,
        Zone::Right => bar_length.saturating_sub(padding.saturating_add(total)),
    };
    for (index, node) in nodes.iter_mut().enumerate() {
        if index > 0 {
            y = y.saturating_add(node.gap);
        }
        place_node_vertical(runs, node, padding, y, avail_w, groups);
        y = y.saturating_add(node.height);
    }
    nodes
}

fn measure_vertical(runs: &[Run], node: &mut Node, avail_w: u32, groups: &[GroupSpec]) {
    node.width = avail_w;
    match &mut node.kind {
        NodeKind::Leaf(index) => {
            node.height = runs[*index].height;
        }
        NodeKind::Group { id, children } => {
            let padding_y = groups
                .get(*id as usize)
                .filter(|spec| spec.styled)
                .map(|spec| spec.padding_y)
                .unwrap_or(0);
            let padding_x = groups
                .get(*id as usize)
                .filter(|spec| spec.styled)
                .map(|spec| spec.padding_x)
                .unwrap_or(0);
            let inner_w = avail_w.saturating_sub(2 * padding_x);
            let mut height = 2 * padding_y;
            for (i, child) in children.iter_mut().enumerate() {
                if i > 0 {
                    height = height.saturating_add(child.gap);
                }
                measure_vertical(runs, child, inner_w, groups);
                height = height.saturating_add(child.height);
            }
            node.height = height;
        }
    }
}

fn place_node_vertical(
    runs: &mut [Run],
    node: &mut Node,
    x: u32,
    y: u32,
    width: u32,
    groups: &[GroupSpec],
) {
    node.x = x;
    node.y = y;
    node.width = width;
    let NodeKind::Group { id, children } = &mut node.kind else {
        if let NodeKind::Leaf(index) = &node.kind {
            runs[*index].x = x;
            runs[*index].y = y;
            runs[*index].width = width;
        }
        return;
    };
    let spec = groups.get(*id as usize).filter(|spec| spec.styled);
    let padding_x = spec.map(|s| s.padding_x).unwrap_or(0);
    let padding_y = spec.map(|s| s.padding_y).unwrap_or(0);
    let child_x = x.saturating_add(padding_x);
    let child_w = width.saturating_sub(2 * padding_x);
    let mut child_y = y.saturating_add(padding_y);
    for (index, child) in children.iter_mut().enumerate() {
        if index > 0 {
            child_y = child_y.saturating_add(child.gap);
        }
        place_node_vertical(runs, child, child_x, child_y, child_w, groups);
        child_y = child_y.saturating_add(child.height);
    }
}

/// Vertical counterpart of `draw_nodes`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_nodes_vertical(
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
            crate::draw::draw_run(run, pixels, width, height, text, layout, true);
        }
        return;
    }
    for node in nodes {
        draw_node_vertical(runs, node, pixels, width, height, text, layout, groups);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_node_vertical(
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
            draw_pill_rect(
                pixels,
                width,
                height,
                node.x,
                node.y,
                node.width,
                node.height,
                background,
                border_color,
                border_width,
                radius,
            );
            for child in children {
                draw_node_vertical(runs, child, pixels, width, height, text, layout, groups);
            }
        }
        NodeKind::Leaf(index) => {
            crate::draw::draw_run(&runs[*index], pixels, width, height, text, layout, true)
        }
    }
}
