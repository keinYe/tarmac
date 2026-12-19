//! Capsule progress bars, macOS Storage-style segmented bars, 4-bar reasoning effort meters and
//! `+added / -removed` diffstat ratio bars.

use gpui::{AnyElement, Div, Hsla, div, prelude::*, px, relative};
use tarmac_proto::ReasoningEffort;

use crate::theme::{ThemePalette, with_alpha};
use crate::widgets::clamp_percent;

/// Normalizes raw positive segment weights into fractions summing to at most `1.0`.
/// Zero weights remain `0.0`; all-zero input produces all `0.0`.
pub fn normalize_segments(values: &[u64]) -> Vec<f32> {
    let total: u128 = values.iter().map(|&v| u128::from(v)).sum();
    if total == 0 {
        return vec![0.0; values.len()];
    }
    values
        .iter()
        .map(|&v| ((v as f64 / total as f64) as f32).clamp(0.0, 1.0))
        .collect()
}

/// Computes normalized `(added_ratio, removed_ratio)` for a diffstat bar.
pub fn diffstat_ratios(added: u32, removed: u32) -> (f32, f32) {
    let total = u64::from(added) + u64::from(removed);
    if total == 0 {
        return (0.0, 0.0);
    }
    let add = (f64::from(added) / total as f64) as f32;
    let del = (f64::from(removed) / total as f64) as f32;
    (add.clamp(0.0, 1.0), del.clamp(0.0, 1.0))
}

/// Fills the available width in a row and in a column alike. `flex_1` grows along the parent's
/// main axis, so in a column card it would otherwise squeeze the bar's height to zero.
fn fill_width(track: Div, height_px: f32) -> Div {
    track
        .flex_1()
        .min_w_0()
        .min_h(px(height_px))
        .max_h(px(height_px))
}

/// Renders a pill-rounded capsule progress bar (`width_px: None` fills available flex width).
pub fn capsule_bar(
    width_px: Option<f32>,
    height_px: f32,
    percent: f64,
    fill_color: Hsla,
    track_color: Hsla,
) -> AnyElement {
    let ratio = (clamp_percent(percent) / 100.0) as f32;
    let radius = height_px * 0.5;
    let mut track = div()
        .h(px(height_px))
        .rounded(px(radius))
        .bg(track_color)
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center();
    track = match width_px {
        Some(w) => track.w(px(w)).flex_shrink_0(),
        None => fill_width(track, height_px),
    };
    if ratio > 0.0 {
        track = track.child(
            div()
                .h_full()
                .w(relative(ratio))
                .rounded(px(radius))
                .bg(fill_color),
        );
    }
    track.into_any_element()
}

/// Renders a macOS Storage-style multi-segment horizontal bar (for example Token breakdown:
/// non-cached input / cache read / cache write / output).
pub fn segmented_bar(
    width_px: Option<f32>,
    height_px: f32,
    segments: &[(u64, Hsla)],
    track_color: Hsla,
) -> AnyElement {
    let values: Vec<u64> = segments.iter().map(|(v, _)| *v).collect();
    let ratios = normalize_segments(&values);
    let radius = height_px * 0.5;
    let mut track = div()
        .h(px(height_px))
        .rounded(px(radius))
        .bg(track_color)
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(1.0));
    track = match width_px {
        Some(w) => track.w(px(w)).flex_shrink_0(),
        None => fill_width(track, height_px),
    };
    for ((_, color), ratio) in segments.iter().zip(ratios) {
        if ratio > 0.001 {
            track = track.child(div().h_full().w(relative(ratio)).bg(*color));
        }
    }
    track.into_any_element()
}

pub fn effort_color(effort: ReasoningEffort, palette: &ThemePalette) -> Hsla {
    match effort {
        ReasoningEffort::Low => palette.sys_green,
        ReasoningEffort::Medium => palette.sys_blue,
        ReasoningEffort::High => palette.sys_orange,
        ReasoningEffort::XHigh => palette.sys_purple,
    }
}

/// Renders the 4-bar ascending reasoning effort strength meter (4 / 6 / 8 / 10 px bars).
pub fn effort_meter(
    effort: ReasoningEffort,
    palette: &ThemePalette,
    on_dark_surface: bool,
) -> AnyElement {
    let level = effort.level();
    let active_color = effort_color(effort, palette);
    let inactive_color = if on_dark_surface {
        with_alpha(gpui::rgb(0xffffff).into(), 0.20)
    } else {
        palette.ring_track
    };
    let heights = [4.0_f32, 6.0, 8.0, 10.0];
    let mut row = div()
        .flex()
        .flex_row()
        .items_end()
        .gap(px(2.0))
        .h(px(10.0))
        .flex_shrink_0();
    for (idx, h) in heights.into_iter().enumerate() {
        let filled = (idx as u8) < level;
        row = row.child(div().w(px(2.5)).h(px(h)).rounded(px(1.5)).bg(if filled {
            active_color
        } else {
            inactive_color
        }));
    }
    row.into_any_element()
}

/// Renders a green/red proportional bar for commit or file diffstat (`+added / -removed`).
pub fn diffstat_bar(added: u32, removed: u32, width_px: f32, palette: &ThemePalette) -> AnyElement {
    let (add_ratio, del_ratio) = diffstat_ratios(added, removed);
    let mut track = div()
        .w(px(width_px))
        .h(px(6.0))
        .rounded(px(3.0))
        .bg(palette.ring_track)
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(1.0))
        .flex_shrink_0();
    if add_ratio > 0.0 {
        track = track.child(div().h_full().w(relative(add_ratio)).bg(palette.sys_green));
    }
    if del_ratio > 0.0 {
        track = track.child(div().h_full().w(relative(del_ratio)).bg(palette.sys_red));
    }
    track.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_normalization_preserves_proportions_and_handles_zero() {
        assert_eq!(normalize_segments(&[]), Vec::<f32>::new());
        assert_eq!(normalize_segments(&[0, 0, 0]), vec![0.0, 0.0, 0.0]);
        let parts = normalize_segments(&[100, 300, 100]);
        assert!((parts[0] - 0.2).abs() < 1e-5);
        assert!((parts[1] - 0.6).abs() < 1e-5);
        assert!((parts[2] - 0.2).abs() < 1e-5);
        let sum: f32 = parts.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5);
    }

    #[test]
    fn diffstat_ratios_cover_zero_pure_add_pure_del_and_mixed() {
        assert_eq!(diffstat_ratios(0, 0), (0.0, 0.0));
        assert_eq!(diffstat_ratios(10, 0), (1.0, 0.0));
        assert_eq!(diffstat_ratios(0, 5), (0.0, 1.0));
        let (a, d) = diffstat_ratios(30, 10);
        assert!((a - 0.75).abs() < 1e-5);
        assert!((d - 0.25).abs() < 1e-5);
    }
}
