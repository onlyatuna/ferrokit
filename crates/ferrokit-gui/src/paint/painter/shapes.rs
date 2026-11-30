// SPDX-License-Identifier: MIT OR Apache-2.0
//! Painter shape geometry, aliased endpoint handling, and elliptical arc builders.

use super::*;

impl<'a> Painter<'a> {
    /// Draws a line segment between `p1` and `p2`, filling aliased endpoint pixels when applicable.
    pub fn draw_line(&mut self, p1: PointF, p2: PointF) {
        let mut pb = PathBuilder::new();
        pb.move_to(p1.x, p1.y);
        pb.line_to(p2.x, p2.y);
        if let Some(path) = pb.finish() {
            self.stroke_path(&path);
            self.fill_aliased_line_end_pixels(&path, p1, p2);
        }
    }

    /// Fills any missing endpoint pixels for aliased 1px non-butt lines.
    pub(super) fn fill_aliased_line_end_pixels(&mut self, path: &Path, p1: PointF, p2: PointF) {
        let Some(pen) = self.state.pen.as_ref() else {
            return;
        };
        if self.state.render_hints.contains(RenderHint::Antialiasing)
            || pen.width > 1.0
            || pen.cap == LineCap::Butt
        {
            return;
        }

        let transform = self.state.transform;
        let res_scale = tiny_skia::PathStroker::compute_resolution_scale(&transform);
        let Some(outline) = path.stroke(&pen.to_stroke(), res_scale) else {
            return;
        };

        let mut dev_pts = [
            tiny_skia::Point::from_xy(p1.x, p1.y),
            tiny_skia::Point::from_xy(p2.x, p2.y),
        ];
        transform.map_points(&mut dev_pts);

        let mut color = pen.color;
        color.set_alpha(color.alpha() * self.state.opacity);
        let paint = Paint {
            shader: Shader::SolidColor(color),
            blend_mode: self.state.composition_mode.into(),
            anti_alias: false,
            ..Default::default()
        };

        self.update_clip_mask_if_needed();
        let mask_ref = self.cached_mask.as_ref();
        let mut pixmap = self.device.as_pixmap_mut();
        let pw = pixmap.width() as f32;
        let ph = pixmap.height() as f32;

        for d in dev_pts {
            if !(d.x >= 0.0 && d.x < pw && d.y >= 0.0 && d.y < ph) {
                continue;
            }
            let (px, py) = (d.x.floor() as i32, d.y.floor() as i32);
            let Some(mut coverage) = Mask::new(3, 3) else {
                continue;
            };
            let mask_tx = transform.post_translate(-(px - 1) as f32, -(py - 1) as f32);
            coverage.fill_path(&outline, tiny_skia::FillRule::Winding, false, mask_tx);
            if coverage.data()[4] != 0 {
                continue;
            }
            if let Some(pixel_rect) = tiny_skia::Rect::from_xywh(px as f32, py as f32, 1.0, 1.0) {
                let pixel_path = PathBuilder::from_rect(pixel_rect);
                pixmap.fill_path(
                    &pixel_path,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    Transform::identity(),
                    mask_ref,
                );
            }
        }
    }

    /// Draws and fills an axis-aligned rectangle.
    pub fn draw_rect(&mut self, rect: RectF) {
        if let Some(r) = rect.to_tiny_skia_rect() {
            let path = PathBuilder::from_rect(r);
            self.fill_path(&path);
            self.stroke_path(&path);
        }
    }

    /// Fills an axis-aligned rectangle with a solid `color`, leaving the current brush and pen unchanged.
    pub fn fill_rect(&mut self, rect: RectF, color: Color) {
        let saved_brush = std::mem::replace(&mut self.state.brush, Brush::from_color(color));
        let saved_pen = self.state.pen.take();
        if let Some(r) = rect.to_tiny_skia_rect() {
            let path = PathBuilder::from_rect(r);
            self.fill_path(&path);
        }
        self.state.brush = saved_brush;
        self.state.pen = saved_pen;
    }

