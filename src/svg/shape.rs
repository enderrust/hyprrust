//! Primitive shape polygons and stroke outlines.

use std::collections::HashMap;

use super::{
    Pt,
    path::{arc_step, dist},
    xml::{number_attr, number_list},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LineCap {
    Butt,
    Round,
    Square,
}

pub(super) fn build_rect(attrs: &HashMap<String, String>, tol: f32) -> Vec<Vec<Pt>> {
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

pub(super) fn build_ellipse(
    attrs: &HashMap<String, String>,
    circle: bool,
    tol: f32,
) -> Vec<Vec<Pt>> {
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

pub(super) fn build_polygon(attrs: &HashMap<String, String>, closed: bool) -> Vec<Vec<Pt>> {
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
pub(super) fn stroke_outline(
    polys: &[Vec<Pt>],
    width: f32,
    cap: LineCap,
    tol: f32,
) -> Vec<Vec<Pt>> {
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
