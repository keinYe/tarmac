//! Keystroke -> PTY byte encoding (legacy xterm encoding, no kitty keyboard protocol).

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Super / Windows / Command: left to the window, never sent.
    pub platform: bool,
}

impl Mods {
    fn param(self) -> u8 {
        1 + self.shift as u8 + 2 * self.alt as u8 + 4 * self.ctrl as u8
    }

    fn any(self) -> bool {
        self.ctrl || self.alt || self.shift
    }
}

#[derive(Clone, Copy, Debug)]
pub struct KeyInput<'a> {
    pub key: &'a str,
    pub key_char: Option<&'a str>,
    pub mods: Mods,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct KeyModes {
    pub app_cursor: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyAction {
    Send(Vec<u8>),
    Copy,
    Paste,
    Text,
    Ignore,
}

/// Shift+Enter sends CSI-u as in the Electron renderer (`renderer.tsx`), which Claude Code & Codex
/// read as "insert newline".
pub const SHIFT_ENTER: &[u8] = b"\x1b[13;2u";

pub fn encode(input: KeyInput<'_>, modes: KeyModes) -> KeyAction {
    let m = input.mods;
    if m.platform {
        return KeyAction::Ignore;
    }
    if m.ctrl && m.shift && !m.alt {
        match input.key {
            "c" | "C" => return KeyAction::Copy,
            "v" | "V" => return KeyAction::Paste,
            // Global window shortcuts (`Ctrl+Shift+N`, `Ctrl+Shift+H`) bubble to App actions.
            "n" | "N" | "h" | "H" => return KeyAction::Ignore,
            _ => {}
        }
    }

    if let Some(bytes) = named_key(input.key, m, modes) {
        return KeyAction::Send(bytes);
    }

    if m.ctrl {
        if let Some(code) = ctrl_code(input.key) {
            let mut out = Vec::with_capacity(2);
            if m.alt {
                out.push(0x1b);
            }
            out.push(code);
            return KeyAction::Send(out);
        }
        return KeyAction::Ignore;
    }
    if m.alt {
        let text = match (input.key_char, input.key) {
            (Some(text), _) => text,
            (None, "space") => " ",
            (None, key) => key,
        };
        if text.chars().count() == 1 {
            let mut out = vec![0x1b];
            out.extend_from_slice(text.as_bytes());
            return KeyAction::Send(out);
        }
        return KeyAction::Ignore;
    }
    match input.key_char {
        Some(text) if !text.is_empty() => KeyAction::Text,
        _ => KeyAction::Ignore,
    }
}

fn named_key(key: &str, m: Mods, modes: KeyModes) -> Option<Vec<u8>> {
    let esc_prefix = |body: &[u8]| -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len() + 1);
        if m.alt {
            out.push(0x1b);
        }
        out.extend_from_slice(body);
        out
    };
    let bytes = match key {
        "enter" => {
            if m.shift && !m.ctrl && !m.alt {
                SHIFT_ENTER.to_vec()
            } else {
                esc_prefix(b"\r")
            }
        }
        "tab" => {
            if m.shift {
                b"\x1b[Z".to_vec()
            } else {
                esc_prefix(b"\t")
            }
        }
        "backspace" => {
            if m.ctrl {
                esc_prefix(b"\x08")
            } else {
                esc_prefix(b"\x7f")
            }
        }
        "escape" => esc_prefix(b"\x1b"),
        "space" if m.ctrl => esc_prefix(b"\x00"),
        "up" => cursor(b'A', m, modes),
        "down" => cursor(b'B', m, modes),
        "right" => cursor(b'C', m, modes),
        "left" => cursor(b'D', m, modes),
        "home" => cursor(b'H', m, modes),
        "end" => cursor(b'F', m, modes),
        "insert" => tilde(2, m),
        "delete" => tilde(3, m),
        "pageup" => tilde(5, m),
        "pagedown" => tilde(6, m),
        "f1" => ss3_fn(b'P', m),
        "f2" => ss3_fn(b'Q', m),
        "f3" => ss3_fn(b'R', m),
        "f4" => ss3_fn(b'S', m),
        "f5" => tilde(15, m),
        "f6" => tilde(17, m),
        "f7" => tilde(18, m),
        "f8" => tilde(19, m),
        "f9" => tilde(20, m),
        "f10" => tilde(21, m),
        "f11" => tilde(23, m),
        "f12" => tilde(24, m),
        _ => return None,
    };
    Some(bytes)
}

fn cursor(final_byte: u8, m: Mods, modes: KeyModes) -> Vec<u8> {
    if m.any() {
        format!("\x1b[1;{}{}", m.param(), final_byte as char).into_bytes()
    } else if modes.app_cursor {
        vec![0x1b, b'O', final_byte]
    } else {
        vec![0x1b, b'[', final_byte]
    }
}

fn ss3_fn(final_byte: u8, m: Mods) -> Vec<u8> {
    if m.any() {
        format!("\x1b[1;{}{}", m.param(), final_byte as char).into_bytes()
    } else {
        vec![0x1b, b'O', final_byte]
    }
}

fn tilde(n: u8, m: Mods) -> Vec<u8> {
    if m.any() {
        format!("\x1b[{};{}~", n, m.param()).into_bytes()
    } else {
        format!("\x1b[{}~", n).into_bytes()
    }
}

fn ctrl_code(key: &str) -> Option<u8> {
    let mut chars = key.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match c {
        'a'..='z' => Some(c as u8 - b'a' + 1),
        'A'..='Z' => Some(c as u8 - b'A' + 1),
        '@' | '2' | ' ' => Some(0x00),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '7' | '/' | '-' => Some(0x1f),
        '8' | '?' => Some(0x7f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: &str, key_char: Option<&str>, mods: Mods) -> KeyAction {
        encode(
            KeyInput {
                key,
                key_char,
                mods,
            },
            KeyModes::default(),
        )
    }

    fn send(bytes: &[u8]) -> KeyAction {
        KeyAction::Send(bytes.to_vec())
    }

    const NONE: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: false,
        platform: false,
    };
    const CTRL_SHIFT: Mods = Mods {
        ctrl: true,
        alt: false,
        shift: true,
        platform: false,
    };
    const SHIFT: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: true,
        platform: false,
    };
    const CTRL: Mods = Mods {
        ctrl: true,
        alt: false,
        shift: false,
        platform: false,
    };
    const ALT: Mods = Mods {
        ctrl: false,
        alt: true,
        shift: false,
        platform: false,
    };

    #[test]
    fn encodes_shift_enter_arrows_ctrl_and_shortcuts() {
        assert_eq!(key("enter", None, NONE), send(b"\r"));
        assert_eq!(key("enter", None, SHIFT), send(SHIFT_ENTER));
        assert_eq!(key("enter", None, ALT), send(b"\x1b\r"));
        assert_eq!(key("up", None, NONE), send(b"\x1b[A"));
        assert_eq!(
            encode(
                KeyInput {
                    key: "up",
                    key_char: None,
                    mods: NONE
                },
                KeyModes { app_cursor: true }
            ),
            send(b"\x1bOA")
        );
        assert_eq!(key("c", Some("c"), CTRL), send(b"\x03"));
        assert_eq!(key("c", None, CTRL_SHIFT), KeyAction::Copy);
        assert_eq!(key("v", None, CTRL_SHIFT), KeyAction::Paste);
        assert_eq!(key("n", None, CTRL_SHIFT), KeyAction::Ignore);
        assert_eq!(key("h", None, CTRL_SHIFT), KeyAction::Ignore);
        assert_eq!(key("a", Some("a"), NONE), KeyAction::Text);
    }
}
