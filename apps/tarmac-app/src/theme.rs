//! Visual tokens, Apple Sequoia Dark/Light palettes and font definitions
//! (`docs/design/apple-ui-redesign.html` and `docs/design/fonts.md`).

use gpui::{Hsla, rgb};

pub const FONT_MONO: &str = "Ubuntu Sans Mono";
pub const FONT_UI: &str = "Ubuntu";
pub const FONT_CJK: &str = "MiSans";
/// Nerd Font icons (Private Use Area) used by shell prompts such as powerlevel10k and starship.
pub const FONT_SYMBOLS: &str = "Symbols Nerd Font Mono";

/// Required by the MiSans license (`docs/design/fonts.md`).
pub const FONT_CREDIT: &str = "字体：Ubuntu Sans Mono、Ubuntu（Canonical）；中文字体 MiSans（小米）；图标字体 Symbols Nerd Font（Nerd Fonts）";

pub const TITLEBAR_HEIGHT: f32 = 44.0;
pub const SIDEBAR_WIDTH: f32 = 292.0;
pub const RIGHT_PANEL_WIDTH: f32 = 312.0;

pub const EXITED: u32 = 0x626a73;

pub const CLAUDE: u32 = 0xe8835f;
pub const CODEX: u32 = 0xb8c0cc;
pub const SHELL: u32 = 0x8e95a0;
pub const KIMI: u32 = 0x5ac8fa;
pub const AGY: u32 = 0x7d8dff;

/// Persisted appearance mode (`ui-state.json` `themeMode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

impl ThemeMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(ThemeMode::Dark),
            "light" => Some(ThemeMode::Light),
            _ => None,
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        }
    }

    pub const fn is_dark(self) -> bool {
        matches!(self, ThemeMode::Dark)
    }

    pub const fn to_proto_theme(self) -> tarmac_proto::TerminalTheme {
        match self {
            ThemeMode::Dark => tarmac_proto::TerminalTheme::Dark,
            ThemeMode::Light => tarmac_proto::TerminalTheme::Light,
        }
    }
}

/// Apple Sequoia-inspired semantic palette for Dark and Light appearance modes.
/// Both chrome and terminal canvas adapt cleanly to Dark and Light modes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemePalette {
    pub mode: ThemeMode,
    pub win_bg: Hsla,
    pub titlebar_bg: Hsla,
    pub sidebar_bg: Hsla,
    pub inspector_bg: Hsla,
    pub terminal_bg: Hsla,
    pub surface_1: Hsla,
    pub surface_2: Hsla,
    pub surface_3: Hsla,
    pub popover_bg: Hsla,
    pub popover_border: Hsla,
    pub scrim: Hsla,
    pub hairline: Hsla,
    pub hairline_strong: Hsla,
    pub specular: Hsla,
    pub fill_hover: Hsla,
    pub fill_active: Hsla,
    pub pill_bg: Hsla,
    pub pill_border: Hsla,
    pub ring_track: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_tertiary: Hsla,
    pub text_quaternary: Hsla,
    pub sys_blue: Hsla,
    pub sys_blue_soft: Hsla,
    pub sys_teal: Hsla,
    pub sys_mint: Hsla,
    pub sys_mint_soft: Hsla,
    pub sys_green: Hsla,
    pub sys_green_soft: Hsla,
    pub sys_orange: Hsla,
    pub sys_orange_soft: Hsla,
    pub sys_red: Hsla,
    pub sys_red_soft: Hsla,
    pub sys_purple: Hsla,
    pub sys_purple_soft: Hsla,
    pub sys_indigo: Hsla,
    pub brand_claude: Hsla,
    pub brand_codex: Hsla,
    pub brand_kimi: Hsla,
    pub brand_agy: Hsla,
    pub brand_shell: Hsla,
    pub heat: [Hsla; 5],
    pub diff_add_bg: Hsla,
    pub diff_add_fg: Hsla,
    pub diff_del_bg: Hsla,
    pub diff_del_fg: Hsla,
    pub diff_hunk_bg: Hsla,
    pub diff_hunk_fg: Hsla,
    /// The empty side of a side-by-side row.
    pub diff_blank: Hsla,
}