    /// Draws and fills a rectangle with rounded corners of radii `(rx, ry)`.
    pub fn draw_rounded_rect(&mut self, rect: RectF, rx: f32, ry: f32) {
        let rx = rx.min(rect.width / 2.0).max(0.0);
        let ry = ry.min(rect.height / 2.0).max(0.0);
        if rx <= 0.0 || ry <= 0.0 {
            self.draw_rect(rect);
            return;
        }

        const KAPPA: f32 = 0.552_284_8;
        let kx = rx * KAPPA;
        let ky = ry * KAPPA;
        let x = rect.x;
        let y = rect.y;
        let right = x + rect.width;
        let bottom = y + rect.height;

        let mut pb = PathBuilder::new();
        pb.move_to(x + rx, y);
        pb.line_to(right - rx, y);
        pb.cubic_to(right - rx + kx, y, right, y + ry - ky, right, y + ry);
        pb.line_to(right, bottom - ry);
        pb.cubic_to(
            right,
            bottom - ry + ky,
            right - rx + kx,
            bottom,
            right - rx,
            bottom,
        );
        pb.line_to(x + rx, bottom);
        pb.cubic_to(x + rx - kx, bottom, x, bottom - ry + ky, x, bottom - ry);
        pb.line_to(x, y + ry);
        pb.cubic_to(x, y + ry - ky, x + rx - kx, y, x + rx, y);
        pb.close();

        if let Some(path) = pb.finish() {
            self.fill_path(&path);
            self.stroke_path(&path);
        }
    }

    /// Draws and fills an ellipse inscribed in `rect`.
    pub fn draw_ellipse(&mut self, rect: RectF) {
        if let Some(r) = rect.to_tiny_skia_rect()
            && let Some(path) = PathBuilder::from_oval(r)
        {
            self.fill_path(&path);
            self.stroke_path(&path);
        }
    }

    /// Strokes an open polyline through `points`.
    pub fn draw_polyline(&mut self, points: &[PointF]) {
        if points.len() < 2 {
            return;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(points[0].x, points[0].y);
        for p in &points[1..] {
            pb.line_to(p.x, p.y);
        }
        if let Some(path) = pb.finish() {
            self.stroke_path(&path);
        }
    }

    /// Draws and fills a polygon using the specified `fill_rule`.
    pub fn draw_polygon(&mut self, polygon: &QPolygonF, fill_rule: FillRule) {
        self.draw_polygon_points(polygon.points(), fill_rule);
    }

    /// Draws and fills a polygon from a slice of vertices using `fill_rule`.
    pub fn draw_polygon_points(&mut self, points: &[PointF], fill_rule: FillRule) {
        if points.len() < 2 {
            return;
        }
        if is_rect_polygon(points) {
            self.draw_rect(RectF::new(
                points[0].x,
                points[0].y,
                points[2].x - points[0].x,
                points[2].y - points[0].y,
            ));
            return;
        }

        let mut pb = PathBuilder::new();
        pb.move_to(points[0].x, points[0].y);
        for p in &points[1..] {
            pb.line_to(p.x, p.y);
        }
        pb.close();
        if let Some(path) = pb.finish() {
            self.fill_path_with_rule(&path, fill_rule.into());
            self.stroke_path(&path);
        }
    }

    /// Strokes an elliptical arc inscribed in `rect` from `start_deg` spanning `span_deg`.
    pub fn draw_arc(&mut self, rect: RectF, start_deg: f32, span_deg: f32) {
        if let Some(path) = create_arc_path(rect, start_deg, span_deg) {
            self.stroke_path(&path);
        }
    }

    /// Draws and fills an elliptical pie wedge inscribed in `rect` from `start_deg` spanning `span_deg`.
    pub fn draw_pie(&mut self, rect: RectF, start_deg: f32, span_deg: f32) {
        if let Some(path) = create_pie_path(rect, start_deg, span_deg) {
            self.fill_path(&path);
            self.stroke_path(&path);
        }
    }
}

/// Returns `true` if `pts` forms an axis-aligned rectangle in clockwise/top-left-first order.
pub(super) fn is_rect_polygon(pts: &[PointF]) -> bool {
    let n = pts.len();
    (n == 5 && pts[0] == pts[4] || n == 4)
        && pts[0].x == pts[3].x
        && pts[1].x == pts[2].x
        && pts[0].y == pts[1].y
        && pts[2].y == pts[3].y
        && pts[0].x < pts[2].x
        && pts[0].y < pts[2].y
}

/// Clamps `span_deg` to `[-360.0, 360.0]`, returning `None` if non-finite or near zero.
pub(super) fn clamped_span(span_deg: f32) -> Option<f32> {
    if !span_deg.is_finite() || span_deg.abs() < 1e-4 {
        None
    } else {
        Some(span_deg.clamp(-360.0, 360.0))
    }
}

/// Appends cubic-Bezier segments approximating an elliptical arc in screen-Y-down coordinates.
#[allow(clippy::too_many_arguments)]
fn append_elliptical_arc(
    pb: &mut PathBuilder,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    start_deg: f32,
    span_deg: f32,
    initial_move: bool,
) {
    let segments = (span_deg.abs() / 45.0).ceil().max(1.0) as usize;
    let step_rad = span_deg.to_radians() / segments as f32;
    let start_rad = start_deg.to_radians();

    let start_x = cx + rx * start_rad.cos();
    let start_y = cy - ry * start_rad.sin();
    if initial_move {
        pb.move_to(start_x, start_y);
    } else {
        pb.line_to(start_x, start_y);
    }

    for i in 0..segments {
        let a1 = start_rad + (i as f32) * step_rad;
        let a2 = start_rad + ((i + 1) as f32) * step_rad;
        let delta = (a2 - a1) / 2.0;
        let k = (4.0 / 3.0) * delta.sin() / (1.0 + delta.cos());

        let (s1, c1) = a1.sin_cos();
        let (s2, c2) = a2.sin_cos();

        let cp1x = cx + rx * c1 - k * rx * s1;
        let cp1y = cy - ry * s1 - k * ry * c1;
        let cp2x = cx + rx * c2 + k * rx * s2;
        let cp2y = cy - ry * s2 + k * ry * c2;
        let end_x = cx + rx * c2;
        let end_y = cy - ry * s2;

        pb.cubic_to(cp1x, cp1y, cp2x, cp2y, end_x, end_y);
    }
}

/// Builds an open path for an elliptical arc inscribed in `rect`.
pub fn create_arc_path(rect: RectF, start_deg: f32, span_deg: f32) -> Option<Path> {
    let span = clamped_span(span_deg)?;
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }

