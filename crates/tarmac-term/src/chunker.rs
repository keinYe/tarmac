/// Cuts PTY reads into output records that end on a complete UTF-8 character (spec section 2.5).
///
/// vte 0.15.0 mis-parses a character split across two `advance` calls (vendor/README.md), so the
/// result would depend on how reads happen to be cut. A record never ends inside a character, so
/// the parser never holds a partial character between records and every split of the same byte
/// stream parses alike. Escape sequences may span records: the parser state is in the snapshot.
///
/// Bytes are never changed. Like the old framer, a byte that is not a continuation byte cancels
/// an unfinished character, and invalid bytes pass through as they are; at most 3 bytes wait.
#[derive(Debug, Default)]
pub struct OutputChunker {
    pending: Vec<u8>,
}

impl OutputChunker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the next record, or `None` while only an unfinished character is available.
    pub fn push(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(data);
        self.pending = bytes.split_off(complete_len(&bytes));
        (!bytes.is_empty()).then_some(bytes)
    }

    /// Bytes of an unfinished character waiting for the next read.
    pub fn pending(&self) -> &[u8] {
        &self.pending
    }

    /// Release the waiting bytes as they are, e.g. when the PTY closes.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        let bytes = std::mem::take(&mut self.pending);
        (!bytes.is_empty()).then_some(bytes)
    }
}

/// Length of the prefix that ends on a character boundary: only the last lead byte can start an
/// unfinished character, and only if fewer continuation bytes than it needs follow it.
fn complete_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(4) {
        let byte = bytes[len - back];
        if byte & 0xc0 == 0x80 {
            continue;
        }
        let needed = match byte {
            0xc2..=0xdf => 1,
            0xe0..=0xef => 2,
            0xf0..=0xf4 => 3,
            _ => 0,
        };
        return if back - 1 < needed { len - back } else { len };
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytewise(stream: &[u8]) -> (Vec<Vec<u8>>, OutputChunker) {
        let mut chunker = OutputChunker::new();
        let records = stream
            .iter()
            .filter_map(|&byte| chunker.push(&[byte]))
            .collect();
        (records, chunker)
    }

    // framer.test.ts: holds UTF-8 and control sequences across reconnect boundaries without
    // changing bytes.
    #[test]
    fn bytewise_records_concatenate_to_the_input_and_end_on_characters() {
        let stream = "中文\x1b[31mred\x1b[0m\x1b]0;title\x07\x1bP$qm\x1b\\end é😀".as_bytes();
        let (records, chunker) = bytewise(stream);
        assert_eq!(records.concat(), stream);
        assert!(chunker.pending().is_empty());
        for record in &records {
            assert!(std::str::from_utf8(record).is_ok(), "{record:?}");
        }
    }

    // framer.test.ts: oversized incomplete sequences fail visibly. Only characters wait now, so
    // an unterminated 1 MiB OSC string passes through at once.
    #[test]
    fn unterminated_escape_sequences_are_not_held() {
        let mut chunker = OutputChunker::new();
        let osc = format!("\x1b]0;{}", "x".repeat(1 << 20));
        assert_eq!(chunker.push(osc.as_bytes()).unwrap(), osc.as_bytes());
        assert_eq!(chunker.push(b"abc\x1b[31").unwrap(), b"abc\x1b[31");
        assert!(chunker.pending().is_empty());
    }

    // framer.test.ts: UTF-8 C1 introducers remain pending until their complete terminator. The
    // two-byte encoding of U+009B itself still waits for its second byte.
    #[test]
    fn utf8_encoded_c1_controls_wait_for_their_second_byte() {
        let mut chunker = OutputChunker::new();
        assert_eq!(chunker.push(b"\xc2"), None);
        assert_eq!(chunker.pending(), b"\xc2");
        assert_eq!(chunker.push(b"\x9b31").unwrap(), b"\xc2\x9b31");
    }

    #[test]
    fn every_split_of_multibyte_characters_waits_for_the_rest() {
        for text in ["é", "中", "😀"] {
            let bytes = text.as_bytes();
            for cut in 1..bytes.len() {
                let mut chunker = OutputChunker::new();
                assert_eq!(chunker.push(&bytes[..cut]), None, "{text} at {cut}");
                assert_eq!(chunker.push(&bytes[cut..]).unwrap(), bytes);
            }
        }
        let mut chunker = OutputChunker::new();
        assert_eq!(chunker.push("a中".as_bytes()[..2].as_ref()).unwrap(), b"a");
        assert_eq!(chunker.pending(), &"中".as_bytes()[..1]);
    }

    // framer.test.ts: C0 inside strings is retained and invalid UTF-8 never becomes a C1 control.
    #[test]
    fn invalid_sequences_pass_through_unchanged() {
        let mut chunker = OutputChunker::new();
        // Overlong U+009B: three bytes the lead byte asked for, released together.
        assert_eq!(
            chunker.push(&[0xe0, 0x82, 0x9b]).unwrap(),
            [0xe0, 0x82, 0x9b]
        );
        // A non-continuation byte cancels the unfinished character; both are released.
        assert_eq!(chunker.push(&[0xe4]), None);
        assert_eq!(chunker.push(b"A").unwrap(), [0xe4, b'A']);
        // A new lead byte cancels the previous one and waits itself.
        assert_eq!(chunker.push(&[0xe4, 0xb8, 0xc3]).unwrap(), [0xe4, 0xb8]);
        assert_eq!(chunker.pending(), [0xc3]);
        // Stray continuation bytes and bytes that never start a character are not held.
        assert_eq!(
            chunker.push(&[0xa9, 0x80, 0x80]).unwrap(),
            [0xc3, 0xa9, 0x80, 0x80]
        );
        for byte in [0x80, 0xbf, 0xc0, 0xc1, 0xf5, 0xff] {
            assert_eq!(chunker.push(&[byte]).unwrap(), [byte]);
        }
        assert_eq!(chunker.push(&[0xf0, 0x9f]), None);
        assert_eq!(chunker.flush().unwrap(), [0xf0, 0x9f]);
        assert_eq!(chunker.flush(), None);
    }
}
