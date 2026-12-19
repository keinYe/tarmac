//! Cell colour resolution for Dark and Light terminal themes, sharing base palettes with
//! `tarmac_term::palette` so renderer colors and daemon OSC 4/10/11/12 query answers stay in sync.

use tarmac_term::alacritty_terminal::term::color::Colors;
use tarmac_term::alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use tarmac_term::palette as term_palette;

use crate::theme::ThemeMode;

const fn rgb(hex: u32) -> Rgb {
    Rgb {
        r: (hex >> 16) as u8,
        g: (hex >> 8) as u8,
        b: hex as u8,
    }
}

pub const FOREGROUND: Rgb = term_palette::FOREGROUND;
pub const BACKGROUND: Rgb = term_palette::BACKGROUND;
/// Underline of a project path under the pointer while Ctrl is held.
pub const LINK: Rgb = rgb(0x4fd1c5);
pub const CURSOR: Rgb = term_palette::CURSOR;
pub const SELECTION: Rgb = rgb(0x3a4a5c);

pub const LIGHT_FOREGROUND: Rgb = term_palette::LIGHT_FOREGROUND;
pub const LIGHT_BACKGROUND: Rgb = term_palette::LIGHT_BACKGROUND;
pub const LIGHT_LINK: Rgb = rgb(0x007aff);
pub const LIGHT_CURSOR: Rgb = term_palette::LIGHT_CURSOR;
pub const LIGHT_SELECTION: Rgb = rgb(0xb3d7ff);

pub const ANSI: [Rgb; 16] = term_palette::ANSI;
pub const LIGHT_ANSI: [Rgb; 16] = term_palette::LIGHT_ANSI;

const DIM_FACTOR: f32 = 0.66;
const LIGHT_DIM_MIX: f32 = 0.38;
/// Minimum WCAG contrast ratio enforced on light backgrounds for explicit foreground colors.
pub const LIGHT_MIN_CONTRAST: f32 = 3.6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPalette {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    pub selection: Rgb,
    pub link: Rgb,
    pub ansi: [Rgb; 16],
    pub is_light: bool,
}