impl ThemePalette {
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self::dark(),
            ThemeMode::Light => Self::light(),
        }
    }

    pub fn dark() -> Self {
        Self {
            mode: ThemeMode::Dark,
            win_bg: color(0x111216),
            titlebar_bg: rgba(0x18191e, 0.96),
            sidebar_bg: rgba(0x16171c, 0.96),
            inspector_bg: rgba(0x16171c, 0.96),
            terminal_bg: color(0x121417),
            surface_1: color(0x1a1c22),
            surface_2: color(0x22252d),
            surface_3: color(0x2b2f39),
            popover_bg: rgba(0x1e2027, 0.97),
            popover_border: rgba(0xffffff, 0.14),
            scrim: rgba(0x08090c, 0.60),
            hairline: rgba(0xffffff, 0.08),
            hairline_strong: rgba(0xffffff, 0.14),
            specular: rgba(0xffffff, 0.06),
            fill_hover: rgba(0xffffff, 0.06),
            fill_active: rgba(0xffffff, 0.10),
            pill_bg: rgba(0xffffff, 0.06),
            pill_border: rgba(0xffffff, 0.09),
            ring_track: rgba(0xffffff, 0.13),
            text_primary: rgba(0xffffff, 0.92),
            text_secondary: rgba(0xebebf5, 0.65),
            text_tertiary: rgba(0xebebf5, 0.44),
            text_quaternary: rgba(0xebebf5, 0.24),
            sys_blue: color(0x0a84ff),
            sys_blue_soft: rgba(0x0a84ff, 0.18),
            sys_teal: color(0x40c8e0),
            sys_mint: color(0x32d7c8),
            sys_mint_soft: rgba(0x32d7c8, 0.16),
            sys_green: color(0x30d158),
            sys_green_soft: rgba(0x30d158, 0.16),
            sys_orange: color(0xff9f0a),
            sys_orange_soft: rgba(0xff9f0a, 0.18),
            sys_red: color(0xff453a),
            sys_red_soft: rgba(0xff453a, 0.18),
            sys_purple: color(0xbf5af2),
            sys_purple_soft: rgba(0xbf5af2, 0.18),
            sys_indigo: color(0x5e5ce6),
            brand_claude: color(0xe8835f),
            brand_codex: color(0xb8c0cc),
            brand_kimi: color(0x5ac8fa),
            brand_agy: color(0x7d8dff),
            brand_shell: color(0x8e95a0),
            heat: [
                rgba(0xffffff, 0.07),
                rgba(0x30d158, 0.24),
                rgba(0x30d158, 0.48),
                rgba(0x30d158, 0.72),
                color(0x30d158),
            ],
            diff_add_bg: rgba(0x30d158, 0.12),
            diff_add_fg: color(0x6ee794),
            diff_del_bg: rgba(0xff453a, 0.13),
            diff_del_fg: color(0xff8e87),
            diff_hunk_bg: rgba(0x0a84ff, 0.11),
            diff_hunk_fg: color(0x64b5ff),
            diff_blank: rgba(0xffffff, 0.025),
        }
    }

    pub fn light() -> Self {
        Self {
            mode: ThemeMode::Light,
            win_bg: color(0xf5f5f7),
            titlebar_bg: rgba(0xf6f6f8, 0.96),
            sidebar_bg: rgba(0xeeeff3, 0.96),
            inspector_bg: rgba(0xf4f5f8, 0.96),
            terminal_bg: color(0xfafafa),
            surface_1: color(0xffffff),
            surface_2: color(0xf2f3f7),
            surface_3: color(0xe7e8ee),
            popover_bg: rgba(0xffffff, 0.97),
            popover_border: rgba(0x000000, 0.11),
            scrim: rgba(0x0f172a, 0.34),
            hairline: rgba(0x000000, 0.08),
            hairline_strong: rgba(0x000000, 0.14),
            specular: rgba(0xffffff, 0.80),
            fill_hover: rgba(0x000000, 0.05),
            fill_active: rgba(0x000000, 0.09),
            pill_bg: rgba(0x000000, 0.045),
            pill_border: rgba(0x000000, 0.08),
            ring_track: rgba(0x000000, 0.11),
            text_primary: rgba(0x000000, 0.88),
            text_secondary: rgba(0x3c3c43, 0.68),
            text_tertiary: rgba(0x3c3c43, 0.46),
            text_quaternary: rgba(0x3c3c43, 0.26),
            sys_blue: color(0x007aff),
            sys_blue_soft: rgba(0x007aff, 0.14),
            sys_teal: color(0x0099bc),
            sys_mint: color(0x00a99d),
            sys_mint_soft: rgba(0x00a99d, 0.14),
            sys_green: color(0x28cd41),
            sys_green_soft: rgba(0x28cd41, 0.14),
            sys_orange: color(0xff9500),
            sys_orange_soft: rgba(0xff9500, 0.14),
            sys_red: color(0xff3b30),
            sys_red_soft: rgba(0xff3b30, 0.14),
            sys_purple: color(0xaf52de),
            sys_purple_soft: rgba(0xaf52de, 0.14),
            sys_indigo: color(0x5856d6),
            brand_claude: color(0xd96b45),
            brand_codex: color(0x4b5563),
            brand_kimi: color(0x0284c7),
            brand_agy: color(0x4f46e5),
            brand_shell: color(0x64748b),
            heat: [
                rgba(0x000000, 0.06),
                rgba(0x28cd41, 0.24),
                rgba(0x28cd41, 0.48),
                rgba(0x28cd41, 0.74),
                color(0x22b13a),
            ],
            diff_add_bg: rgba(0x28cd41, 0.12),
            diff_add_fg: color(0x166534),
            diff_del_bg: rgba(0xff3b30, 0.12),
            diff_del_fg: color(0x991b1b),
            diff_hunk_bg: rgba(0x007aff, 0.10),
            diff_hunk_fg: color(0x1d4ed8),
            diff_blank: rgba(0x000000, 0.03),
        }
    }
}

