//! Pure helpers of the previews (docs/app-rust-spec.md section 15.3): image formats, where a
//! Markdown image or link points, and the placeholders that keep network images from loading
//! until the user asks for them.

use gpui::ImageFormat;

/// Link target of a blocked network image's placeholder; a click on it loads the image.
pub const LOAD_IMAGE_SCHEME: &str = "tarmac-load-image:";

/// The image format shown for a file name, or `None` when it is not a previewed image.
pub fn image_format(path: &str) -> Option<ImageFormat> {
    match super::extension(path).to_ascii_lowercase().as_str() {
        "png" => Some(ImageFormat::Png),
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "gif" => Some(ImageFormat::Gif),
        "webp" => Some(ImageFormat::Webp),
        "svg" => Some(ImageFormat::Svg),
        "bmp" => Some(ImageFormat::Bmp),
        _ => None,
    }
}

/// The format of downloaded image bytes, by their signature.
pub fn sniff_image(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else if bytes.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
        head.contains("<svg").then_some(ImageFormat::Svg)
    }
}

/// Pixel size of an image from its header; `None` for SVG and unreadable headers.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let be16 = |at: usize| Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as u32);
    let le16 = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as u32);
    let be32 = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let le32 = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    match sniff_image(bytes)? {
        ImageFormat::Png => Some((be32(16)?, be32(20)?)),
        ImageFormat::Gif => Some((le16(6)?, le16(8)?)),
        ImageFormat::Bmp => Some((le32(18)?, le32(22)?.cast_signed().unsigned_abs())),
        ImageFormat::Webp => match bytes.get(12..16)? {
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            b"VP8L" => {
                let bits = le32(21)?;
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            b"VP8X" => {
                let w = le32(24)? & 0xff_ffff;
                let h = le32(27)? & 0xff_ffff;
                Some((w + 1, h + 1))
            }
            _ => None,
        },
        ImageFormat::Jpeg => {
            let mut at = 2;
            while at + 9 < bytes.len() {
                if bytes[at] != 0xFF {
                    return None;
                }
                let marker = bytes[at + 1];
                if marker == 0xFF {
                    at += 1;
                    continue;
                }
                let is_sof = matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
                if is_sof {
                    return Some((be16(at + 7)?, be16(at + 5)?));
                }
                at += 2 + be16(at + 2)? as usize;
            }
            None
        }
        _ => None,
    }
}

/// A source that would be fetched from the network.
pub fn is_network(uri: &str) -> bool {
    let lower = uri.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("//")
}

/// The project-relative path a reference in the Markdown file `doc` points to, or `None`
/// when it is not a path inside the project (a URL, an absolute path, `..` past the root).
pub fn resolve_relative(doc: &str, uri: &str) -> Option<String> {
    let uri = uri.trim();
    let uri = uri.split(['#', '?']).next().unwrap_or("");
    if uri.is_empty() || uri.starts_with('/') || uri.starts_with('\\') || uri.contains(':') {
        return None;
    }
    let decoded = percent_decode(uri)?;
    let mut parts: Vec<&str> = doc.split('/').collect();
    parts.pop();
    for segment in decoded.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// An image reference `![alt](uri)` found in Markdown: byte range of the whole reference,
/// its alt text and its URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    pub range: std::ops::Range<usize>,
    pub alt: String,
    pub uri: String,
}

/// Image references outside fenced and indented code (enough for previews; the renderer
/// still decides what is an image).
pub fn image_refs(markdown: &str) -> Vec<ImageRef> {
    let mut refs = Vec::new();
    let mut fence: Option<&str> = None;
    let mut offset = 0;
    for line in markdown.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        let mut search = 0;
        while let Some(found) = line[search..].find("![") {
            let at = search + found;
            search = at + 2;
            if line[..at].matches('`').count() % 2 == 1 {
                continue;
            }
            let Some(close) = line[at + 2..].find("](") else {
                break;
            };
            let alt_end = at + 2 + close;
            let uri_start = alt_end + 2;
            let rest = &line[uri_start..];
            let (uri, consumed) = if let Some(inner) = rest.strip_prefix('<') {
                let Some(end) = inner.find('>') else {
                    continue;
                };
                let after = &inner[end + 1..];
                let Some(paren) = after.find(')') else {
                    continue;
                };
                (&inner[..end], 1 + end + 1 + paren + 1)
            } else {
                let Some(paren) = rest.find(')') else {
                    continue;
                };
                let body = &rest[..paren];
                (body.split_whitespace().next().unwrap_or(""), paren + 1)
            };
            refs.push(ImageRef {
                range: start + at..start + uri_start + consumed,
                alt: line[at + 2..alt_end].to_owned(),
                uri: uri.to_owned(),
            });
            search = uri_start + consumed;
        }
    }
    refs
}

/// What a network image shows in the preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetImageState {
    /// Not allowed yet: a link that loads it.
    Blocked,
    /// Allowed; loading or loaded, shown as an image.
    Shown,
    /// Allowed but the download failed: a link that tries again.
    Failed(String),
}

