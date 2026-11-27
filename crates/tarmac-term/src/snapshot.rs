//! Snapshot encoding (spec section 3): zstd level 3 of postcard of
//! `(format, Term state, vte Processor)`.
//!
//! The vendored types deserialize whatever the bytes say, and some inconsistent values (a cursor
//! outside the grid, a parameter count past the array) would make later parsing panic. So the
//! bytes are first decoded into the mirror types below, which expose every field, and checked;
//! only then are they decoded into the real types. The mirror must match the vendored layout
//! field for field; a unit test re-encodes it and compares.

use std::io::Read;
use std::ops::Range;
use std::time::Duration;

use alacritty_terminal::grid::Cursor;
use alacritty_terminal::index::Line;
use alacritty_terminal::selection::Selection;
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Term, TermMode, TermState};
use alacritty_terminal::vi_mode::ViModeCursor;
use serde::{Deserialize, Serialize};
use vte::ansi::{CharsetIndex, CursorStyle, KeyboardModes, Processor};

use crate::{COLS, Error, ROWS, SCROLLBACK};

/// Value of the `format` field of `snapshot` events.
pub const SNAPSHOT_FORMAT: u32 = 1;

/// Upper bound of a decompressed snapshot; larger data is rejected before decoding.
pub const MAX_SNAPSHOT_BYTES: usize = 256 * 1024 * 1024;

const ZSTD_LEVEL: i32 = 3;

// Upstream limits (alacritty_terminal term/mod.rs, vte lib.rs, params.rs and ansi.rs).
const STACK_MAX_DEPTH: usize = 4096;
const MAX_INTERMEDIATES: usize = 2;
const MAX_PARAMS: usize = 32;
const MAX_OSC_PARAMS: usize = 16;
const SYNC_BUFFER_SIZE: usize = 0x20_0000;
const SYNC_UPDATE_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Serialize)]
#[serde(bound = "")]
struct SnapshotRef<'a, T> {
    format: u32,
    term: &'a Term<T>,
    parser: &'a Processor,
}

#[derive(Deserialize)]
struct Decoded {
    term: TermState,
    parser: Processor,
}

pub(crate) fn encode<T>(term: &Term<T>, parser: &Processor) -> Vec<u8> {
    let snapshot = SnapshotRef {
        format: SNAPSHOT_FORMAT,
        term,
        parser,
    };
    // Writing to memory cannot fail, and every field has a known length for postcard.
    let encoder = zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL)
        .and_then(|mut encoder| encoder.include_checksum(true).map(|()| encoder))
        .expect("zstd encoder in memory");
    postcard::to_io(&snapshot, encoder)
        .expect("postcard serialization of terminal state")
        .finish()
        .expect("zstd finish in memory")
}

pub(crate) fn decode(bytes: &[u8]) -> Result<(TermState, Processor), Error> {
    let raw = decompress(bytes)?;
    let state = checked_state(&raw)?;
    let decoded: Decoded = exact(state)?;
    Ok((decoded.term, decoded.parser))
}

