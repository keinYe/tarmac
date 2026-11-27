//! Snapshot round trips over byte corpora: tests/corpus/synthetic (generated sequences that put
//! every state field into a non-default value), tests/corpus/repo (byte streams of the old
//! TypeScript tests) and, on request, alacritty's reference recordings.

use std::path::Path;
use std::time::Instant;

use super::support::{
    Entry, corpus_dir, cut_points, load, normalized, reference, roundtrip, sample,
};
use crate::snapshot::{self, Mirror};
use crate::{Mode, OutputChunker, Terminal};

/// Inputs up to this size are cut at every byte in the full runs.
const EXHAUSTIVE: usize = 4096;

struct Summary {
    entries: usize,
    roundtrips: usize,
}

/// Round trip every entry at `cuts(entry)`, each compared with a one-record reference.
fn check(label: &str, entries: &[Entry], cuts: impl Fn(&Entry) -> Vec<usize>) -> Summary {
    let mut failures = Vec::new();
    let mut summary = Summary {
        entries: entries.len(),
        roundtrips: 0,
    };
    let start = Instant::now();
    for entry in entries {
        let reference = reference(entry);
        for cut in cuts(entry) {
            summary.roundtrips += 1;
            if let Err(error) = roundtrip(entry, cut, None, Some(&reference)) {
                failures.push(format!(
                    "{label}/{} cut {cut}/{}: {error}",
                    entry.name,
                    entry.bytes.len()
                ));
            }
        }
    }
    println!(
        "{label}: {} entries, {} round trips, {} failures in {:.1?}",
        summary.entries,
        summary.roundtrips,
        failures.len(),
        start.elapsed()
    );
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    summary
}

fn corpus() -> Vec<Entry> {
    let mut entries = load(&corpus_dir("synthetic"));
    entries.extend(load(&corpus_dir("repo")));
    assert_eq!(entries.len(), 39, "tests/corpus is incomplete");
    entries
}

/// Default runs: a few cuts per entry, enough for a debug build.
fn sampled(entry: &Entry) -> Vec<usize> {
    let count = if entry.bytes.len() > 16 * 1024 { 1 } else { 4 };
    sample(&cut_points(&entry.bytes, 64), count)
}

#[test]
fn synthetic_corpus_roundtrips_at_sampled_cuts() {
    check("synthetic", &load(&corpus_dir("synthetic")), sampled);
}

#[test]
fn repo_corpus_roundtrips_at_sampled_cuts() {
    check("repo", &load(&corpus_dir("repo")), sampled);
}

/// `cargo test --release -p tarmac-term -- --ignored`: every cut of the G1 corpus run.
#[test]
#[ignore = "full corpus, run in release"]
fn corpus_roundtrips_at_every_cut() {
    let summary = check("corpus-full", &corpus(), |entry| {
        cut_points(&entry.bytes, EXHAUSTIVE)
    });
    assert!(summary.roundtrips > 8000);
}

