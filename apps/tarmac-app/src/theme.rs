//! Visual tokens and font definitions matching `apps/desktop/src/style.css` and
//! `docs/design/fonts.md`.

use gpui::{Hsla, rgb};

pub const FONT_MONO: &str = "Ubuntu Sans Mono";
pub const FONT_UI: &str = "Ubuntu";
pub const FONT_CJK: &str = "MiSans";
/// Nerd Font icons (Private Use Area) used by shell prompts such as powerlevel10k and starship.
pub const FONT_SYMBOLS: &str = "Symbols Nerd Font Mono";

/// Required by the MiSans license (`docs/design/fonts.md`).
pub const FONT_CREDIT: &str = "字体：Ubuntu Sans Mono、Ubuntu（Canonical）；中文字体 MiSans（小米）；图标字体 Symbols Nerd Font（Nerd Fonts）";

pub const TITLEBAR_HEIGHT: f32 = 36.0;
pub const SIDEBAR_WIDTH: f32 = 272.0;
pub const RIGHT_PANEL_WIDTH: f32 = 300.0;

pub const BG: u32 = 0x121417;
pub const RAISE: u32 = 0x1e2227;
pub const LINE: u32 = 0x262b31;
pub const EDGE: u32 = 0x1f2328;
/// Side columns of the file browser (explorer, tab bar, status bar).
pub const SIDE: u32 = 0x171a1e;
pub const FOLDER: u32 = 0x8aa2b8;

pub const TEXT: u32 = 0xe4e7ea;
pub const DIM: u32 = 0x9aa1a9;
pub const FAINT: u32 = 0x7d858e;
pub const ACCENT: u32 = 0x4fd1c5;
pub const BRANCH: u32 = 0x8b949e;

pub const WORKING: u32 = 0xf0a54a;
pub const WAITING: u32 = 0x5fd787;
pub const IDLE: u32 = 0x8a8a8a;
pub const APPROVAL: u32 = 0xff6b6b;
pub const RUNNING: u32 = 0xcfd3d8;
pub const EXITED: u32 = 0x626a73;

pub const CLAUDE: u32 = 0xe8835f;
pub const CODEX: u32 = 0xd4d8dc;
pub const SHELL: u32 = 0x8a9199;
pub const KIMI: u32 = 0x87afff;
pub const AGY: u32 = 0x8c9eff;

pub const USAGE_TOKEN: u32 = 0xfab387;
pub const USAGE_LABEL: u32 = 0xf5c2e7;
pub const USAGE_TIME: u32 = 0x89b4fa;
pub const USAGE_OK: u32 = 0xa6e3a1;
pub const USAGE_WARN: u32 = 0xf9e2af;
pub const USAGE_DANGER: u32 = 0xf38ba8;

pub fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

pub fn scrim() -> Hsla {
    gpui::hsla(0.0, 0.0, 0.03, 0.65)
}

pub fn accent_tint() -> Hsla {
    let mut base = color(ACCENT);
    base.a = 0.08;
    base
}

pub fn working_tint() -> Hsla {
    let mut base = color(WORKING);
    base.a = 0.18;
    base
}

pub fn brand_tint(hex: u32) -> Hsla {
    let mut base = color(hex);
    base.a = 0.13;
    base
}

pub fn danger_tint() -> Hsla {
    let mut base = color(APPROVAL);
    base.a = 0.14;
    base
}