fn decompress(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let decoder = zstd::stream::read::Decoder::with_buffer(bytes).map_err(Error::Decompress)?;
    let mut raw = Vec::new();
    decoder
        .single_frame()
        .take(MAX_SNAPSHOT_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(Error::Decompress)?;
    if raw.len() > MAX_SNAPSHOT_BYTES {
        return Err(Error::SnapshotTooLarge);
    }
    Ok(raw)
}

/// Check the format number and the consistency of the state; returns the encoded state.
fn checked_state(raw: &[u8]) -> Result<&[u8], Error> {
    let (format, state) = postcard::take_from_bytes::<u32>(raw)?;
    if format != SNAPSHOT_FORMAT {
        return Err(Error::UnsupportedFormat(format));
    }
    let mirror: Mirror = exact(state)?;
    mirror.check().map_err(Error::Inconsistent)?;
    Ok(state)
}

fn exact<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, Error> {
    let (value, rest) = postcard::take_from_bytes(bytes)?;
    if !rest.is_empty() {
        return Err(Error::Inconsistent("trailing bytes"));
    }
    Ok(value)
}

/// Decoded state of a terminal, for checks and test comparisons.
#[cfg(test)]
pub(crate) fn mirror_of<T>(term: &Term<T>, parser: &Processor) -> Mirror {
    let raw = postcard::to_stdvec(&SnapshotRef {
        format: SNAPSHOT_FORMAT,
        term,
        parser,
    })
    .unwrap();
    exact(checked_state(&raw).unwrap()).unwrap()
}

#[cfg(test)]
pub(crate) fn raw_of(bytes: &[u8]) -> Vec<u8> {
    decompress(bytes).unwrap()
}

#[cfg(test)]
pub(crate) fn compress(raw: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(raw, ZSTD_LEVEL).unwrap()
}

// Mirror of the vendored state types, in their field order. Fields that need no check are
// still decoded to keep the layout, and read by the tests only.

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Mirror {
    pub term: MirrorTerm,
    pub parser: MirrorProcessor,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct MirrorTerm {
    pub is_focused: bool,
    pub vi_mode_cursor: ViModeCursor,
    pub selection: Option<Selection>,
    pub grid: MirrorGrid,
    pub inactive_grid: MirrorGrid,
    pub active_charset: CharsetIndex,
    pub tabs: Vec<bool>,
    pub mode: TermMode,
    pub scroll_region: Range<Line>,
    pub colors: Colors,
    pub cursor_style: Option<CursorStyle>,
    pub title: Option<String>,
    pub title_stack: Vec<Option<String>>,
    pub keyboard_mode_stack: Vec<KeyboardModes>,
    pub inactive_keyboard_mode_stack: Vec<KeyboardModes>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct MirrorGrid {
    pub cursor: Cursor<Cell>,
    pub saved_cursor: Cursor<Cell>,
    pub raw: MirrorStorage,
    pub columns: usize,
    pub lines: usize,
    pub display_offset: usize,
    pub max_scroll_limit: usize,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct MirrorStorage {
    pub inner: Vec<MirrorRow>,
    pub zero: usize,
    pub visible_lines: usize,
    pub len: usize,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct MirrorRow {
    pub inner: Vec<Cell>,
    pub occ: usize,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct MirrorProcessor {
    pub preceding_char: Option<char>,
    pub sync_timeout: Option<Duration>,
    pub sync_buffer: Vec<u8>,
    pub parser: MirrorParser,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct MirrorParser {
    /// `vte::State`, a unit enum: postcard encodes the variant index as a varint.
    pub state: u32,
    pub intermediates: [u8; MAX_INTERMEDIATES],
    pub intermediate_idx: usize,
    pub subparams: [u8; MAX_PARAMS],
    pub params: [u16; MAX_PARAMS],
    pub current_subparams: u8,
    pub params_len: usize,
    pub param: u16,
    pub osc_raw: Vec<u8>,
    pub osc_params: [(usize, usize); MAX_OSC_PARAMS],
    pub osc_num_params: usize,
    pub ignoring: bool,
    pub partial_utf8: [u8; 4],
    pub partial_utf8_len: usize,
}

impl Mirror {
    fn check(&self) -> Result<(), &'static str> {
        let term = &self.term;
        check_grid(&term.grid)?;
        check_grid(&term.inactive_grid)?;
        let (columns, lines) = (term.grid.columns, term.grid.lines);
        if (term.inactive_grid.columns, term.inactive_grid.lines) != (columns, lines) {
            return Err("grids differ in size");
        }
        if term.tabs.len() != columns {
            return Err("tab stops");
        }
        // Inert outside vi mode, but region scrolls and resizes still add to it. It may lie in
        // history the other grid does not have (after a screen switch), so the bound is loose.
        let vi = term.vi_mode_cursor.point;
        let max_line = SCROLLBACK + usize::from(*ROWS.end());
        if vi.line.0.unsigned_abs() as usize > max_line || vi.column.0 >= usize::from(*COLS.end()) {
            return Err("vi mode cursor");
        }
        let region = &term.scroll_region;
        if region.start.0 < 0 || region.start >= region.end || region.end.0 as usize > lines {
            return Err("scroll region");
        }
        if [
            &term.keyboard_mode_stack,
            &term.inactive_keyboard_mode_stack,
        ]
        .iter()
        .any(|stack| stack.len() > STACK_MAX_DEPTH)
            || term.title_stack.len() > STACK_MAX_DEPTH
        {
            return Err("stack depth");
        }
        self.parser.check()
    }
}

fn check_grid(grid: &MirrorGrid) -> Result<(), &'static str> {
    let within = |range: &std::ops::RangeInclusive<u16>, value: usize| {
        u16::try_from(value).is_ok_and(|value| range.contains(&value))
    };
    if !within(&COLS, grid.columns) || !within(&ROWS, grid.lines) {
        return Err("grid size");
    }
    let raw = &grid.raw;
    if raw.visible_lines != grid.lines
        || raw.len < grid.lines
        || raw.len > raw.inner.len()
        || raw.zero >= raw.inner.len()
    {
        return Err("grid storage");
    }
    let history = raw.len - grid.lines;
    if history > grid.max_scroll_limit
        || grid.max_scroll_limit > SCROLLBACK
        || grid.display_offset > history
    {
        return Err("grid history");
    }
    if raw
        .inner
        .iter()
        .any(|row| row.inner.len() != grid.columns || row.occ > grid.columns)
    {
        return Err("grid row");
    }
    for cursor in [&grid.cursor, &grid.saved_cursor] {
        let point = cursor.point;
        if point.line.0 < 0 || point.line.0 as usize >= grid.lines || point.column.0 >= grid.columns
        {
            return Err("cursor position");
        }
    }
    Ok(())
}

impl MirrorProcessor {
    fn check(&self) -> Result<(), &'static str> {
        if self
            .sync_timeout
            .is_some_and(|remaining| remaining > SYNC_UPDATE_TIMEOUT)
            || self.sync_buffer.len() >= SYNC_BUFFER_SIZE
        {
            return Err("synchronized update");
        }
        let parser = &self.parser;
        if parser.intermediate_idx > MAX_INTERMEDIATES {
            return Err("parser intermediates");
        }
        // Parameter groups (a parameter and its subparameters) must tile the parameters.
        let len = parser.params_len;
        if len > MAX_PARAMS || usize::from(parser.current_subparams) > len {
            return Err("parser parameters");
        }
        let mut index = 0;
        while index < len {
            let group = usize::from(parser.subparams[index]);
            if group == 0 || index + group > len {
                return Err("parser parameters");
            }
            index += group;
        }
        if parser.osc_num_params > MAX_OSC_PARAMS
            || parser.osc_params[..parser.osc_num_params]
                .iter()
                .any(|&(start, end)| start > end || end > parser.osc_raw.len())
        {
            return Err("parser OSC parameters");
        }
        // Only an unfinished prefix (at most 3 bytes) of one character may wait.
        let len = parser.partial_utf8_len;
        let unfinished =
            |error: std::str::Utf8Error| error.valid_up_to() == 0 && error.error_len().is_none();
        if len > 3
            || len > 0 && !std::str::from_utf8(&parser.partial_utf8[..len]).is_err_and(unfinished)
        {
            return Err("parser partial character");
        }
        Ok(())
    }
}
