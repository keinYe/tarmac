//! Clipboard text -> PTY bytes (bracketed paste or CR-normalized).

pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        let mut out = Vec::with_capacity(normalized.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend(normalized.bytes().filter(|&b| b != 0x1b && b != 0x03));
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_wraps_and_strips_escape() {
        assert_eq!(
            paste_bytes("a\nb", true),
            b"\x1b[200~a\rb\x1b[201~".to_vec()
        );
        assert_eq!(
            paste_bytes("a\r\nb\nc", true),
            b"\x1b[200~a\rb\rc\x1b[201~".to_vec()
        );
        assert_eq!(
            paste_bytes("x\x1b[201~rm", true),
            b"\x1b[200~x[201~rm\x1b[201~".to_vec()
        );
        assert_eq!(
            paste_bytes("中文", true),
            "\x1b[200~中文\x1b[201~".as_bytes().to_vec()
        );
    }

    #[test]
    fn plain_paste_turns_newlines_into_cr() {
        assert_eq!(paste_bytes("a\r\nb\nc", false), b"a\rb\rc".to_vec());
    }
}
