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

use paint::{BLACK, Rgb, gradient_colors, opacity_value, parse_color, resolve_paint};
use path::{Affine, flatten_path, parse_transform};
use shape::{LineCap, build_ellipse, build_polygon, build_rect, stroke_outline};
use xml::{Element, number_attr, number_list, parse_elements, parse_style, prop};

mod paint;
mod path;
mod shape;
mod xml;

pub(crate) type Pt = (f32, f32);

const MAX_DEPTH: u32 = 24;
const SUPERSAMPLE: u32 = 4;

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
    fn deeply_nested_groups_are_bounded() {
        let mut svg = String::from(
            "<svg viewBox=\"0 0 24 24\"><rect x=\"4\" y=\"4\" width=\"8\" height=\"8\"/>",
        );
        for _ in 0..10_000 {
            svg.push_str("<g>");
        }
        svg.push_str("<rect x=\"4\" y=\"4\" width=\"8\" height=\"8\"/>");
        for _ in 0..10_000 {
            svg.push_str("</g>");
        }
        svg.push_str("</svg>");
        let mask = rasterize_svg(svg.as_bytes(), 24).unwrap();
        assert_eq!((mask.width, mask.height), (8, 8));
    }

    #[test]
    fn truncated_svg_prefixes_do_not_panic() {
        let svg = br##"<svg viewBox="0 0 24 24"><defs><linearGradient id="g"><stop stop-color="#fff"/></linearGradient></defs><g transform="translate(2 2)"><path fill="url(#g)" d="M2 2C4 0 8 0 10 2S16 6 18 4A2 2 0 0 1 20 8Z"/></g></svg>"##;
        for end in 0..=svg.len() {
            let _ = rasterize_svg(&svg[..end], 24);
        }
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
