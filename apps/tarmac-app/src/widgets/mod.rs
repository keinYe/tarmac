//! Apple-style graphical progress primitives and shared UI chrome (`docs/app-rust-spec.md` §10.2).
//! Pure GPUI elements (`canvas`, `PathBuilder`, `div`) with zero extra third-party plotting crates.

pub mod bars;
pub mod chrome;
pub mod diff;
pub mod ring;

use gpui::Hsla;

use crate::theme::ThemePalette;

/// Semantic severity band for progress rings and bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricTone {
    Normal,
    Warn,
    Danger,
}

/// Clamps any float percentage to `0.0..=100.0`, mapping NaN/non-finite inputs to `0.0`.
pub fn clamp_percent(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    value.clamp(0.0, 100.0)
}

/// Account quota thresholds: `<50%` normal, `50–79%` warn, `>=80%` danger.
pub fn quota_tone(used_percent: f64) -> MetricTone {
    let pct = clamp_percent(used_percent);
    if pct < 50.0 {
        MetricTone::Normal
    } else if pct < 80.0 {
        MetricTone::Warn
    } else {
        MetricTone::Danger
    }
}

/// Context window thresholds: `<60%` normal, `60–84%` warn, `>=85%` danger.
pub fn context_tone(used_percent: f64) -> MetricTone {
    let pct = clamp_percent(used_percent);
    if pct < 60.0 {
        MetricTone::Normal
    } else if pct < 85.0 {
        MetricTone::Warn
    } else {
        MetricTone::Danger
    }
}

/// System CPU / memory thresholds: `<70%` normal, `70–89%` warn, `>=90%` danger.
pub fn load_tone(used_percent: f64) -> MetricTone {
    let pct = clamp_percent(used_percent);
    if pct < 70.0 {
        MetricTone::Normal
    } else if pct < 90.0 {
        MetricTone::Warn
    } else {
        MetricTone::Danger
    }
}

pub fn context_color(used_percent: Option<f64>, palette: &ThemePalette) -> Hsla {
    match used_percent.map(context_tone) {
        None => palette.text_tertiary,
        Some(MetricTone::Normal) => palette.sys_mint,
        Some(MetricTone::Warn) => palette.sys_orange,
        Some(MetricTone::Danger) => palette.sys_red,
    }
}

pub fn quota_color(used_percent: f64, palette: &ThemePalette) -> Hsla {
    match quota_tone(used_percent) {
        MetricTone::Normal => palette.sys_green,
        MetricTone::Warn => palette.sys_orange,
        MetricTone::Danger => palette.sys_red,
    }
}

pub fn load_color(used_percent: f64, palette: &ThemePalette) -> Hsla {
    match load_tone(used_percent) {
        MetricTone::Normal => palette.sys_green,
        MetricTone::Warn => palette.sys_orange,
        MetricTone::Danger => palette.sys_red,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemePalette;

    #[test]
    fn percent_clamping_handles_nan_infinity_and_bounds() {
        assert_eq!(clamp_percent(f64::NAN), 0.0);
        assert_eq!(clamp_percent(f64::INFINITY), 0.0);
        assert_eq!(clamp_percent(-12.5), 0.0);
        assert_eq!(clamp_percent(42.5), 42.5);
        assert_eq!(clamp_percent(150.0), 100.0);
    }

    #[test]
    fn metric_thresholds_match_apple_design_spec() {
        assert_eq!(quota_tone(0.0), MetricTone::Normal);
        assert_eq!(quota_tone(49.9), MetricTone::Normal);
        assert_eq!(quota_tone(50.0), MetricTone::Warn);
        assert_eq!(quota_tone(79.9), MetricTone::Warn);
        assert_eq!(quota_tone(80.0), MetricTone::Danger);

        assert_eq!(context_tone(59.9), MetricTone::Normal);
        assert_eq!(context_tone(60.0), MetricTone::Warn);
        assert_eq!(context_tone(84.9), MetricTone::Warn);
        assert_eq!(context_tone(85.0), MetricTone::Danger);

        assert_eq!(load_tone(69.9), MetricTone::Normal);
        assert_eq!(load_tone(70.0), MetricTone::Warn);
        assert_eq!(load_tone(89.9), MetricTone::Warn);
        assert_eq!(load_tone(90.0), MetricTone::Danger);

        let dark = ThemePalette::dark();
        assert_eq!(context_color(None, &dark), dark.text_tertiary);
        assert_eq!(context_color(Some(30.0), &dark), dark.sys_mint);
        assert_eq!(context_color(Some(75.0), &dark), dark.sys_orange);
        assert_eq!(context_color(Some(92.0), &dark), dark.sys_red);
        assert_eq!(quota_color(10.0, &dark), dark.sys_green);
        assert_eq!(quota_color(60.0, &dark), dark.sys_orange);
        assert_eq!(quota_color(95.0, &dark), dark.sys_red);
        assert_eq!(load_color(20.0, &dark), dark.sys_green);
        assert_eq!(load_color(80.0, &dark), dark.sys_orange);
        assert_eq!(load_color(95.0, &dark), dark.sys_red);
    }
}
