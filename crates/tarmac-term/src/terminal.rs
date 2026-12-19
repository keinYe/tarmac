use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::color::COUNT;
use alacritty_terminal::term::{Config, Osc52, Term, TermMode};
use vte::ansi::Processor;

use crate::{COLS, Error, ROWS, SCROLLBACK, palette, screen, snapshot};
use palette::TerminalTheme;

/// DEC Mode 2031 color-scheme report sequence (`CSI ? 997 ; 1 n` dark, `CSI ? 997 ; 2 n` light).
fn theme_report_bytes(theme: TerminalTheme) -> &'static [u8] {
    match theme {
        TerminalTheme::Dark => b"\x1b[?997;1n",
        TerminalTheme::Light => b"\x1b[?997;2n",
    }
}

#[derive(Debug, Default)]
enum Mode2031State {
    #[default]
    Ground,
    Esc,
    Csi {
        buf: [u8; 32],
        len: usize,
        overflow: bool,
    },
}

enum Mode2031Event {
    Set(bool),
    QueryTheme,
    QueryMode,
}

/// Lightweight byte-stream scanner for DEC Mode 2031 (`CSI ? 2031 h/l`, `CSI ? 2031 $ p`,
/// `CSI ? 996 n`) and full reset (`ESC c`) without altering `vte` / `TermSnapshot` state.
#[derive(Debug, Default)]
struct Mode2031Scanner {
    state: Mode2031State,
}

