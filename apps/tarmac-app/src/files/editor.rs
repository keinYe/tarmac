//! The code editor of the file browser (docs/app-rust-spec.md section 15.3): gpui-component's
//! `Editor`, themed to Tarmac's palette; plus the pure helpers for languages, line endings and
//! the bytes written on save.

use gpui::{App, px};
use gpui_component::{Theme, ThemeMode};

use crate::theme;

/// Initializes gpui-component and applies Tarmac's initial palette and fonts.
pub fn init_components(cx: &mut App) {
    gpui_component::init(cx);
    sync_component_theme(theme::ThemeMode::Dark, cx);
}

/// Synchronizes gpui-component's global theme (code editor, Markdown preview, inputs) to Tarmac's
/// active Dark or Light appearance mode.
pub fn sync_component_theme(mode: theme::ThemeMode, cx: &mut App) {
    let palette = theme::ThemePalette::for_mode(mode);
    let gpui_mode = match mode {
        theme::ThemeMode::Dark => ThemeMode::Dark,
        theme::ThemeMode::Light => ThemeMode::Light,
    };
    Theme::change(gpui_mode, None, cx);
    Theme::update(cx, |t| {
        t.colors.background = palette.win_bg;
        t.colors.foreground = palette.text_primary;
        t.colors.border = palette.hairline_strong;
        t.colors.caret = palette.text_primary;
        t.colors.muted_foreground = palette.text_tertiary;
        let mut selection = palette.sys_blue;
        selection.a = if mode.is_dark() { 0.28 } else { 0.22 };
        t.colors.selection = selection;
        t.font_family = theme::FONT_UI.into();
        t.mono_font_family = theme::FONT_MONO.into();
        t.mono_font_size = px(13.5);
        // The editor paints with the highlight theme's own background; match the window.
        let mut highlight = (*t.highlight_theme).clone();
        highlight.style.editor_background = Some(palette.win_bg);
        highlight.style.editor_gutter_background = Some(palette.win_bg);
        t.highlight_theme = std::sync::Arc::new(highlight);
    });
}

/// The highlighting language for a file name; `text` when none applies.
pub fn language_for(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    match name.as_str() {
        "dockerfile" | "makefile" => return "bash",
        _ => {}
    }
    match super::extension(&name) {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "go" => "go",
        "md" | "markdown" => "markdown",
        "html" | "htm" => "html",
        "css" => "css",
        "toml" => "toml",
        "yml" | "yaml" => "yaml",
        "sh" | "bash" | "zsh" => "bash",
        "json" | "jsonc" => "json",
        _ => "text",
    }
}

/// The line ending a file uses: CRLF when most of its line breaks are `\r\n`.
pub fn uses_crlf(text: &str) -> bool {
    let breaks = text.matches('\n').count();
    let crlf = text.matches("\r\n").count();
    breaks > 0 && crlf * 2 > breaks
}

/// More than one kind of line break.
pub fn mixed_line_endings(text: &str) -> bool {
    let breaks = text.matches('\n').count();
    let crlf = text.matches("\r\n").count();
    crlf > 0 && crlf < breaks
}

/// The bytes saved for `text`: every line break in the file's own style, and the BOM back
/// in front when the file had one (spec section 15.3).
pub fn encode_for_save(text: &str, crlf: bool, bom: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\n");
    let body = if crlf {
        normalized.replace('\n', "\r\n")
    } else {
        normalized
    };
    let mut bytes = Vec::with_capacity(body.len() + 3);
    if bom {
        bytes.extend_from_slice(b"\xEF\xBB\xBF");
    }
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

/// "Go to line": `行` or `行:列`, 1-based, to a 0-based (line, column) clamped to the
/// file's `lines`; `None` for anything else.
pub fn parse_go_to(text: &str, lines: usize) -> Option<(u32, u32)> {
    let text = text.trim();
    let (line, column) = match text.split_once([':', '：', ',', '，']) {
        Some((line, column)) => (line.trim(), Some(column.trim())),
        None => (text, None),
    };
    let line: usize = line.parse().ok().filter(|n| *n > 0)?;
    let column: usize = match column {
        Some(column) => column.parse().ok().filter(|n| *n > 0)?,
        None => 1,
    };
    let line = line.min(lines.max(1));
    Some(((line - 1) as u32, (column - 1) as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_follow_extensions_and_names() {
        assert_eq!(language_for("src/main.rs"), "rust");
        assert_eq!(language_for("web/App.TSX"), "typescript");
        assert_eq!(language_for("README.md"), "markdown");
        assert_eq!(language_for(".github/workflows/ci.yml"), "yaml");
        assert_eq!(language_for("Makefile"), "bash");
        assert_eq!(language_for("notes.txt"), "text");
        assert_eq!(language_for(".gitignore"), "text");
    }

    #[test]
    fn saving_keeps_the_files_line_endings_and_bom() {
        let crlf_file = "a\r\nb\r\nc\r\n";
        assert!(uses_crlf(crlf_file));
        assert!(!uses_crlf("a\nb\n"));
        assert!(!uses_crlf("no breaks"));
        // A line typed in the editor ends with `\n`; saving restores CRLF everywhere.
        let edited = "a\r\nb\r\nnew\nc\r\n";
        assert!(mixed_line_endings(edited));
        assert_eq!(
            encode_for_save(edited, true, false),
            b"a\r\nb\r\nnew\r\nc\r\n"
        );
        assert_eq!(encode_for_save("x\r\ny\n", false, false), b"x\ny\n");
        assert_eq!(
            encode_for_save("中\n", false, true),
            "\u{feff}中\n".as_bytes()
        );
    }

    #[test]
    fn go_to_accepts_line_and_column() {
        assert_eq!(parse_go_to("12", 100), Some((11, 0)));
        assert_eq!(parse_go_to(" 3:7 ", 100), Some((2, 6)));
        assert_eq!(parse_go_to("3：7", 100), Some((2, 6)));
        assert_eq!(parse_go_to("500", 40), Some((39, 0)));
        assert_eq!(parse_go_to("0", 40), None);
        assert_eq!(parse_go_to("3:0", 40), None);
        assert_eq!(parse_go_to("abc", 40), None);
        assert_eq!(parse_go_to("", 40), None);
    }
}