/// Replaces network images that are not shown with a link that loads them on click
/// ([`LOAD_IMAGE_SCHEME`]), so rendering the preview never touches the network.
pub fn block_network_images(markdown: &str, state: impl Fn(&str) -> NetImageState) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut last = 0;
    for image in image_refs(markdown) {
        if !is_network(&image.uri) {
            continue;
        }
        let alt = if image.alt.trim().is_empty() {
            String::new()
        } else {
            format!("「{}」", image.alt.replace(['[', ']'], ""))
        };
        let text = match state(&image.uri) {
            NetImageState::Shown => continue,
            NetImageState::Blocked => format!("网络图片{alt}未加载，点击加载"),
            NetImageState::Failed(error) => {
                format!(
                    "网络图片{alt}加载失败（{}），点击重试",
                    error.replace(['[', ']'], "")
                )
            }
        };
        out.push_str(&markdown[last..image.range.start]);
        out.push_str(&format!(
            "[🖼 {text}：{}](<{LOAD_IMAGE_SCHEME}{}>)",
            image.uri.replace(['[', ']'], ""),
            image.uri
        ));
        last = image.range.end;
    }
    out.push_str(&markdown[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_formats_follow_extensions() {
        assert_eq!(image_format("a/logo.PNG"), Some(ImageFormat::Png));
        assert_eq!(image_format("photo.jpeg"), Some(ImageFormat::Jpeg));
        assert_eq!(image_format("icon.svg"), Some(ImageFormat::Svg));
        assert_eq!(image_format("notes.md"), None);
        assert_eq!(image_format("png"), None);
    }

    #[test]
    fn image_sizes_come_from_headers() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(image_size(&png), Some((640, 480)));
        assert_eq!(image_size(b"GIF89a\x20\x00\x10\x00"), Some((32, 16)));
        // JPEG: SOI, an APP0 segment of 4 bytes, then SOF0 with height 2, width 3.
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xC0, 0, 11, 8, 0, 2, 0, 3, 1, 0, 0, 0,
        ];
        assert_eq!(image_size(&jpeg), Some((3, 2)));
        assert_eq!(image_size(b"<svg width='1'/>"), None);
        assert_eq!(image_size(b"\x89PNG\r\n\x1a\n"), None);
    }

    #[test]
    fn references_resolve_inside_the_project_only() {
        assert_eq!(
            resolve_relative("docs/guide.md", "img/a.png").as_deref(),
            Some("docs/img/a.png")
        );
        assert_eq!(
            resolve_relative("docs/guide.md", "../assets/b%20c.png#x").as_deref(),
            Some("assets/b c.png")
        );
        assert_eq!(
            resolve_relative("README.md", "./a.png").as_deref(),
            Some("a.png")
        );
        assert_eq!(resolve_relative("README.md", "../outside.png"), None);
        assert_eq!(resolve_relative("README.md", "/etc/passwd"), None);
        assert_eq!(resolve_relative("README.md", "https://x/y.png"), None);
        assert_eq!(
            resolve_relative("README.md", "data:image/png;base64,AA"),
            None
        );
        assert_eq!(resolve_relative("README.md", "C:\\x.png"), None);
        assert_eq!(resolve_relative("README.md", "%zz.png"), None);
    }

    #[test]
    fn image_references_skip_code() {
        let md = "# T\n![one](a.png) and ![two](<b c.png> \"t\")\n`![no](x.png)`\n```\n![no](y.png)\n```\n    ![no](z.png)\n![net](https://e.com/p.png)\n";
        let uris: Vec<String> = image_refs(md).into_iter().map(|r| r.uri).collect();
        assert_eq!(uris, ["a.png", "b c.png", "https://e.com/p.png"]);
    }

    #[test]
    fn network_images_become_load_links_until_allowed() {
        let md = "x ![logo](https://e.com/l.png) y ![local](a.png)\n";
        let blocked = block_network_images(md, |_| NetImageState::Blocked);
        assert_eq!(
            blocked,
            "x [🖼 网络图片「logo」未加载，点击加载：https://e.com/l.png](<tarmac-load-image:https://e.com/l.png>) y ![local](a.png)\n"
        );
        assert!(!blocked.contains("![logo]"));
        assert_eq!(block_network_images(md, |_| NetImageState::Shown), md);
        assert!(
            block_network_images(md, |_| NetImageState::Failed("HTTP 404".to_owned())).contains(
                "[🖼 网络图片「logo」加载失败（HTTP 404），点击重试：https://e.com/l.png]"
            )
        );
        assert!(is_network("//cdn.example.com/a.png"));
        assert_eq!(
            sniff_image(b"\x89PNG\r\n\x1a\nrest"),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            sniff_image(b"<?xml version=\"1.0\"?><svg>"),
            Some(ImageFormat::Svg)
        );
        assert_eq!(sniff_image(b"<html>not an image"), None);
        assert!(!is_network("a.png"));
    }
}
