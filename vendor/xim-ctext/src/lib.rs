//! Currently only support utf8 mode

#![no_std]

extern crate alloc;

#[cfg(feature = "std")]
extern crate std;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

#[cfg(feature = "std")]
use std::io::{self, Write};

const UTF8_START: &[u8] = &[0x1B, 0x25, 0x47];
const UTF8_END: &[u8] = &[0x1B, 0x25, 0x40];

/// Wrapper for reduce allocation
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct CText<'s> {
    utf8: &'s str,
}

impl<'s> fmt::Debug for CText<'s> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.utf8)
    }
}

impl<'s> fmt::Display for CText<'s> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.utf8)
    }
}

impl<'s> CText<'s> {
    pub const fn new(utf8: &'s str) -> Self {
        Self { utf8 }
    }

    pub const fn len(self) -> usize {
        self.utf8.len() + UTF8_START.len() + UTF8_END.len()
    }

    #[cfg(feature = "std")]
    pub fn write(self, mut out: impl Write) -> io::Result<usize> {
        let mut writed = 0;
        writed += out.write(UTF8_START)?;
        writed += out.write(self.utf8.as_bytes())?;
        writed += out.write(UTF8_END)?;
        Ok(writed)
    }
}

/// Encoding utf8 to COMPOUND_TEXT with utf8 escape
pub fn utf8_to_compound_text(text: &str) -> Vec<u8> {
    let mut ret = Vec::with_capacity(text.len() + 6);
    ret.extend_from_slice(UTF8_START);
    ret.extend_from_slice(text.as_bytes());
    ret.extend_from_slice(UTF8_END);
    ret
}

#[derive(Debug, Clone)]
pub enum DecodeError {
    InvalidEncoding,
    UnsupportedEncoding,
    Utf8Error(alloc::string::FromUtf8Error),
}

impl From<alloc::string::FromUtf8Error> for DecodeError {
    fn from(err: alloc::string::FromUtf8Error) -> Self {
        DecodeError::Utf8Error(err)
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEncoding => write!(f, "Invalid compound text"),
            Self::UnsupportedEncoding => write!(f, "This encoding is not supported yet"),
            Self::Utf8Error(e) => write!(f, "Not a valid utf8 {}", e),
        }
    }
}

