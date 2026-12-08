//! Wheel and button input for terminal programs which handle the mouse themselves.

use gpui::Modifiers;
use tarmac_term::alacritty_terminal::term::TermMode;

use super::geometry::ViewportCell;

/// A button event for a program with mouse tracking; buttons are 0 left, 1 middle, 2 right.
#[derive(Debug, Clone, Copy)]
pub(super) enum PtyMouse {
    Press(u8),
    Release(u8),
    Drag(u8),
    Motion,
}

pub(super) fn pty_mouse(
    mode: TermMode,
    cell: ViewportCell,
    modifiers: Modifiers,
    event: PtyMouse,
) -> Option<Vec<u8>> {
    let tracking = mode.intersects(TermMode::MOUSE_MODE);
    let (code, release) = match event {
        PtyMouse::Press(button) if tracking => (button, false),
        // Only SGR says which button was released; the legacy encoding always sends 3.
        PtyMouse::Release(button) if tracking => (
            if mode.contains(TermMode::SGR_MOUSE) {
                button
            } else {
                3
            },
            true,
        ),
        PtyMouse::Drag(button)
            if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) =>
        {
            (button + 32, false)
        }
        PtyMouse::Motion if mode.contains(TermMode::MOUSE_MOTION) => (3 + 32, false),
        _ => return None,
    };
    mouse_report(mode, cell, code + modifier_bits(modifiers), release)
}

pub(super) fn pty_wheel(
    mode: TermMode,
    cell: ViewportCell,
    modifiers: Modifiers,
    lines: i32,
) -> Option<Vec<u8>> {
    let up = lines > 0;
    let steps = lines.unsigned_abs() as usize;
    if mode.intersects(TermMode::MOUSE_MODE) {
        let button = if up { 64 } else { 65 } + modifier_bits(modifiers);
        return mouse_report(mode, cell, button, false).map(|report| report.repeat(steps));
    }
    if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
        let key = match (up, mode.contains(TermMode::APP_CURSOR)) {
            (true, true) => b"\x1bOA",
            (true, false) => b"\x1b[A",
            (false, true) => b"\x1bOB",
            (false, false) => b"\x1b[B",
        };
        return Some(key.repeat(steps));
    }
    None
}

fn modifier_bits(modifiers: Modifiers) -> u8 {
    4 * u8::from(modifiers.shift) + 8 * u8::from(modifiers.alt) + 16 * u8::from(modifiers.control)
}

fn mouse_report(mode: TermMode, cell: ViewportCell, button: u8, release: bool) -> Option<Vec<u8>> {
    let (col, row) = (cell.col + 1, cell.row + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{button};{col};{row}{end}").into_bytes());
    }

    let mut report = vec![b'\x1b', b'[', b'M', button + 32];
    for coordinate in [col + 32, row + 32] {
        if mode.contains(TermMode::UTF8_MOUSE) {
            let mut encoded = [0; 4];
            let character = char::from_u32(coordinate as u32)?;
            report.extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
        } else {
            report.push(u8::try_from(coordinate).ok()?);
        }
    }
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::geometry::Half;

    const CELL: ViewportCell = ViewportCell {
        col: 3,
        row: 6,
        half: Half::Left,
    };

    #[test]
    fn reports_wheel_to_mouse_tracking_app_before_alternate_scroll() {
        let scroll = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL | TermMode::APP_CURSOR;
        assert_eq!(
            pty_wheel(TermMode::empty(), CELL, Modifiers::default(), 1),
            None
        );
        assert_eq!(
            pty_wheel(scroll, CELL, Modifiers::default(), -2),
            Some(b"\x1bOB\x1bOB".to_vec())
        );
        let tracking = TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        assert_eq!(
            pty_wheel(scroll | tracking, CELL, Modifiers::default(), 2),
            Some(b"\x1b[<64;4;7M\x1b[<64;4;7M".to_vec())
        );
        let mods = Modifiers {
            alt: true,
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            pty_wheel(tracking, CELL, mods, -1),
            Some(b"\x1b[<89;4;7M".to_vec())
        );
    }

    #[test]
    fn reports_buttons_only_to_mouse_tracking_apps() {
        let none = Modifiers::default();
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            pty_mouse(TermMode::ALT_SCREEN, CELL, none, PtyMouse::Press(0)),
            None
        );
        assert_eq!(
            pty_mouse(sgr, CELL, none, PtyMouse::Press(0)),
            Some(b"\x1b[<0;4;7M".to_vec())
        );
        assert_eq!(
            pty_mouse(sgr, CELL, none, PtyMouse::Release(1)),
            Some(b"\x1b[<1;4;7m".to_vec())
        );
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            pty_mouse(sgr, CELL, ctrl, PtyMouse::Press(0)),
            Some(b"\x1b[<16;4;7M".to_vec())
        );
        let legacy = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            pty_mouse(legacy, CELL, none, PtyMouse::Press(0)),
            Some(b"\x1b[M $'".to_vec())
        );
        assert_eq!(
            pty_mouse(legacy, CELL, none, PtyMouse::Release(0)),
            Some(b"\x1b[M#$'".to_vec())
        );
    }

    #[test]
    fn reports_motion_by_tracking_mode() {
        let none = Modifiers::default();
        let click = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        let drag = TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        let motion = TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE;
        assert_eq!(pty_mouse(click, CELL, none, PtyMouse::Drag(0)), None);
        assert_eq!(
            pty_mouse(drag, CELL, none, PtyMouse::Drag(0)),
            Some(b"\x1b[<32;4;7M".to_vec())
        );
        assert_eq!(pty_mouse(drag, CELL, none, PtyMouse::Motion), None);
        assert_eq!(
            pty_mouse(motion, CELL, none, PtyMouse::Motion),
            Some(b"\x1b[<35;4;7M".to_vec())
        );
    }

    #[test]
    fn encodes_legacy_and_utf8_coordinates_without_wrapping() {
        let mode = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            pty_wheel(mode, CELL, Modifiers::default(), 1),
            Some(b"\x1b[M`$'".to_vec())
        );
        let far = ViewportCell { col: 400, ..CELL };
        assert_eq!(pty_wheel(mode, far, Modifiers::default(), 1), None);
        assert_eq!(
            pty_wheel(mode | TermMode::UTF8_MOUSE, far, Modifiers::default(), 1),
            Some(b"\x1b[M`\xc6\xb1'".to_vec())
        );
    }
}
