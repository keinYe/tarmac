//! Circular progress rings and concentric dual rings drawn via GPUI `canvas` + `PathBuilder`.

use std::f32::consts::PI;

use gpui::{
    AnyElement, Bounds, Hsla, LineCap, LineJoin, PathBuilder, PathStyle, Pixels, SharedString,
    StrokeOptions, Window, canvas, div, point, prelude::*, px,
};

use crate::theme::{self, with_alpha};
use crate::widgets::clamp_percent;

/// Converts a `0.0..=100.0` percentage into a clockwise sweep angle in degrees (`0.0..=360.0`).
pub fn percent_to_sweep_deg(percent: f64) -> f32 {
    (clamp_percent(percent) as f32 / 100.0) * 360.0
}

/// Samples points along a circular arc starting at `start_deg` (0° = 3 o'clock, -90° = 12 o'clock)
/// sweeping clockwise by `sweep_deg` degrees.
pub fn arc_points(
    cx: f32,
    cy: f32,
    radius: f32,
    start_deg: f32,
    sweep_deg: f32,
    segments: usize,
) -> Vec<(f32, f32)> {
    let sweep = sweep_deg.clamp(0.0, 360.0);
    if radius <= 0.0 || sweep <= 0.0 || segments == 0 {
        return Vec::new();
    }
    let steps = ((segments as f32 * (sweep / 360.0)).ceil() as usize).max(2);
    let mut pts = Vec::with_capacity(steps + 1);
    for idx in 0..=steps {
        let t = idx as f32 / steps as f32;
        let rad = (start_deg + sweep * t) * (PI / 180.0);
        pts.push((cx + radius * rad.cos(), cy + radius * rad.sin()));
    }
    pts
}

/// Produces evenly spaced dashed arc segments for rings whose upper limit is unknown.
pub fn dashed_arc_segments(cx: f32, cy: f32, radius: f32, dashes: usize) -> Vec<Vec<(f32, f32)>> {
    if radius <= 0.0 || dashes == 0 {
        return Vec::new();
    }
    let slot = 360.0 / dashes as f32;
    let dash_sweep = slot * 0.58;
    (0..dashes)
        .map(|i| {
            let start = -90.0 + i as f32 * slot;
            arc_points(cx, cy, radius, start, dash_sweep, 32)
        })
        .collect()
}

fn round_stroke(width: f32) -> PathBuilder {
    PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        miter_limit: 4.0,
    }))
}

