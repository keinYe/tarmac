//! Complete-state comparison of two terminals, corpus loading and cut positions.

use std::path::{Path, PathBuf};
use std::time::Duration;

use alacritty_terminal::term::cell::{Cell, Hyperlink};

use crate::snapshot::{
    Mirror, MirrorGrid, MirrorParser, MirrorProcessor, MirrorRow, MirrorStorage, MirrorTerm,
    mirror_of,
};
use crate::{Mode, OutputChunker, Terminal};

pub fn corpus_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/corpus")
        .join(name)
}

/// Every field of the emulator and parser state, normalized for comparison:
///
/// - ids of hyperlinks without an explicit id come from a process-global counter
///   (`<n>_alacritty`), so two terminals never generate the same ones; they are renamed in order
///   of first appearance, which keeps "these cells share a link" intact;
/// - a pending synchronized update deadline is kept as "pending" only, since its remaining time
///   keeps running;
/// - partial UTF-8 bytes past the stored length are leftovers the parser never reads.
pub fn state(terminal: &Terminal) -> Vec<u8> {
    bytes(&normalized(terminal))
}

pub fn normalized(terminal: &Terminal) -> Mirror {
    let (term, parser) = terminal.parts();
    let mut mirror = mirror_of(term, parser);
    normalize(&mut mirror);
    mirror
}

fn normalize(mirror: &mut Mirror) {
    let parser = &mut mirror.parser;
    parser.sync_timeout = parser.sync_timeout.map(|_| Duration::ZERO);
    let len = parser.parser.partial_utf8_len.min(4);
    parser.parser.partial_utf8[len..].fill(0);
    let mut ids = Vec::new();
    for grid in [&mut mirror.term.grid, &mut mirror.term.inactive_grid] {
        for cell in cells(grid) {
            let Some(link) = cell.hyperlink() else {
                continue;
            };
            let generated = link
                .id()
                .strip_suffix("_alacritty")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if generated {
                let id = link.id().to_owned();
                let index = ids
                    .iter()
                    .position(|known| *known == id)
                    .unwrap_or_else(|| {
                        ids.push(id);
                        ids.len() - 1
                    });
                let name = format!("generated-{index}");
                cell.set_hyperlink(Some(Hyperlink::new(Some(name), link.uri().to_owned())));
            }
        }
    }
}

fn cells(grid: &mut MirrorGrid) -> impl Iterator<Item = &mut Cell> {
    [&mut grid.cursor.template, &mut grid.saved_cursor.template]
        .into_iter()
        .chain(
            grid.raw
                .inner
                .iter_mut()
                .flat_map(|row| row.inner.iter_mut()),
        )
}

/// Path of the first field (and grid cell) that differs, for readable failures. The mirror
/// structs are destructured without `..`, so a field missing here does not compile.
fn difference(a: &Terminal, b: &Terminal) -> String {
    let (a, b) = (normalized(a), normalized(b));
    let MirrorTerm {
        is_focused,
        vi_mode_cursor,
        selection,
        grid,
        inactive_grid,
        active_charset,
        tabs,
        mode,
        scroll_region,
        colors,
        cursor_style,
        title,
        title_stack,
        keyboard_mode_stack,
        inactive_keyboard_mode_stack,
    } = &a.term;
    let t = &b.term;
    let fields = [
        ("is_focused", bytes(is_focused), bytes(&t.is_focused)),
        (
            "vi_mode_cursor",
            bytes(vi_mode_cursor),
            bytes(&t.vi_mode_cursor),
        ),
        ("selection", bytes(selection), bytes(&t.selection)),
        (
            "active_charset",
            bytes(active_charset),
            bytes(&t.active_charset),
        ),
        ("tabs", bytes(tabs), bytes(&t.tabs)),
        ("mode", bytes(mode), bytes(&t.mode)),
        (
            "scroll_region",
            bytes(scroll_region),
            bytes(&t.scroll_region),
        ),
        ("colors", bytes(colors), bytes(&t.colors)),
        ("cursor_style", bytes(cursor_style), bytes(&t.cursor_style)),
        ("title", bytes(title), bytes(&t.title)),
        ("title_stack", bytes(title_stack), bytes(&t.title_stack)),
        (
            "keyboard_mode_stack",
            bytes(keyboard_mode_stack),
            bytes(&t.keyboard_mode_stack),
        ),
        (
            "inactive_keyboard_mode_stack",
            bytes(inactive_keyboard_mode_stack),
            bytes(&t.inactive_keyboard_mode_stack),
        ),
    ];
    let found = fields
        .into_iter()
        .find(|(_, l, r)| l != r)
        .map(|(name, l, r)| format!("term.{name}: {l:?} vs {r:?}"))
        .or_else(|| grid_difference("term.grid", grid, &t.grid))
        .or_else(|| grid_difference("term.inactive_grid", inactive_grid, &t.inactive_grid))
        .or_else(|| parser_difference(&a.parser, &b.parser));
    found.unwrap_or_else(|| "no field differs (comparison bug)".into())
}

