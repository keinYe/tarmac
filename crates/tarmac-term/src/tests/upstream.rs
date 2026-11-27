//! The two upstream defects in vendor/README.md and how this crate avoids them.

use alacritty_terminal::index::{Column, Line};

use super::support::{compare, state};
use crate::{Mode, OutputChunker, Terminal};

fn row(terminal: &Terminal, cols: usize) -> String {
    (0..cols)
        .map(|c| terminal.term().grid()[Line(0)][Column(c)].c)
        .collect()
}

/// vte 0.15.0: a 2-byte character split across two `advance` calls swallows the next character
/// when more characters follow in the 4-byte lookahead. If the first assertion starts failing
/// after a vte upgrade, the defect was fixed upstream.
#[test]
fn vte_drops_a_character_after_a_split_two_byte_character_but_not_after_the_chunker() {
    let bytes = "é 中".as_bytes();
    let mut whole = Terminal::new(Mode::Authoritative, 20, 2).unwrap();
    whole.advance(bytes);
    assert_eq!(row(&whole, 6), "é 中   ");
    let mut raw = Terminal::new(Mode::Authoritative, 20, 2).unwrap();
    raw.advance(&bytes[..1]);
    raw.advance(&bytes[1..]);
    assert_eq!(row(&raw, 6), "é中    ", "the space after é is dropped");

    let mut chunked = Terminal::new(Mode::Authoritative, 20, 2).unwrap();
    let mut chunker = OutputChunker::new();
    for piece in [&bytes[..1], &bytes[1..]] {
        if let Some(record) = chunker.push(piece) {
            chunked.advance(&record);
        }
    }
    assert_eq!(state(&chunked), state(&whole));
}

/// The same byte stream read in arbitrary pieces and cut into records by the chunker parses
/// exactly like the stream in one piece, on two independent instances.
#[test]
fn any_read_boundaries_parse_alike_after_the_chunker() {
    let stream = "é 中 ñ😀a\u{301}b\x1b[31mé\x1b]0;tï\x07ü 中文 ß\r\n"
        .repeat(40)
        .into_bytes();
    let mut whole = Terminal::new(Mode::Authoritative, 30, 6).unwrap();
    whole.advance(&stream);
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    for _ in 0..15 {
        let mut instances = [
            Terminal::new(Mode::Authoritative, 30, 6).unwrap(),
            Terminal::new(Mode::NonAuthoritative, 30, 6).unwrap(),
        ];
        let mut chunker = OutputChunker::new();
        let mut position = 0;
        while position < stream.len() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let end = (position + 1 + (seed % 7) as usize).min(stream.len());
            if let Some(record) = chunker.push(&stream[position..end]) {
                for instance in &mut instances {
                    instance.advance(&record);
                }
            }
            position = end;
        }
        assert!(chunker.pending().is_empty());
        compare("authoritative vs whole", &instances[0], &whole).unwrap();
        compare("non-authoritative vs whole", &instances[1], &whole).unwrap();
    }
}

/// alacritty_terminal 0.26.0 `push_keyboard_mode` removes from the title stack when the
/// keyboard mode stack is full, which panics on an empty title stack. With the kitty keyboard
/// protocol disabled the sequence is ignored.
#[test]
fn kitty_keyboard_push_overflow_does_not_panic_with_the_protocol_disabled() {
    let bytes = "\x1b[>1u".repeat(4097);
    for mode in [Mode::Authoritative, Mode::NonAuthoritative] {
        let mut term = Terminal::new(mode, 20, 4).unwrap();
        assert!(term.advance(bytes.as_bytes()).is_empty());
        assert!(
            term.advance(b"\x1b[?u").is_empty(),
            "no kitty keyboard report either"
        );
        let mirror = Terminal::restore(&term.snapshot(), mode).unwrap();
        compare("after the pushes", &term, &mirror).unwrap();
    }
}
