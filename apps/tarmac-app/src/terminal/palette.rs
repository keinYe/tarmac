//! Cell colour resolution matching the xterm.js theme in `apps/desktop/src/renderer.tsx`.

use tarmac_term::alacritty_terminal::term::color::Colors;
use tarmac_term::alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

const fn rgb(hex: u32) -> Rgb {
    Rgb {
        r: (hex >> 16) as u8,
        g: (hex >> 8) as u8,
        b: hex as u8,
    }
}

pub const FOREGROUND: Rgb = rgb(0xe4e7ea);
pub const BACKGROUND: Rgb = rgb(0x121417);
/// Underline of a project path under the pointer while Ctrl is held.
pub const LINK: Rgb = rgb(0x4fd1c5);
pub const CURSOR: Rgb = rgb(0xe4e7ea);
pub const SELECTION: Rgb = rgb(0x3a4a5c);

pub const ANSI: [Rgb; 16] = [
    rgb(0x171421),
    rgb(0xc01c28),
    rgb(0x26a269),
    rgb(0xa2734c),
    rgb(0x12488b),
    rgb(0xa347ba),
    rgb(0x2aa1b3),
    rgb(0xd0cfcc),
    rgb(0x5e5c64),
    rgb(0xf66151),
    rgb(0x33da7a),
    rgb(0xe9ad0c),
    rgb(0x2a7bde),
    rgb(0xc061cb),
    rgb(0x33c7de),
    rgb(0xffffff),
];

const DIM_FACTOR: f32 = 0.66;

pub fn indexed(index: u8) -> Rgb {
    match index {
        0..=15 => ANSI[index as usize],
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

fn named(color: NamedColor) -> Rgb {
    let i = color as usize;
    if i < 16 {
        return ANSI[i];
    }
    match color {
        NamedColor::Foreground | NamedColor::BrightForeground => FOREGROUND,
        NamedColor::Background => BACKGROUND,
        NamedColor::Cursor => CURSOR,
        NamedColor::DimForeground => dim(FOREGROUND),
        other => dim(ANSI[(other as usize - NamedColor::DimBlack as usize).min(7)]),
    }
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

pub fn resolve(color: Color, overrides: &Colors) -> Rgb {
    match color {
        Color::Spec(c) => c,
        Color::Indexed(i) => overrides[i as usize].unwrap_or_else(|| indexed(i)),
        Color::Named(n) => overrides[n].unwrap_or_else(|| named(n)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cube_and_greys_match_xterm() {
        assert_eq!(indexed(16), Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(indexed(196), Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(indexed(21), Rgb { r: 0, g: 0, b: 255 });
        assert_eq!(
            indexed(255),
            Rgb {
                r: 238,
                g: 238,
                b: 238
            }
        );
        assert_eq!(indexed(1), rgb(0xc01c28));
    }

    #[test]
    fn resolve_prefers_overrides_and_dims() {
        let mut colors = Colors::default();
        assert_eq!(resolve(Color::Named(NamedColor::Red), &colors), ANSI[1]);
        assert_eq!(
            resolve(Color::Named(NamedColor::DimRed), &colors),
            dim(ANSI[1])
        );
        let spec = Rgb { r: 1, g: 2, b: 3 };
        colors[1] = Some(spec);
        assert_eq!(resolve(Color::Named(NamedColor::Red), &colors), spec);
        assert_eq!(resolve(Color::Indexed(1), &colors), spec);
    }
}