fn grid_difference(name: &str, a: &MirrorGrid, b: &MirrorGrid) -> Option<String> {
    let MirrorGrid {
        cursor,
        saved_cursor,
        raw,
        columns,
        lines,
        display_offset,
        max_scroll_limit,
    } = a;
    let MirrorStorage {
        inner,
        zero,
        visible_lines,
        len,
    } = raw;
    let fields = [
        ("cursor", bytes(cursor), bytes(&b.cursor)),
        ("saved_cursor", bytes(saved_cursor), bytes(&b.saved_cursor)),
        ("columns", bytes(columns), bytes(&b.columns)),
        ("lines", bytes(lines), bytes(&b.lines)),
        (
            "display_offset",
            bytes(display_offset),
            bytes(&b.display_offset),
        ),
        (
            "max_scroll_limit",
            bytes(max_scroll_limit),
            bytes(&b.max_scroll_limit),
        ),
        ("raw.zero", bytes(zero), bytes(&b.raw.zero)),
        (
            "raw.visible_lines",
            bytes(visible_lines),
            bytes(&b.raw.visible_lines),
        ),
        ("raw.len", bytes(len), bytes(&b.raw.len)),
        (
            "raw.inner.len()",
            bytes(&inner.len()),
            bytes(&b.raw.inner.len()),
        ),
    ];
    if let Some((field, l, r)) = fields.into_iter().find(|(_, l, r)| l != r) {
        return Some(format!("{name}.{field}: {l:?} vs {r:?}"));
    }
    for (index, (row, other)) in inner.iter().zip(&b.raw.inner).enumerate() {
        let MirrorRow { inner: cells, occ } = row;
        if occ != &other.occ {
            return Some(format!(
                "{name}.raw.inner[{index}].occ: {occ} vs {}",
                other.occ
            ));
        }
        for (column, (cell, other)) in cells.iter().zip(&other.inner).enumerate() {
            if bytes(cell) != bytes(other) {
                return Some(format!(
                    "{name}.raw.inner[{index}][{column}]: {cell:?} vs {other:?}"
                ));
            }
        }
    }
    None
}