/// Character set designated to GL (0x21..=0x7E) or GR (0xA0..=0xFF).
#[derive(Clone, Copy)]
enum Charset {
    /// ASCII in GL, ISO 8859-1 right half in GR: the byte is the code point.
    Latin1,
    /// 94^2 set, decoded through its EUC form (both bytes | 0x80).
    Double(&'static encoding_rs::Encoding),
}

fn double_byte_set(final_byte: u8) -> Result<Charset, DecodeError> {
    match final_byte {
        b'A' => Ok(Charset::Double(encoding_rs::GBK)), // GB2312
        b'B' => Ok(Charset::Double(encoding_rs::EUC_JP)), // JIS X 0208
        b'C' => Ok(Charset::Double(encoding_rs::EUC_KR)), // KS C 5601
        _ => Err(DecodeError::UnsupportedEncoding),
    }
}

/// Decode one character of `set` at `bytes[i]`; returns the bytes consumed.
fn decode_char(
    set: Charset,
    bytes: &[u8],
    i: usize,
    out: &mut String,
) -> Result<usize, DecodeError> {
    match set {
        Charset::Latin1 => {
            out.push(char::from(bytes[i]));
            Ok(1)
        }
        Charset::Double(encoding) => {
            let pair = bytes.get(i..i + 2).ok_or(DecodeError::InvalidEncoding)?;
            let euc = [pair[0] | 0x80, pair[1] | 0x80];
            let (text, _) = encoding.decode_without_bom_handling(&euc);
            out.push_str(&text);
            Ok(2)
        }
    }
}

/// Decode COMPOUND_TEXT as produced by Xlib (`Xutf8TextListToTextProperty`
/// with `XCompoundTextStyle`): ASCII / ISO 8859-1 by default, switching
/// between GB2312, JIS X 0208, KS C 5601 and UTF-8 segments mid-string.
pub fn compound_text_to_utf8(bytes: &[u8]) -> Result<String, DecodeError> {
    let mut out = String::with_capacity(bytes.len());
    let mut gl = Charset::Latin1;
    let mut gr = Charset::Latin1;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            0x1B => match &bytes[i + 1..] {
                // UTF-8 segment: ESC % G ... ESC % @ (terminator optional at end)
                [b'%', b'G', segment @ ..] => {
                    let len = segment
                        .windows(UTF8_END.len())
                        .position(|w| w == UTF8_END)
                        .unwrap_or(segment.len());
                    out.push_str(&String::from_utf8(segment[..len].to_vec())?);
                    i += 3 + len + if len < segment.len() { UTF8_END.len() } else { 0 };
                }
                [b'(', b'B', ..] => {
                    gl = Charset::Latin1;
                    i += 3;
                }
                [b'-', b'A', ..] => {
                    gr = Charset::Latin1;
                    i += 3;
                }
                [b'$', b'(', f, ..] => {
                    gl = double_byte_set(*f)?;
                    i += 4;
                }
                [b'$', b')', f, ..] => {
                    gr = double_byte_set(*f)?;
                    i += 4;
                }
                [b'(' | b')' | b'-' | b'$' | b'%', ..] => {
                    return Err(DecodeError::UnsupportedEncoding)
                }
                _ => return Err(DecodeError::InvalidEncoding),
            },
            // Directionality (CSI 1 ] / CSI 2 ] / CSI ]): no effect on the text.
            0x9B => {
                i += bytes[i..]
                    .iter()
                    .position(|&b| b == b']')
                    .map_or(bytes.len() - i, |p| p + 1);
            }
            0x21..=0x7E => i += decode_char(gl, bytes, i, &mut out)?,
            0xA0..=0xFF => i += decode_char(gr, bytes, i, &mut out)?,
            0x80..=0x9F => return Err(DecodeError::InvalidEncoding),
            // SPACE and control characters (HT, NL) are never remapped.
            b => {
                out.push(char::from(b));
                i += 1;
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn korean() {
        const UTF8: &str = "가나다";
        const COMP: &[u8] = &[
            27, 37, 71, 234, 176, 128, 235, 130, 152, 235, 139, 164, 27, 37, 64,
        ];
        assert_eq!(crate::utf8_to_compound_text(UTF8), COMP);
        assert_eq!(crate::compound_text_to_utf8(COMP).unwrap(), UTF8);
    }

    #[test]
    fn iso_2011_jp() {
        const UTF8: &str = "東京";
        const COMP: &[u8] = &[27, 36, 40, 66, 69, 108, 53, 126];
        assert_eq!(crate::compound_text_to_utf8(COMP).unwrap(), UTF8);
    }

    /// Bytes produced by libX11 `Xutf8TextListToTextProperty(XCompoundTextStyle)`
    /// under zh_CN.UTF-8, the conversion ibus-x11 applies to XIM strings.
    #[test]
    fn xlib_zh_cn_vectors() {
        const CASES: &[(&str, &[u8])] = &[
            ("中文", b"\x1b$(AVPND"),
            ("ni'hao", b"ni'hao"),
            ("你好abc", b"\x1b$(ADc:C\x1b(Babc"),
            ("ni hao 你好", b"ni hao \x1b$(ADc:C"),
            ("，。！", b"\x1b$(A#,!##!"),
            ("東京", b"\x1b%G\xe6\x9d\xb1\x1b%@\x1b$(A>)"),
            ("한국어", b"\x1b%G\xed\x95\x9c\xea\xb5\xad\xec\x96\xb4\x1b%@"),
            ("café", b"caf\xe9"),
            ("€", b"\x1b%G\xe2\x82\xac\x1b%@"),
            ("😀", b"\x1b%G\xf0\x9f\x98\x80\x1b%@"),
            ("a\tb", b"a\tb"),
        ];
        for (utf8, comp) in CASES {
            assert_eq!(crate::compound_text_to_utf8(comp).unwrap(), *utf8);
        }
    }

    #[test]
    fn gr_designation_and_directionality() {
        // GB2312 designated to GR: bytes already carry the high bit.
        assert_eq!(
            crate::compound_text_to_utf8(b"\x1b$)A\xd6\xd0\xce\xc4").unwrap(),
            "中文"
        );
        // KS C 5601 in GL.
        assert_eq!(crate::compound_text_to_utf8(b"\x1b$(C0!").unwrap(), "가");
        assert_eq!(crate::compound_text_to_utf8(b"\x9b1]ab\x9b]").unwrap(), "ab");
        assert_eq!(crate::compound_text_to_utf8(b"").unwrap(), "");
    }

    #[test]
    fn malformed_input_is_an_error_not_a_panic() {
        use crate::DecodeError;
        // Old decoder: `left.len() - 3` underflowed and panicked.
        assert_eq!(crate::compound_text_to_utf8(b"\x1b%Gab").unwrap(), "ab");
        assert!(matches!(
            crate::compound_text_to_utf8(b"\x1b$(AV"),
            Err(DecodeError::InvalidEncoding)
        ));
        assert!(matches!(
            crate::compound_text_to_utf8(b"\x1b$(Gab"),
            Err(DecodeError::UnsupportedEncoding)
        ));
        assert!(matches!(
            crate::compound_text_to_utf8(b"\x1b"),
            Err(DecodeError::InvalidEncoding)
        ));
        assert!(matches!(
            crate::compound_text_to_utf8(b"\x1b%G\xff\x1b%@"),
            Err(DecodeError::Utf8Error(_))
        ));
    }
}
