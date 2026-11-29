//! Wheel input for terminal programs which handle their own scrolling.

use gpui::Modifiers;
use tarmac_term::alacritty_terminal::term::TermMode;

use super::geometry::ViewportCell;

pub(super) fn pty_wheel(
    mode: TermMode,
    cell: ViewportCell,
    modifiers: Modifiers,
    lines: i32,
) -> Option<Vec<u8>> {
    let up = lines > 0;
    let steps = lines.unsigned_abs() as usize;
    if mode.intersects(TermMode::MOUSE_MODE) {
        return mouse_report(mode, cell, modifiers, up).map(|report| report.repeat(steps));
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

fn mouse_report(
    mode: TermMode,
    cell: ViewportCell,
    modifiers: Modifiers,
    up: bool,
) -> Option<Vec<u8>> {
    let button =
        if up { 64 } else { 65 } + 8 * u8::from(modifiers.alt) + 16 * u8::from(modifiers.control);
    let (col, row) = (cell.col + 1, cell.row + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        return Some(format!("\x1b[<{button};{col};{row}M").into_bytes());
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