fn parser_difference(a: &MirrorProcessor, b: &MirrorProcessor) -> Option<String> {
    let MirrorProcessor {
        preceding_char,
        sync_timeout,
        sync_buffer,
        parser,
    } = a;
    let MirrorParser {
        state,
        intermediates,
        intermediate_idx,
        subparams,
        params,
        current_subparams,
        params_len,
        param,
        osc_raw,
        osc_params,
        osc_num_params,
        ignoring,
        partial_utf8,
        partial_utf8_len,
    } = parser;
    let p = &b.parser;
    let fields = [
        (
            "preceding_char",
            bytes(preceding_char),
            bytes(&b.preceding_char),
        ),
        ("sync_timeout", bytes(sync_timeout), bytes(&b.sync_timeout)),
        ("sync_buffer", bytes(sync_buffer), bytes(&b.sync_buffer)),
        ("parser.state", bytes(state), bytes(&p.state)),
        (
            "parser.intermediates",
            bytes(intermediates),
            bytes(&p.intermediates),
        ),
        (
            "parser.intermediate_idx",
            bytes(intermediate_idx),
            bytes(&p.intermediate_idx),
        ),
        ("parser.subparams", bytes(subparams), bytes(&p.subparams)),
        ("parser.params", bytes(params), bytes(&p.params)),
        (
            "parser.current_subparams",
            bytes(current_subparams),
            bytes(&p.current_subparams),
        ),
        ("parser.params_len", bytes(params_len), bytes(&p.params_len)),
        ("parser.param", bytes(param), bytes(&p.param)),
        ("parser.osc_raw", bytes(osc_raw), bytes(&p.osc_raw)),
        ("parser.osc_params", bytes(osc_params), bytes(&p.osc_params)),
        (
            "parser.osc_num_params",
            bytes(osc_num_params),
            bytes(&p.osc_num_params),
        ),
        ("parser.ignoring", bytes(ignoring), bytes(&p.ignoring)),
        (
            "parser.partial_utf8",
            bytes(partial_utf8),
            bytes(&p.partial_utf8),
        ),
        (
            "parser.partial_utf8_len",
            bytes(partial_utf8_len),
            bytes(&p.partial_utf8_len),
        ),
    ];
    fields
        .into_iter()
        .find(|(_, l, r)| l != r)
        .map(|(name, l, r)| format!("processor.{name}: {l:?} vs {r:?}"))
}

fn bytes<T: serde::Serialize>(value: &T) -> Vec<u8> {
    postcard::to_stdvec(value).unwrap()
}

/// Complete state and title of both terminals are equal.
pub fn compare(stage: &str, a: &Terminal, b: &Terminal) -> Result<(), String> {
    if a.title() != b.title() {
        return Err(format!("{stage}: title {:?} vs {:?}", a.title(), b.title()));
    }
    if state(a) == state(b) {
        return Ok(());
    }
    Err(format!("{stage}: state differs at {}", difference(a, b)))
}

pub fn restored(terminal: &Terminal) -> Terminal {
    Terminal::restore(&terminal.snapshot(), terminal.mode()).unwrap()
}

/// One byte stream with the terminal size it is parsed at.
pub struct Entry {
    pub name: String,
    pub cols: u16,
    pub rows: u16,
    pub bytes: Vec<u8>,
}

impl Entry {
    pub fn terminal(&self) -> Terminal {
        Terminal::new(Mode::Authoritative, self.cols, self.rows).unwrap()
    }
}

/// Files of a corpus directory, sorted by name; the size comes from a `name@<cols>x<rows>.bin`
/// suffix, 80x24 otherwise.
pub fn load(dir: &Path) -> Vec<Entry> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = read
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let (cols, rows) = size_from_name(&name).unwrap_or((80, 24));
            Entry {
                name,
                cols,
                rows,
                bytes: std::fs::read(&path).unwrap(),
            }
        })
        .collect()
}

fn size_from_name(name: &str) -> Option<(u16, u16)> {
    let tail = &name[name.rfind('@')? + 1..];
    let (cols, rows) = tail.split('.').next()?.split_once('x')?;
    Some((cols.parse().ok()?, rows.parse().ok()?))
}