impl TerminalPalette {
    pub const fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self {
                foreground: FOREGROUND,
                background: BACKGROUND,
                cursor: CURSOR,
                selection: SELECTION,
                link: LINK,
                ansi: ANSI,
                is_light: false,
            },
            ThemeMode::Light => Self {
                foreground: LIGHT_FOREGROUND,
                background: LIGHT_BACKGROUND,
                cursor: LIGHT_CURSOR,
                selection: LIGHT_SELECTION,
                link: LIGHT_LINK,
                ansi: LIGHT_ANSI,
                is_light: true,
            },
        }
    }

    pub fn indexed(&self, index: u8) -> Rgb {
        match index {
            0..=15 => self.ansi[index as usize],
            16..=231 => {
                let i = index - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                Rgb {
                    r: level(i / 36),
                    g: level((i / 6) % 6),
                    b: level(i % 6),
                }
            }
            _ => {
                let v = 8 + (index - 232) * 10;
                Rgb { r: v, g: v, b: v }
            }
        }
    }

    pub fn dim(&self, c: Rgb) -> Rgb {
        if self.is_light {
            let mix = |fg: u8, bg: u8| {
                ((fg as f32) * (1.0 - LIGHT_DIM_MIX) + (bg as f32) * LIGHT_DIM_MIX).round() as u8
            };
            Rgb {
                r: mix(c.r, self.background.r),
                g: mix(c.g, self.background.g),
                b: mix(c.b, self.background.b),
            }
        } else {
            dim(c)
        }
    }

    fn named(&self, color: NamedColor) -> Rgb {
        let i = color as usize;
        if i < 16 {
            return self.ansi[i];
        }
        match color {
            NamedColor::Foreground | NamedColor::BrightForeground => self.foreground,
            NamedColor::Background => self.background,
            NamedColor::Cursor => self.cursor,
            NamedColor::DimForeground => self.dim(self.foreground),
            other => self.dim(self.ansi[(other as usize - NamedColor::DimBlack as usize).min(7)]),
        }
    }

    pub fn resolve(&self, color: Color, overrides: &Colors) -> Rgb {
        match color {
            Color::Spec(c) => c,
            Color::Indexed(i) => overrides[i as usize].unwrap_or_else(|| self.indexed(i)),
            Color::Named(n) => overrides[n].unwrap_or_else(|| self.named(n)),
        }
    }

    /// Guards legibility when a running CLI emits hard-coded light-colored text onto a light
    /// canvas (or dark text onto a dark block) by adjusting foreground lightness toward the
    /// opposite pole until WCAG contrast reaches `min_ratio`.
    pub fn ensure_min_contrast(&self, fg: Rgb, bg: Rgb, min_ratio: f32) -> Rgb {
        if !self.is_light || (fg.r == bg.r && fg.g == bg.g && fg.b == bg.b) {
            return fg;
        }
        let bg_lum = relative_luminance(bg);
        if contrast_ratio(relative_luminance(fg), bg_lum) >= min_ratio {
            return fg;
        }
        // Pull toward dark ink on light backgrounds, or toward white on dark background spans.
        let target = if bg_lum >= 0.35 {
            self.foreground
        } else {
            rgb(0xf5f5f7)
        };
        if contrast_ratio(relative_luminance(target), bg_lum) < min_ratio {
            return target;
        }
        let mut lo = 0.0_f32;
        let mut hi = 1.0_f32;
        for _ in 0..8 {
            let mid = (lo + hi) * 0.5;
            let cand = lerp_rgb(fg, target, mid);
            if contrast_ratio(relative_luminance(cand), bg_lum) >= min_ratio {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        lerp_rgb(fg, target, hi)
    }
}

fn lerp_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let ch = |x: u8, y: u8| {
        ((x as f32) * (1.0 - t) + (y as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgb {
        r: ch(a.r, b.r),
        g: ch(a.g, b.g),
        b: ch(a.b, b.b),
    }
}

fn srgb_channel_linear(v: u8) -> f32 {
    let s = v as f32 / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(c: Rgb) -> f32 {
    0.2126 * srgb_channel_linear(c.r)
        + 0.7152 * srgb_channel_linear(c.g)
        + 0.0722 * srgb_channel_linear(c.b)
}

fn contrast_ratio(l1: f32, l2: f32) -> f32 {
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

pub fn to_hsla(c: Rgb) -> gpui::Hsla {
    gpui::rgb((c.r as u32) << 16 | (c.g as u32) << 8 | c.b as u32).into()
}

pub fn dim(c: Rgb) -> Rgb {
    let f = |v: u8| (v as f32 * DIM_FACTOR) as u8;
    Rgb {
        r: f(c.r),
        g: f(c.g),
        b: f(c.b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cube_and_greys_match_xterm() {
        let dark = TerminalPalette::for_mode(ThemeMode::Dark);
        assert_eq!(dark.indexed(16), Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(dark.indexed(196), Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(dark.indexed(21), Rgb { r: 0, g: 0, b: 255 });
        assert_eq!(
            dark.indexed(255),
            Rgb {
                r: 238,
                g: 238,
                b: 238
            }
        );
        assert_eq!(dark.indexed(1), rgb(0xc01c28));
    }

    #[test]
    fn resolve_prefers_overrides_and_dims() {
        let dark = TerminalPalette::for_mode(ThemeMode::Dark);
        let mut colors = Colors::default();
        assert_eq!(
            dark.resolve(Color::Named(NamedColor::Red), &colors),
            ANSI[1]
        );
        assert_eq!(
            dark.resolve(Color::Named(NamedColor::DimRed), &colors),
            dim(ANSI[1])
        );
        let spec = Rgb { r: 1, g: 2, b: 3 };
        colors[1] = Some(spec);
        assert_eq!(dark.resolve(Color::Named(NamedColor::Red), &colors), spec);
        assert_eq!(dark.resolve(Color::Indexed(1), &colors), spec);
    }

    #[test]
    fn light_palette_dims_toward_background_and_enforces_min_contrast() {
        let light = TerminalPalette::for_mode(ThemeMode::Light);
        let bg_lum = relative_luminance(light.background);
        assert!(bg_lum > 0.9);
        // Every light ANSI color must remain clearly legible on the light background.
        for c in light.ansi {
            assert!(
                contrast_ratio(relative_luminance(c), bg_lum) >= 3.5,
                "ANSI color {c:?} has low contrast on light bg"
            );
        }
        // Dimmed light foreground moves closer to background (lighter, not darker).
        let dimmed = light.dim(light.foreground);
        assert!(relative_luminance(dimmed) > relative_luminance(light.foreground));
        assert!(relative_luminance(dimmed) < bg_lum);

        // Pale text hard-coded by a dark-mode CLI is darkened for readability on light bg.
        let pale_white = rgb(0xe6ebf2);
        let adjusted = light.ensure_min_contrast(pale_white, light.background, LIGHT_MIN_CONTRAST);
        assert!(contrast_ratio(relative_luminance(adjusted), bg_lum) >= LIGHT_MIN_CONTRAST - 0.1);

        // Dark mode leaves explicit colors untouched.
        let dark = TerminalPalette::for_mode(ThemeMode::Dark);
        assert_eq!(
            dark.ensure_min_contrast(pale_white, dark.background, LIGHT_MIN_CONTRAST),
            pale_white
        );
    }
}
