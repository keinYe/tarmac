//! Default colors used to answer color queries (OSC 4/10/11/12 with `?`) when the program has not
//! set the color itself: dark and light terminal palettes for the 16 named colors, foreground,
//! background and cursor, and the xterm 256-color cube and grey ramp for the rest.

use vte::ansi::{NamedColor, Rgb};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TerminalTheme {
    #[default]
    Dark,
    Light,
}

const fn rgb(hex: u32) -> Rgb {
    Rgb {
        r: (hex >> 16) as u8,
        g: (hex >> 8) as u8,
        b: hex as u8,
    }
}

pub const FOREGROUND: Rgb = rgb(0xe4e7ea);
pub const BACKGROUND: Rgb = rgb(0x121417);
pub const CURSOR: Rgb = rgb(0xe4e7ea);

pub const LIGHT_FOREGROUND: Rgb = rgb(0x1c1c1e);
pub const LIGHT_BACKGROUND: Rgb = rgb(0xfafafa);
pub const LIGHT_CURSOR: Rgb = rgb(0x1c1c1e);

/// Dark ANSI colors 0-15.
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

/// High-contrast light ANSI colors 0-15 tuned for [`LIGHT_BACKGROUND`].
pub const LIGHT_ANSI: [Rgb; 16] = [
    rgb(0x1c1c1e),
    rgb(0xc41a16),
    rgb(0x007a3d),
    rgb(0x8c5a00),
    rgb(0x005cc5),
    rgb(0x8a2be2),
    rgb(0x007a8c),
    rgb(0x5c6370),
    rgb(0x6e7681),
    rgb(0xd93025),
    rgb(0x188038),
    rgb(0xa16207),
    rgb(0x007aff),
    rgb(0xaf52de),
    rgb(0x0284c7),
    rgb(0x2c2c2e),
];

/// Default color of an alacritty color slot (`Term::colors()` index) for the dark theme.
pub fn default_color(index: usize) -> Rgb {
    default_color_for(TerminalTheme::Dark, index)
}

/// Default color of an alacritty color slot (`Term::colors()` index) for `theme`.
pub fn default_color_for(theme: TerminalTheme, index: usize) -> Rgb {
    let (ansi, fg, bg, cursor) = match theme {
        TerminalTheme::Dark => (&ANSI, FOREGROUND, BACKGROUND, CURSOR),
        TerminalTheme::Light => (
            &LIGHT_ANSI,
            LIGHT_FOREGROUND,
            LIGHT_BACKGROUND,
            LIGHT_CURSOR,
        ),
    };
    match index {
        0..=15 => ansi[index],
        16..=231 => {
            let i = (index - 16) as u8;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Rgb {
                r: level(i / 36),
                g: level(i / 6 % 6),
                b: level(i % 6),
            }
        }
        232..=255 => {
            let v = 8 + (index - 232) as u8 * 10;
            Rgb { r: v, g: v, b: v }
        }
        i if i == NamedColor::Background as usize => bg,
        i if i == NamedColor::Cursor as usize => cursor,
        _ => fg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cube_greys_and_theme_match_xterm_and_the_old_renderer() {
        assert_eq!(default_color(1), rgb(0xc01c28));
        assert_eq!(default_color(16), rgb(0x000000));
        assert_eq!(default_color(196), rgb(0xff0000));
        assert_eq!(default_color(231), rgb(0xffffff));
        assert_eq!(default_color(232), rgb(0x080808));
        assert_eq!(default_color(255), rgb(0xeeeeee));
        assert_eq!(default_color(NamedColor::Foreground as usize), FOREGROUND);
        assert_eq!(default_color(NamedColor::Background as usize), BACKGROUND);
        assert_eq!(default_color(NamedColor::Cursor as usize), CURSOR);
    }
}