/// After restoring, both terminals are resized (grow, fewer columns, fewer rows) before they
/// continue: resizing depends on cursor, saved cursor, both grids, tabs and history.
#[test]
#[ignore = "full corpus, run in release"]
fn corpus_roundtrips_with_resize_after_restore() {
    let mut failures = Vec::new();
    let mut checked = 0;
    for entry in corpus() {
        let cuts = cut_points(&entry.bytes, 0);
        let sizes = [
            (entry.cols + 7, entry.rows + 5),
            ((entry.cols / 2).max(2), entry.rows),
            (entry.cols, (entry.rows / 2).max(1)),
        ];
        for cut in sample(&cuts, 5) {
            for size in sizes {
                checked += 1;
                if let Err(error) = roundtrip(&entry, cut, Some(size), None) {
                    failures.push(format!("{} cut {cut} resize {size:?}: {error}", entry.name));
                }
            }
        }
    }
    println!("resize: {checked} round trips, {} failures", failures.len());
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn json_number(json: &str, key: &str) -> Option<u16> {
    let start = json.find(&format!("\"{key}\":"))? + key.len() + 3;
    json[start..]
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// The recordings alacritty ships for its reference tests (vim, tmux, htop, zsh, vttest...),
/// read from `TARMAC_TERM_REF_CORPUS` (the `tests/ref` directory of the alacritty_terminal
/// 0.26.0 sources); they are not part of this repository.
#[test]
#[ignore = "needs TARMAC_TERM_REF_CORPUS, run in release"]
fn alacritty_reference_recordings_roundtrip() {
    let Some(dir) = std::env::var_os("TARMAC_TERM_REF_CORPUS") else {
        println!("TARMAC_TERM_REF_CORPUS is not set; skipped");
        return;
    };
    let mut paths: Vec<_> = std::fs::read_dir(Path::new(&dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    let entries: Vec<Entry> = paths
        .iter()
        .filter(|path| path.join("alacritty.recording").is_file())
        .map(|path| {
            let size = std::fs::read_to_string(path.join("size.json")).unwrap();
            Entry {
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                cols: json_number(&size, "columns").unwrap(),
                rows: json_number(&size, "screen_lines").unwrap(),
                bytes: std::fs::read(path.join("alacritty.recording")).unwrap(),
            }
        })
        .collect();
    // The upstream directory holds 45; a directory with a subset reruns just those.
    assert!(!entries.is_empty(), "no recordings in {dir:?}");
    check("alacritty-ref", &entries, |entry| {
        cut_points(&entry.bytes, EXHAUSTIVE)
    });
}

/// The mirror used to check snapshots matches the vendored layout byte for byte, and the owned
/// state re-encodes to the same bytes (a decoded snapshot can be forwarded as it is).
#[test]
fn mirror_and_owned_state_re_encode_identically() {
    for entry in corpus() {
        let mut terminal = entry.terminal();
        terminal.advance(&entry.bytes[..entry.bytes.len() * 2 / 3]);
        let raw = snapshot::raw_of(&terminal.snapshot());
        println!(
            "{}: snapshot {} bytes, {} decompressed",
            entry.name,
            terminal.snapshot().len(),
            raw.len()
        );
        let (_, state) = postcard::take_from_bytes::<u32>(&raw).unwrap();
        let mirror: Mirror = postcard::from_bytes(state).unwrap();
        assert_eq!(
            postcard::to_stdvec(&mirror).unwrap(),
            state,
            "mirror of {}",
            entry.name
        );
        let (term, parser) = snapshot::decode(&terminal.snapshot()).unwrap();
        let owned = postcard::to_stdvec(&(term, parser)).unwrap();
        // The sync deadline is re-encoded as a slightly smaller remaining time.
        if terminal.sync_deadline().is_none() {
            assert_eq!(owned, state, "owned state of {}", entry.name);
        }
    }
}

/// Negative control: restoring `Term` alone with a fresh parser is not enough. Cuts inside
/// escape sequences, synchronized updates and before REP diverge.
#[test]
fn term_without_parser_state_diverges() {
    let mut diverged = Vec::new();
    let expected = ["sync-update", "rep", "sgr"];
    let entries = load(&corpus_dir("synthetic")).into_iter();
    for entry in entries.filter(|e| expected.iter().any(|name| e.name.starts_with(name))) {
        for cut in sample(&cut_points(&entry.bytes, 1024), 60) {
            let mut a = entry.terminal();
            a.advance(&entry.bytes[..cut]);
            let (term, _) = snapshot::decode(&a.snapshot()).unwrap();
            let events = crate::Listener::default();
            let term = alacritty_terminal::Term::from_state(
                term,
                crate::terminal::config(),
                events.clone(),
            );
            let mut b = Terminal::from_parts(Mode::Authoritative, term, Default::default(), events);
            a.advance(&entry.bytes[cut..]);
            b.advance(&entry.bytes[cut..]);
            let (term_a, term_b) = (snapshot_term(&a), snapshot_term(&b));
            if term_a != term_b {
                diverged.push(entry.name.clone());
            }
        }
    }
    let count = |prefix: &str| {
        diverged
            .iter()
            .filter(|name| name.starts_with(prefix))
            .count()
    };
    println!(
        "term-only restore: {} cuts diverge (sync-update {}, rep {}, sgr {})",
        diverged.len(),
        count("sync-update"),
        count("rep"),
        count("sgr")
    );
    assert!(count("sync-update") > 0 && count("rep") > 0 && count("sgr") > 0);
}

/// Only the terminal part matters for the control; the parsers legitimately differ.
fn snapshot_term(terminal: &Terminal) -> Vec<u8> {
    postcard::to_stdvec(&normalized(terminal).term).unwrap()
}

/// The comparisons only mean something if the corpus puts every field into a non-default state
/// at some cut. The kitty keyboard stacks stay empty: the protocol is disabled.
#[test]
fn corpus_exercises_every_state_field() {
    type Field = (&'static str, fn(&Mirror) -> Vec<u8>);
    fn enc<T: serde::Serialize>(value: &T) -> Vec<u8> {
        postcard::to_stdvec(value).unwrap()
    }
    let fields: [Field; 24] = [
        ("grid.cursor.point", |m| enc(&m.term.grid.cursor.point)),
        ("grid.cursor.template", |m| {
            enc(&m.term.grid.cursor.template)
        }),
        ("grid.cursor.charsets", |m| {
            enc(&m.term.grid.cursor.charsets)
        }),
        ("grid.cursor.input_needs_wrap", |m| {
            enc(&m.term.grid.cursor.input_needs_wrap)
        }),
        ("grid.saved_cursor", |m| enc(&m.term.grid.saved_cursor)),
        ("grid.raw", |m| enc(&m.term.grid.raw)),
        ("inactive_grid.raw", |m| enc(&m.term.inactive_grid.raw)),
        ("inactive_grid.cursor", |m| {
            enc(&m.term.inactive_grid.cursor)
        }),
        ("inactive_grid.saved_cursor", |m| {
            enc(&m.term.inactive_grid.saved_cursor)
        }),
        ("active_charset", |m| enc(&m.term.active_charset)),
        ("tabs", |m| enc(&m.term.tabs)),
        ("mode", |m| enc(&m.term.mode)),
        ("scroll_region", |m| enc(&m.term.scroll_region)),
        ("colors", |m| enc(&m.term.colors)),
        ("cursor_style", |m| enc(&m.term.cursor_style)),
        ("title", |m| enc(&m.term.title)),
        ("title_stack", |m| enc(&m.term.title_stack)),
        ("parser.preceding_char", |m| enc(&m.parser.preceding_char)),
        ("parser.sync_buffer", |m| enc(&m.parser.sync_buffer)),
        ("parser.sync_timeout", |m| {
            enc(&m.parser.sync_timeout.is_some())
        }),
        ("parser.state", |m| enc(&m.parser.parser.state)),
        ("parser.params", |m| {
            enc(&(m.parser.parser.params_len, m.parser.parser.params))
        }),
        ("parser.intermediates", |m| {
            enc(&m.parser.parser.intermediates)
        }),
        ("parser.osc_raw", |m| enc(&m.parser.parser.osc_raw)),
    ];
    let mirror = |terminal: &Terminal| {
        let (term, parser) = terminal.parts();
        snapshot::mirror_of(term, parser)
    };
    let mut seen = [false; 24];
    for entry in load(&corpus_dir("synthetic"))
        .into_iter()
        .filter(|e| e.bytes.len() < 4096)
    {
        let base = mirror(&entry.terminal());
        for cut in cut_points(&entry.bytes, 1024) {
            let mut terminal = entry.terminal();
            let mut chunker = OutputChunker::new();
            if let Some(record) = chunker.push(&entry.bytes[..cut]) {
                terminal.advance(&record);
            }
            let state = mirror(&terminal);
            for (index, (_, get)) in fields.iter().enumerate() {
                seen[index] |= get(&state) != get(&base);
            }
        }
    }
    let missing: Vec<_> = fields
        .iter()
        .zip(seen)
        .filter(|(_, seen)| !seen)
        .map(|((name, _), _)| *name)
        .collect();
    assert!(
        missing.is_empty(),
        "never left the default state: {missing:?}"
    );
}