    let cx = rect.x + rect.width / 2.0;
    let cy = rect.y + rect.height / 2.0;
    let rx = rect.width / 2.0;
    let ry = rect.height / 2.0;

    let mut pb = PathBuilder::new();
    append_elliptical_arc(&mut pb, cx, cy, rx, ry, start_deg, span, true);
    pb.finish()
}

/// Builds a closed path for an elliptical pie wedge inscribed in `rect`.
pub fn create_pie_path(rect: RectF, start_deg: f32, span_deg: f32) -> Option<Path> {
    let span = clamped_span(span_deg)?;
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }

    let cx = rect.x + rect.width / 2.0;
    let cy = rect.y + rect.height / 2.0;
    let rx = rect.width / 2.0;
    let ry = rect.height / 2.0;

    let mut pb = PathBuilder::new();
    pb.move_to(cx, cy);
    append_elliptical_arc(&mut pb, cx, cy, rx, ry, start_deg, span, false);
    pb.close();
    pb.finish()
}

/// Builds a closed path for an elliptical donut arc inscribed in `rect` with thickness `ring_width`.
pub fn create_donut_arc_path(
    rect: RectF,
    ring_width: f32,
    start_deg: f32,
    span_deg: f32,
) -> Option<Path> {
    let span = clamped_span(span_deg)?;
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }

    let cx = rect.x + rect.width / 2.0;
    let cy = rect.y + rect.height / 2.0;
    let r_out_x = rect.width / 2.0;
    let r_out_y = rect.height / 2.0;
    let r_in_x = (r_out_x - ring_width).max(0.0);
    let r_in_y = (r_out_y - ring_width).max(0.0);

    let mut pb = PathBuilder::new();
    append_elliptical_arc(&mut pb, cx, cy, r_out_x, r_out_y, start_deg, span, true);
    append_elliptical_arc(
        &mut pb,
        cx,
        cy,
        r_in_x,
        r_in_y,
        start_deg + span,
        -span,
        false,
    );
    pb.close();
    pb.finish()
}