impl Mode2031Scanner {
    fn feed(&mut self, bytes: &[u8], mut on_event: impl FnMut(Mode2031Event)) {
        for &b in bytes {
            match &mut self.state {
                Mode2031State::Ground => match b {
                    0x1b => self.state = Mode2031State::Esc,
                    0x9b => {
                        self.state = Mode2031State::Csi {
                            buf: [0; 32],
                            len: 0,
                            overflow: false,
                        };
                    }
                    _ => {}
                },
                Mode2031State::Esc => match b {
                    b'[' => {
                        self.state = Mode2031State::Csi {
                            buf: [0; 32],
                            len: 0,
                            overflow: false,
                        };
                    }
                    b'c' => {
                        on_event(Mode2031Event::Set(false));
                        self.state = Mode2031State::Ground;
                    }
                    0x1b => {}
                    _ => self.state = Mode2031State::Ground,
                },
                Mode2031State::Csi { buf, len, overflow } => match b {
                    0x1b => self.state = Mode2031State::Esc,
                    0x20..=0x3f => {
                        if *len < buf.len() {
                            buf[*len] = b;
                            *len += 1;
                        } else {
                            *overflow = true;
                        }
                    }
                    0x40..=0x7e => {
                        if !*overflow {
                            let params = &buf[..*len];
                            if params.first() == Some(&b'?') {
                                match b {
                                    b'h' | b'l' => {
                                        if params[1..].split(|&c| c == b';').any(|p| p == b"2031") {
                                            on_event(Mode2031Event::Set(b == b'h'));
                                        }
                                    }
                                    b'n' if params == b"?996" => {
                                        on_event(Mode2031Event::QueryTheme);
                                    }
                                    b'p' if params == b"?2031$" => {
                                        on_event(Mode2031Event::QueryMode);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        self.state = Mode2031State::Ground;
                    }
                    // C0 controls inside CSI do not cancel the sequence in VT terminals.
                    0x00..=0x1a | 0x1c..=0x1f => {}
                    _ => self.state = Mode2031State::Ground,
                },
            }
        }
    }
}

fn replace_first(haystack: &mut Vec<u8>, needle: &[u8], replacement: &[u8]) -> bool {
    if let Some(pos) = haystack.windows(needle.len()).position(|w| w == needle) {
        haystack.splice(pos..pos + needle.len(), replacement.iter().copied());
        true
    } else {
        false
    }
}

/// Who answers terminal queries (spec section 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The daemon's instance: query answers (DA, DSR, DECRQM, colors, text area size) are
    /// returned by [`Terminal::advance`] and must be written back to the PTY.
    Authoritative,
    /// The App's mirror: never answers, like the old `query-guard`.
    NonAuthoritative,
}

/// Collects the events alacritty emits while parsing; they are handled after each call.
#[derive(Clone, Default)]
pub struct Listener(Arc<Mutex<Vec<Event>>>);

impl Listener {
    fn take(&self) -> Vec<Event> {
        mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }
}

/// Emulator configuration; identical for both modes so that both instances agree.
pub(crate) fn config() -> Config {
    Config {
        scrolling_history: SCROLLBACK,
        // The upstream keyboard mode stack overflows (vendor/README.md); xterm.js had no kitty
        // keyboard protocol either.
        kitty_keyboard: false,
        // The old daemon and App ignored OSC 52 (no xterm.js clipboard addon).
        osc52: Osc52::Disabled,
        ..Config::default()
    }
}

struct Size {
    cols: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

fn size(cols: u16, rows: u16) -> Result<Size, Error> {
    if COLS.contains(&cols) && ROWS.contains(&rows) {
        Ok(Size {
            cols: cols.into(),
            rows: rows.into(),
        })
    } else {
        Err(Error::InvalidSize { cols, rows })
    }
}

/// One terminal emulator: alacritty `Term` plus the vte parser that feeds it.
///
/// Feed it whole output records (see [`crate::OutputChunker`]), never re-chunked.
pub struct Terminal {
    mode: Mode,
    term: Term<Listener>,
    parser: Processor,
    events: Listener,
    title: Option<String>,
    theme: TerminalTheme,
    report_theme_mode: bool,
    mode2031_scanner: Mode2031Scanner,
}

impl Terminal {
    pub fn new(mode: Mode, cols: u16, rows: u16) -> Result<Self, Error> {
        let events = Listener::default();
        let term = Term::new(config(), &size(cols, rows)?, events.clone());
        Ok(Self::from_parts(mode, term, Processor::new(), events))
    }

    pub(crate) fn from_parts(
        mode: Mode,
        term: Term<Listener>,
        parser: Processor,
        events: Listener,
    ) -> Self {
        let mut terminal = Self {
            mode,
            term,
            parser,
            events,
            title: None,
            theme: TerminalTheme::Dark,
            report_theme_mode: false,
            mode2031_scanner: Mode2031Scanner::default(),
        };
        terminal.refresh_title();
        terminal
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn theme(&self) -> TerminalTheme {
        self.theme
    }

    /// Updates the default theme used to answer OSC 4/10/11/12 queries. If the authoritative
    /// session enabled DEC Mode 2031 and the theme changed, returns the `CSI ? 997 ; 1/2 n`
    /// report bytes that must be written back to the PTY.
    pub fn set_theme(&mut self, theme: TerminalTheme) -> Vec<u8> {
        let changed = self.theme != theme;
        self.theme = theme;
        if self.mode == Mode::Authoritative && self.report_theme_mode && changed {
            theme_report_bytes(theme).to_vec()
        } else {
            Vec::new()
        }
    }

    /// Parse one output record. Returns the query answers to write to the PTY; always empty for
    /// a non-authoritative instance.
    ///
    /// Color query answers use the palette as it is after the whole record.
    pub fn advance(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.parser.advance(&mut self.term, bytes);
        let mut reply = self.handle_events();
        if self.mode == Mode::Authoritative {
            let theme = self.theme;
            let report = &mut self.report_theme_mode;
            self.mode2031_scanner.feed(bytes, |ev| match ev {
                Mode2031Event::Set(enabled) => *report = enabled,
                Mode2031Event::QueryTheme => {
                    reply.extend_from_slice(theme_report_bytes(theme));
                }
                Mode2031Event::QueryMode => {
                    let status = if *report {
                        b"\x1b[?2031;1$y"
                    } else {
                        b"\x1b[?2031;2$y"
                    };
                    if !replace_first(&mut reply, b"\x1b[?2031;0$y", status) {
                        reply.extend_from_slice(status);
                    }
                }
            });
        }
        reply
    }

    /// Deadline of a pending synchronized update (DEC mode 2026); call [`Self::flush_sync`] once
    /// it has passed.
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// End a synchronized update whose deadline has passed. Returns query answers like
    /// [`Self::advance`].
    pub fn flush_sync(&mut self) -> Vec<u8> {
        if self.sync_deadline().is_some() {
            self.parser.stop_sync(&mut self.term);
        }
        self.handle_events()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), Error> {
        self.term.resize(size(cols, rows)?);
        Ok(())
    }

    pub fn cols(&self) -> u16 {
        // Bounded by `COLS` / `ROWS` on every path that sets the size.
        self.term.columns() as u16
    }

    pub fn rows(&self) -> u16 {
        self.term.screen_lines() as u16
    }

    /// Window title set by the program (OSC 0/2), `None` when unset or reset.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Cursor position in the viewport as (row, column), zero based.
    pub fn cursor(&self) -> (u16, u16) {
        let point = self.term.grid().cursor.point;
        (point.line.0.max(0) as u16, point.column.0 as u16)
    }

    /// Terminal modes, e.g. `BRACKETED_PASTE`, `APP_CURSOR`, `ALT_SCREEN`, `SHOW_CURSOR`.
    pub fn term_mode(&self) -> TermMode {
        *self.term.mode()
    }

    /// The emulator, for rendering.
    pub fn term(&self) -> &Term<Listener> {
        &self.term
    }

    /// The emulator, for UI-only state (scroll position, selection, vi mode). Terminal content
    /// must only change through [`Self::advance`] and [`Self::resize`], or the instances diverge.
    pub fn term_mut(&mut self) -> &mut Term<Listener> {
        &mut self.term
    }

    /// Plain text of the screen, see [`screen::ScreenText`].
    pub fn screen_text(&self, lines: usize, join: bool) -> screen::ScreenText {
        screen::screen_text(&self.term, lines, join)
    }

    /// Structured snapshot: zstd (level 3) of postcard, see [`crate::SNAPSHOT_FORMAT`]. Take it
    /// only between records.
    pub fn snapshot(&self) -> Vec<u8> {
        snapshot::encode(&self.term, &self.parser)
    }

    /// Rebuild a terminal from [`Self::snapshot`] bytes. Corrupt, unknown or inconsistent data
    /// is an error; UI-only state (selection, vi mode, scroll position) is reset. The vi mode
    /// cursor position is kept: region scrolls move it even outside vi mode.
    pub fn restore(bytes: &[u8], mode: Mode) -> Result<Self, Error> {
        let (term, parser) = snapshot::decode(bytes)?;
        let events = Listener::default();
        let mut term = Term::from_state(term, config(), events.clone());
        term.selection = None;
        if term.mode().contains(TermMode::VI) {
            term.toggle_vi_mode();
        }
        term.scroll_display(alacritty_terminal::grid::Scroll::Bottom);
        events.take();
        Ok(Self::from_parts(mode, term, parser, events))
    }

    #[cfg(test)]
    pub(crate) fn parts(&self) -> (&Term<Listener>, &Processor) {
        (&self.term, &self.parser)
    }

    fn handle_events(&mut self) -> Vec<u8> {
        let mut reply = Vec::new();
        let mut maybe_reset = false;
        let authoritative = self.mode == Mode::Authoritative;
        for event in self.events.take() {
            match event {
                Event::Title(title) => self.title = Some(title),
                Event::ResetTitle => self.title = None,
                // Also sent by a full reset (RIS), which clears the title without an event.
                Event::CursorBlinkingChange => maybe_reset = true,
                Event::PtyWrite(text) if authoritative => reply.extend_from_slice(text.as_bytes()),
                Event::ColorRequest(index, format) if authoritative && index < COUNT => {
                    let color = self.term.colors()[index]
                        .unwrap_or_else(|| palette::default_color_for(self.theme, index));
                    reply.extend_from_slice(format(color).as_bytes());
                }
                // No pixel size is known here (CSI 14 t); OSC 52 is disabled; the rest are UI
                // notifications.
                _ => (),
            }
        }
        if maybe_reset {
            self.refresh_title();
        }
        reply
    }

    /// Read the title back from the emulator: `set_options` re-announces it.
    fn refresh_title(&mut self) {
        self.term.set_options(config());
        for event in self.events.take() {
            match event {
                Event::Title(title) => self.title = Some(title),
                Event::ResetTitle => self.title = None,
                _ => (),
            }
        }
    }
}
