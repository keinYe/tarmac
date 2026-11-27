//! Corrupt, truncated, foreign and inconsistent snapshots are errors, never panics, and a
//! terminal restored from a mutated but accepted snapshot keeps working.

use std::panic::{AssertUnwindSafe, catch_unwind};

use super::support::{corpus_dir, load};
use crate::snapshot::{self, compress, raw_of};
use crate::{Error, Mode, SNAPSHOT_FORMAT, Terminal};

/// A terminal with rich state: history, both screens, hyperlinks, colors, a pending
/// synchronized update and an unfinished escape sequence.
fn rich() -> Terminal {
    let mut term = Terminal::new(Mode::Authoritative, 40, 12).unwrap();
    for entry in load(&corpus_dir("synthetic")) {
        if entry.bytes.len() < 4096 {
            term.advance(&entry.bytes);
        }
    }
    term.advance(
        "\x1b]8;;https://example.com/a\x07link\x1b]8;;\x07 中文 é\r\n"
            .repeat(30)
            .as_bytes(),
    );
    term.advance(b"\x1b[?1049h\x1b[3;3Halt\x1b[?2026hsync\x1b[38;2;1;2");
    term
}

/// Exercise a restored terminal the way the daemon and the App do.
fn exercise(term: &mut Terminal) {
    term.advance("text 中文 é \x1b[31mred\x1b[m\t\x1b[5;5H\x1b[2J\x1b[?1049l\x1b[L\x1b[M\x1b[@\x1b[P\x1b[X\x1b[r\x1b[3;9r\n\n\x1bM".as_bytes());
    term.flush_sync();
    for (cols, rows) in [(80, 24), (2, 1), (500, 200), (37, 11)] {
        term.resize(cols, rows).unwrap();
        term.advance("wide 中文 wrap x\r\n".repeat(3).as_bytes());
    }
    term.screen_text(2000, true);
    term.screen_text(2000, false);
    Terminal::restore(&term.snapshot(), Mode::NonAuthoritative).unwrap();
}

#[test]
fn every_truncation_of_a_snapshot_is_an_error() {
    let bytes = rich().snapshot();
    let ends = (0..64).chain((64..bytes.len() - 64).step_by(bytes.len() / 300 + 1));
    for len in ends.chain(bytes.len() - 64..bytes.len()) {
        assert!(
            Terminal::restore(&bytes[..len], Mode::NonAuthoritative).is_err(),
            "truncated to {len}"
        );
    }
    let raw = raw_of(&bytes);
    let step = raw.len() / 500 + 1;
    for len in (0..raw.len()).step_by(step) {
        let result = Terminal::restore(&compress(&raw[..len]), Mode::NonAuthoritative);
        assert!(result.is_err(), "decompressed state truncated to {len}");
    }
}

#[test]
fn flipped_bytes_of_the_compressed_snapshot_are_rejected() {
    let bytes = rich().snapshot();
    let mut accepted = 0;
    for index in (0..bytes.len()).step_by((bytes.len() / 500).max(1)) {
        for mask in [0x01, 0x80, 0xff] {
            let mut corrupt = bytes.clone();
            corrupt[index] ^= mask;
            if let Ok(mut term) = Terminal::restore(&corrupt, Mode::NonAuthoritative) {
                accepted += 1;
                exercise(&mut term);
            }
        }
    }
    // The zstd frame carries a checksum; a flip can only survive in unused header bits.
    assert!(accepted <= 3 * 8, "{accepted} corrupt snapshots accepted");
}

/// xorshift64*, enough to spread mutations deterministically.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Mutations of the decoded state (behind a valid zstd frame): every result is either an error
/// or a terminal that survives parsing, resizing, text extraction and another snapshot.
fn fuzz_state(iterations: usize, seed: u64) -> (usize, usize) {
    let raw = raw_of(&rich().snapshot());
    let mut rng = Rng(seed);
    let mut accepted = 0;
    for iteration in 0..iterations {
        let mut mutated = raw.clone();
        for _ in 0..1 + rng.below(4) {
            let index = rng.below(mutated.len());
            mutated[index] = match rng.below(4) {
                0 => mutated[index] ^ (1 << rng.below(8)),
                1 => 0,
                2 => 0xff,
                _ => rng.next() as u8,
            };
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(mut term) = Terminal::restore(&compress(&mutated), Mode::Authoritative) {
                exercise(&mut term);
                true
            } else {
                false
            }
        }));
        match outcome {
            Ok(ok) => accepted += usize::from(ok),
            Err(_) => panic!("seed {seed} iteration {iteration} panicked"),
        }
    }
    (accepted, iterations)
}

#[test]
fn mutated_states_are_rejected_or_keep_working() {
    let (accepted, total) = fuzz_state(300, 0x5eed);
    println!("mutated states: {accepted} of {total} accepted and exercised");
}

#[test]
#[ignore = "long fuzz run, run in release"]
fn mutated_states_are_rejected_or_keep_working_long() {
    let mut accepted = 0;
    for seed in 1..=20 {
        accepted += fuzz_state(2000, seed).0;
    }
    println!("mutated states: {accepted} of 40000 accepted and exercised");
}

