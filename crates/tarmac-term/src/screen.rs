use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Term, TermMode};

/// Screen text as `remote-screen` returns it (docs/tarmac-ctl.md section 4.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenText {
    pub text: String,
    /// The alternate screen (a full-screen program) is active.
    pub alternate: bool,
}

/// Normal screen: up to `lines` scrollback rows plus the whole viewport, like
/// `tmux capture-pane -p -S -N` (a blank viewport bottom is never cut). Alternate screen: the
/// viewport only, `lines` is ignored. `join` re-joins soft-wrapped rows (`-J`). Trailing spaces
/// of each line are removed; the viewport position the UI scrolled to does not matter.
pub(crate) fn screen_text<T>(term: &Term<T>, lines: usize, join: bool) -> ScreenText {
    let alternate = term.mode().contains(TermMode::ALT_SCREEN);
    let grid = term.grid();
    let history = if alternate {
        0
    } else {
        lines.min(grid.history_size())
    };
    let end = grid.screen_lines() as i32;
    let mut rows: Vec<String> = Vec::new();
    let mut continues = false;
    for line in -(history as i32)..end {
        let row = &grid[Line(line)];
        let mut text = String::new();
        for column in 0..grid.columns() {
            let cell = &row[Column(column)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            // A tab leaves its first cell holding '\t'; the cells it skipped stay blank.
            text.push(if cell.c == '\t' { ' ' } else { cell.c });
            text.extend(cell.zerowidth().unwrap_or_default());
        }
        match rows.last_mut() {
            Some(last) if join && continues => last.push_str(&text),
            _ => rows.push(text),
        }
        continues = row[Column(grid.columns() - 1)]
            .flags
            .contains(Flags::WRAPLINE);
    }
    let text = rows
        .iter()
        .map(|row| row.trim_end_matches(' '))
        .collect::<Vec<_>>()
        .join("\n");
    ScreenText { text, alternate }
}

#[cfg(test)]
mod tests {
    use crate::{Mode, Terminal};

    fn terminal(cols: u16, rows: u16, data: &str) -> Terminal {
        let mut term = Terminal::new(Mode::Authoritative, cols, rows).unwrap();
        term.advance(data.as_bytes());
        term
    }

    fn lines(term: &Terminal, n: usize, join: bool) -> Vec<String> {
        term.screen_text(n, join)
            .text
            .split('\n')
            .map(str::to_owned)
            .collect()
    }

    // remote.test.ts: normal buffer returns N scrollback rows plus the whole viewport, without
    // control sequences.
    #[test]
    fn normal_screen_returns_n_scrollback_rows_and_the_whole_viewport() {
        let data: Vec<String> = (0..12)
            .map(|i| format!("\x1b[31mline-{i}\x1b[0m   "))
            .collect();
        let term = terminal(20, 5, &data.join("\r\n"));
        let screen = term.screen_text(3, true);
        assert!(!screen.alternate);
        assert_eq!(
            screen.text,
            "line-4\nline-5\nline-6\nline-7\nline-8\nline-9\nline-10\nline-11"
        );
        assert_eq!(
            lines(&term, 2000, true).len(),
            12,
            "N beyond the scrollback stops at its start"
        );
        assert!(!term.screen_text(30, true).text.contains('\x1b'));
        // A fresh session writes at the top: the blank viewport bottom is never cut.
        let fresh = terminal(20, 6, "READY");
        assert_eq!(lines(&fresh, 1, true), ["READY", "", "", "", "", ""]);
        // The position the UI scrolled to does not matter.
        let mut scrolled = terminal(20, 5, &data.join("\r\n"));
        scrolled
            .term_mut()
            .scroll_display(alacritty_terminal::grid::Scroll::Top);
        assert_eq!(scrolled.screen_text(3, true), screen);
    }

    // remote.test.ts: soft-wrapped rows are joined by default and kept as screen rows with
    // --no-join.
    #[test]
    fn soft_wrapped_rows_are_joined_unless_no_join() {
        let term = terminal(10, 6, "abcd      efghijklmnopqrstu\r\nnext");
        let joined = lines(&term, 6, true);
        assert_eq!(joined[..2], ["abcd      efghijklmnopqrstu", "next"]);
        let rows = lines(&term, 6, false);
        assert_eq!(rows[..4], ["abcd", "efghijklmn", "opqrstu", "next"]);
    }

    // remote.test.ts: alternate screen returns the viewport only and ignores N.
    #[test]
    fn alternate_screen_returns_the_viewport_only() {
        let before: Vec<String> = (0..20).map(|i| format!("shell-{i}")).collect();
        let data = format!(
            "{}\x1b[?1049h\x1b[H\x1b[2Jmenu\r\n› 1. Yes\r\n  2. No",
            before.join("\r\n")
        );
        let term = terminal(20, 4, &data);
        let screen = term.screen_text(2000, false);
        assert!(screen.alternate);
        assert_eq!(screen.text, "menu\n› 1. Yes\n  2. No\n");
    }

    #[test]
    fn wide_combining_and_tab_cells_read_as_text() {
        let term = terminal(12, 3, "中文a\u{301}\tX\r\n123456789012中");
        assert_eq!(
            lines(&term, 0, false)[..3],
            ["中文a\u{301}   X", "123456789012", "中"]
        );
        // A wide character that does not fit wraps without a padding space when joined.
        let term = terminal(5, 3, "abcd中");
        assert_eq!(lines(&term, 0, true)[0], "abcd中");
    }
}
