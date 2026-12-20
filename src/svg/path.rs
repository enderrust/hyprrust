//! Path data flattening and affine transforms.

use super::{Pt, xml::number_list};

#[derive(Clone, Copy)]
pub(super) struct Affine {
    pub(super) a: f32,
    pub(super) b: f32,
    pub(super) c: f32,
    pub(super) d: f32,
    pub(super) e: f32,
    pub(super) f: f32,
}

impl Affine {
    pub(super) const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    pub(super) fn apply(&self, p: Pt) -> Pt {
        (
            self.a * p.0 + self.c * p.1 + self.e,
            self.b * p.0 + self.d * p.1 + self.f,
        )
    }

    /// `self ∘ other`: apply `other` first, then `self`.
    pub(super) fn mul(&self, o: &Self) -> Self {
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

/// Parses an SVG `transform` attribute (translate/scale/rotate/
/// matrix/skewX/skewY lists) into one affine. Unknown functions are skipped.
pub(super) fn parse_transform(s: &str) -> Affine {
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
pub(super) fn arc_step(radius: f32, tol: f32) -> f32 {
    if radius > tol && tol > 0.0 {
        // Sagitta <= tol: r * (1 - cos(step/2)) <= tol.
        (2.0 * (1.0 - tol / radius).clamp(-1.0, 1.0).acos())
            .clamp(0.02, std::f32::consts::FRAC_PI_2)
    } else {
        std::f32::consts::FRAC_PI_2
    }
}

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

pub(super) fn dist(a: Pt, b: Pt) -> f32 {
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
pub(super) fn flatten_path(d: &str, tol: f32) -> Vec<Vec<Pt>> {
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