/// Cut positions: every position for inputs up to `exhaustive` bytes, otherwise evenly spaced
/// positions plus positions inside escape sequences, OSC strings, synchronized updates and
/// UTF-8 characters.
pub fn cut_points(bytes: &[u8], exhaustive: usize) -> Vec<usize> {
    let len = bytes.len();
    if len < 2 {
        return Vec::new();
    }
    if len <= exhaustive {
        return (1..len).collect();
    }
    let mut cuts: Vec<usize> = (1..=8).map(|i| i * len / 9).collect();
    let pick = |positions: &[usize], count: usize| -> Vec<usize> {
        if positions.is_empty() {
            return Vec::new();
        }
        (0..count)
            .map(|i| positions[i * positions.len() / count])
            .collect()
    };
    let escapes: Vec<usize> = (0..len).filter(|&i| bytes[i] == 0x1b).collect();
    for esc in pick(&escapes, 6) {
        cuts.extend([esc + 1, esc + 2, esc + 4]);
    }
    let osc: Vec<usize> = escapes
        .iter()
        .copied()
        .filter(|&i| bytes.get(i + 1) == Some(&b']'))
        .collect();
    for start in pick(&osc, 3) {
        cuts.push(start + 4);
    }
    let sync: Vec<usize> = (0..len.saturating_sub(8))
        .filter(|&i| &bytes[i..i + 8] == b"\x1b[?2026h")
        .collect();
    for start in pick(&sync, 2) {
        cuts.extend([start + 5, start + 8, start + 12]);
    }
    let continuation: Vec<usize> = (1..len).filter(|&i| bytes[i] & 0xc0 == 0x80).collect();
    cuts.extend(pick(&continuation, 4));
    cuts.retain(|&cut| cut > 0 && cut < len);
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

/// At most `count` of `cuts`, evenly spread.
pub fn sample(cuts: &[usize], count: usize) -> Vec<usize> {
    if cuts.len() <= count {
        return cuts.to_vec();
    }
    (0..count).map(|i| cuts[i * cuts.len() / count]).collect()
}

/// A terminal that parsed the whole stream in one record, with its answers.
pub struct Reference {
    pub state: Vec<u8>,
    pub title: Option<String>,
    pub replies: Vec<u8>,
}

pub fn reference(entry: &Entry) -> Reference {
    let mut terminal = entry.terminal();
    let replies = terminal.advance(&entry.bytes);
    Reference {
        state: state(&terminal),
        title: terminal.title().map(str::to_owned),
        replies,
    }
}

/// Terminal A parses the PTY bytes before `cut` (through the chunker, as the daemon does), is
/// snapshotted and restored as B, and both parse the rest. Their complete states, titles and
/// answers must be equal after the restore, after an optional resize and at the end; with a
/// reference, A must also equal a terminal that parsed everything in one record.
pub fn roundtrip(
    entry: &Entry,
    cut: usize,
    resize: Option<(u16, u16)>,
    reference: Option<&Reference>,
) -> Result<(), String> {
    let (head, tail) = entry.bytes.split_at(cut);
    let mut chunker = OutputChunker::new();
    let mut a = entry.terminal();
    let mut replies = chunker
        .push(head)
        .map(|record| a.advance(&record))
        .unwrap_or_default();
    let snapshot = a.snapshot();
    let mut b =
        Terminal::restore(&snapshot, Mode::Authoritative).map_err(|e| format!("restore: {e}"))?;
    compare("right after restore", &a, &b)?;
    if let Some((cols, rows)) = resize {
        a.resize(cols, rows).unwrap();
        b.resize(cols, rows).unwrap();
        compare("after resize", &a, &b)?;
    }
    for record in chunker.push(tail).into_iter().chain(chunker.flush()) {
        let (ra, rb) = (a.advance(&record), b.advance(&record));
        if ra != rb {
            return Err(format!("answers after the cut differ: {ra:?} vs {rb:?}"));
        }
        replies.extend(ra);
    }
    compare("after continuing", &a, &b)?;
    if let Some(reference) = reference {
        if state(&a) != reference.state {
            return Err("two records vs one record: state differs".into());
        }
        if a.title() != reference.title.as_deref() {
            return Err("two records vs one record: title differs".into());
        }
        if replies != reference.replies {
            return Err(format!(
                "two records vs one record: answers {replies:?} vs {:?}",
                reference.replies
            ));
        }
    }
    Ok(())
}