pub fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

pub fn rgba(hex: u32, alpha: f32) -> Hsla {
    let mut base: Hsla = rgb(hex).into();
    base.a = alpha.clamp(0.0, 1.0);
    base
}

pub fn with_alpha(mut c: Hsla, alpha: f32) -> Hsla {
    c.a = alpha.clamp(0.0, 1.0);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_parses_toggles_and_formats() {
        assert_eq!(ThemeMode::default(), ThemeMode::Dark);
        assert_eq!(ThemeMode::parse("dark"), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::parse("LIGHT"), Some(ThemeMode::Light));
        assert_eq!(ThemeMode::parse("system"), None);
        assert_eq!(ThemeMode::Dark.toggle(), ThemeMode::Light);
        assert_eq!(ThemeMode::Light.toggle(), ThemeMode::Dark);
        assert_eq!(ThemeMode::Dark.as_str(), "dark");
        assert_eq!(ThemeMode::Light.as_str(), "light");
    }

    #[test]
    fn dark_and_light_palettes_preserve_contrast_and_adapt_terminal_canvas() {
        let dark = ThemePalette::for_mode(ThemeMode::Dark);
        let light = ThemePalette::for_mode(ThemeMode::Light);
        assert!(dark.win_bg.l < 0.2);
        assert!(light.win_bg.l > 0.9);
        assert!(dark.text_primary.l > 0.8);
        assert!(light.text_primary.l < 0.2);
        // Terminal canvas follows appearance mode with high contrast in both modes.
        assert!(dark.terminal_bg.l < 0.15);
        assert!(light.terminal_bg.l > 0.92);
        // Heatmap ramp increases alpha/intensity cleanly.
        assert_eq!(dark.heat.len(), 5);
        assert_eq!(light.heat.len(), 5);
        assert!(dark.heat[4].a >= dark.heat[1].a);
        assert!(light.heat[4].a >= light.heat[1].a);
    }
}