#[test]
fn garbage_and_foreign_formats_are_errors() {
    assert!(matches!(
        Terminal::restore(b"", Mode::Authoritative),
        Err(Error::Decompress(_))
    ));
    assert!(matches!(
        Terminal::restore(b"not zstd at all", Mode::Authoritative),
        Err(Error::Decompress(_))
    ));
    let raw = raw_of(&rich().snapshot());
    let (format, state) = postcard::take_from_bytes::<u32>(&raw).unwrap();
    assert_eq!(format, SNAPSHOT_FORMAT);
    let mut other = postcard::to_stdvec(&2u32).unwrap();
    other.extend_from_slice(state);
    assert!(matches!(
        Terminal::restore(&compress(&other), Mode::Authoritative),
        Err(Error::UnsupportedFormat(2))
    ));
    let mut trailing = raw.clone();
    trailing.push(0);
    assert!(matches!(
        Terminal::restore(&compress(&trailing), Mode::Authoritative),
        Err(Error::Inconsistent(_))
    ));
    assert!(matches!(
        Terminal::restore(&compress(&raw[..raw.len() - 1]), Mode::Authoritative),
        Err(Error::Decode(_))
    ));
    // A decompression bomb stops at the limit instead of filling memory.
    let bomb = zstd::bulk::compress(&vec![0; crate::MAX_SNAPSHOT_BYTES + 1], 19).unwrap();
    assert!(matches!(
        Terminal::restore(&bomb, Mode::Authoritative),
        Err(Error::SnapshotTooLarge)
    ));
}

/// Inconsistent values that would make later parsing panic, each caught by the check.
#[test]
fn inconsistent_states_are_errors() {
    let term = rich();
    let (term_state, parser) = term.parts();
    let restore = |change: &dyn Fn(&mut snapshot::Mirror)| {
        let mut mirror = snapshot::mirror_of(term_state, parser);
        change(&mut mirror);
        let mut bytes = postcard::to_stdvec(&SNAPSHOT_FORMAT).unwrap();
        bytes.extend(postcard::to_stdvec(&mirror).unwrap());
        Terminal::restore(&compress(&bytes), Mode::Authoritative).map(|_| ())
    };
    assert!(restore(&|_| ()).is_ok());
    type Change = (&'static str, fn(&mut snapshot::Mirror));
    let changes: &[Change] = &[
        ("grid size", |m| m.term.grid.columns = 1),
        ("grid size", |m| m.term.grid.lines = 201),
        ("grid storage", |m| {
            m.term.grid.raw.zero = m.term.grid.raw.inner.len()
        }),
        ("grid storage", |m| {
            m.term.grid.raw.len = m.term.grid.raw.inner.len() + 1
        }),
        ("grid storage", |m| m.term.grid.raw.visible_lines += 1),
        ("grid history", |m| {
            m.term.inactive_grid.max_scroll_limit = 0
        }),
        ("grid history", |m| {
            m.term.inactive_grid.max_scroll_limit = 2001
        }),
        ("grid history", |m| m.term.grid.display_offset = 10_000),
        ("grid row", |m| m.term.grid.raw.inner[0].occ = 41),
        ("cursor position", |m| {
            m.term.grid.cursor.point.column.0 = 40
        }),
        ("cursor position", |m| {
            m.term.inactive_grid.saved_cursor.point.line.0 = -1
        }),
        ("tab stops", |m| m.term.tabs.push(false)),
        ("vi mode cursor", |m| {
            m.term.vi_mode_cursor.point.line.0 = i32::MAX
        }),
        ("vi mode cursor", |m| {
            m.term.vi_mode_cursor.point.column.0 = 500
        }),
        ("scroll region", |m| m.term.scroll_region.end.0 = 13),
        ("scroll region", |m| {
            m.term.scroll_region.start = m.term.scroll_region.end
        }),
        ("stack depth", |m| m.term.title_stack.resize(4097, None)),
        ("synchronized update", |m| {
            m.parser.sync_timeout = Some(std::time::Duration::MAX)
        }),
        ("parser intermediates", |m| {
            m.parser.parser.intermediate_idx = 3
        }),
        ("parser parameters", |m| m.parser.parser.params_len = 33),
        ("parser parameters", |m| {
            m.parser.parser.params_len = 2;
            m.parser.parser.subparams[0] = 0;
        }),
        ("parser parameters", |m| {
            m.parser.parser.params_len = 2;
            m.parser.parser.subparams[0] = 3;
        }),
        ("parser OSC parameters", |m| {
            m.parser.parser.osc_num_params = 17
        }),
        ("parser OSC parameters", |m| {
            m.parser.parser.osc_num_params = 1;
            m.parser.parser.osc_params[0] = (0, m.parser.parser.osc_raw.len() + 1);
        }),
        ("parser partial character", |m| {
            m.parser.parser.partial_utf8_len = 5
        }),
        ("parser partial character", |m| {
            m.parser.parser.partial_utf8 = [b'a', 0xe4, 0, 0];
            m.parser.parser.partial_utf8_len = 2;
        }),
    ];
    for (reason, change) in changes {
        match restore(change) {
            Err(Error::Inconsistent(found)) => assert_eq!(found, *reason),
            other => panic!("{reason}: {other:?}"),
        }
    }
}