fn paint_polyline(
    window: &mut Window,
    origin_x: f32,
    origin_y: f32,
    points: &[(f32, f32)],
    closed: bool,
    stroke_px: f32,
    color: Hsla,
) {
    let Some(&(first_x, first_y)) = points.first() else {
        return;
    };
    let mut builder = round_stroke(stroke_px);
    builder.move_to(point(px(origin_x + first_x), px(origin_y + first_y)));
    for &(x, y) in &points[1..] {
        builder.line_to(point(px(origin_x + x), px(origin_y + y)));
    }
    if closed {
        builder.close();
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn paint_ring(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    radius: f32,
    stroke_px: f32,
    percent: Option<f64>,
    fill_color: Hsla,
    track_color: Hsla,
) {
    let ox = bounds.origin.x.as_f32();
    let oy = bounds.origin.y.as_f32();
    let cx = bounds.size.width.as_f32() * 0.5;
    let cy = bounds.size.height.as_f32() * 0.5;
    if radius <= 0.5 {
        return;
    }

    match percent {
        Some(pct) => {
            let track_pts = arc_points(cx, cy, radius, -90.0, 360.0, 48);
            paint_polyline(window, ox, oy, &track_pts, true, stroke_px, track_color);
            let sweep = percent_to_sweep_deg(pct);
            if sweep >= 359.5 {
                paint_polyline(window, ox, oy, &track_pts, true, stroke_px, fill_color);
            } else if sweep > 0.5 {
                let fill_pts = arc_points(cx, cy, radius, -90.0, sweep, 48);
                paint_polyline(window, ox, oy, &fill_pts, false, stroke_px, fill_color);
            }
        }
        None => {
            let dashed = dashed_arc_segments(cx, cy, radius, 8);
            let dash_color = with_alpha(fill_color, 0.72);
            for seg in &dashed {
                paint_polyline(window, ox, oy, seg, false, stroke_px, dash_color);
            }
        }
    }
}

/// Renders a single circular progress ring. When `percent` is `None` (unknown upper bound),
/// renders a dashed orbital ring instead of fabricating a percentage.
pub fn progress_ring(
    size_px: f32,
    stroke_px: f32,
    percent: Option<f64>,
    fill_color: Hsla,
    track_color: Hsla,
) -> AnyElement {
    let radius = ((size_px - stroke_px) * 0.5).max(1.0);
    div()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .child(
            canvas(
                move |bounds, _, _| bounds,
                move |bounds, _, window, _| {
                    paint_ring(
                        window,
                        bounds,
                        radius,
                        stroke_px,
                        percent,
                        fill_color,
                        track_color,
                    );
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Renders a single circular progress ring with a centered monospaced label overlaid inside.
#[allow(clippy::too_many_arguments)]
pub fn progress_ring_labeled(
    size_px: f32,
    stroke_px: f32,
    percent: Option<f64>,
    fill_color: Hsla,
    track_color: Hsla,
    label: impl Into<SharedString>,
    label_color: Hsla,
    font_size_px: f32,
) -> AnyElement {
    div()
        .relative()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .child(progress_ring(
            size_px,
            stroke_px,
            percent,
            fill_color,
            track_color,
        ))
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .font_family(theme::FONT_MONO)
                .text_size(px(font_size_px))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(label_color)
                .child(label.into()),
        )
        .into_any_element()
}

/// Renders concentric dual progress rings (Apple Fitness Rings / Activity Monitor style) for
/// paired metrics such as 5h + 7d quota or CPU + Memory.
pub fn concentric_rings(
    size_px: f32,
    stroke_px: f32,
    outer: (Option<f64>, Hsla),
    inner: Option<(Option<f64>, Hsla)>,
    track_color: Hsla,
) -> AnyElement {
    let outer_radius = ((size_px - stroke_px) * 0.5).max(1.0);
    let inner_radius = (outer_radius - stroke_px - 2.5).max(1.0);
    div()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .child(
            canvas(
                move |bounds, _, _| bounds,
                move |bounds, _, window, _| {
                    paint_ring(
                        window,
                        bounds,
                        outer_radius,
                        stroke_px,
                        outer.0,
                        outer.1,
                        track_color,
                    );
                    if let Some((inner_pct, inner_color)) = inner {
                        paint_ring(
                            window,
                            bounds,
                            inner_radius,
                            stroke_px,
                            inner_pct,
                            inner_color,
                            track_color,
                        );
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_angles_clamp_cleanly_to_full_circle() {
        assert_eq!(percent_to_sweep_deg(-10.0), 0.0);
        assert_eq!(percent_to_sweep_deg(0.0), 0.0);
        assert!((percent_to_sweep_deg(25.0) - 90.0).abs() < 1e-3);
        assert!((percent_to_sweep_deg(50.0) - 180.0).abs() < 1e-3);
        assert!((percent_to_sweep_deg(100.0) - 360.0).abs() < 1e-3);
        assert_eq!(percent_to_sweep_deg(180.0), 360.0);
        assert_eq!(percent_to_sweep_deg(f64::NAN), 0.0);
    }

    #[test]
    fn arc_geometry_starts_at_top_and_stays_on_radius() {
        let pts = arc_points(10.0, 10.0, 8.0, -90.0, 90.0, 36);
        assert!(pts.len() >= 3);
        let (x0, y0) = pts[0];
        let (x1, y1) = *pts.last().unwrap();
        // -90 deg is top (10, 2); sweeping +90 deg lands at 3 o'clock (18, 10).
        assert!((x0 - 10.0).abs() < 1e-3);
        assert!((y0 - 2.0).abs() < 1e-3);
        assert!((x1 - 18.0).abs() < 1e-3);
        assert!((y1 - 10.0).abs() < 1e-3);
        for (x, y) in pts {
            let dist = ((x - 10.0).powi(2) + (y - 10.0).powi(2)).sqrt();
            assert!((dist - 8.0).abs() < 1e-3);
        }
        assert!(arc_points(10.0, 10.0, 0.0, -90.0, 90.0, 12).is_empty());
        assert!(arc_points(10.0, 10.0, 8.0, -90.0, 0.0, 12).is_empty());
    }

    #[test]
    fn dashed_segments_produce_requested_count_for_unknown_limits() {
        let segs = dashed_arc_segments(12.0, 12.0, 9.0, 8);
        assert_eq!(segs.len(), 8);
        assert!(segs.iter().all(|s| s.len() >= 2));
        assert!(dashed_arc_segments(12.0, 12.0, 0.0, 8).is_empty());
    }
}
