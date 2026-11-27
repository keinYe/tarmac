//! Pure helpers for `remote-text` and `remote-key` (ported from `packages/daemon/src/remote.ts`).

use tarmac_proto::RemoteKey;

const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";

/// Wraps `text` with bracketed-paste markers when DECSET 2004 is enabled, stripping any embedded
/// end marker so pasted text cannot close the bracketed paste prematurely.
pub fn paste_bytes(text: &str, bracketed: bool) -> String {
    if bracketed {
        format!("{PASTE_START}{}{PASTE_END}", text.replace(PASTE_END, ""))
    } else {
        text.to_owned()
    }
}

/// Encodes `remote-key` presses, honoring DECCKM application cursor mode for `Up` and `Down`.
pub fn key_bytes(keys: &[RemoteKey], application_cursor: bool) -> String {
    let mut out = String::new();
    for key in keys {
        match key {
            RemoteKey::Enter => out.push('\r'),
            RemoteKey::Escape => out.push('\x1b'),
            RemoteKey::Up => out.push_str(if application_cursor {
                "\x1bOA"
            } else {
                "\x1b[A"
            }),
            RemoteKey::Down => out.push_str(if application_cursor {
                "\x1bOB"
            } else {
                "\x1b[B"
            }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // remote.test.ts: bracketed paste wraps text and removes an embedded end marker; plain mode writes it as is.
    #[test]
    fn bracketed_paste_wraps_and_strips_end_marker() {
        assert_eq!(
            paste_bytes("hi\x1b[201~there", true),
            "\x1b[200~hithere\x1b[201~"
        );
        assert_eq!(paste_bytes("多行\n文本", false), "多行\n文本");
    }

    // remote.test.ts: cursor keys follow DECCKM; Enter is CR and Escape is ESC.
    #[test]
    fn cursor_keys_follow_decckm() {
        assert_eq!(
            key_bytes(&[RemoteKey::Up, RemoteKey::Down, RemoteKey::Enter], false),
            "\x1b[A\x1b[B\r"
        );
        assert_eq!(
            key_bytes(&[RemoteKey::Up, RemoteKey::Down, RemoteKey::Escape], true),
            "\x1bOA\x1bOB\x1b"
        );
    }
}
