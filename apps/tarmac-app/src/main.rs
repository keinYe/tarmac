#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Tarmac desktop GUI entry point (`docs/app-rust-spec.md` section 10).

mod app;
mod cards;
mod daemon;
mod notify;
mod panels;
mod remote;
mod sidebar;
mod state;
mod terminal;
mod theme;
mod time;
mod titlebar;

use std::borrow::Cow;
use std::path::PathBuf;

use gpui::{
    App, AppContext, Bounds, Focusable, TitlebarOptions, WindowBounds, WindowDecorations,
    WindowOptions, px, size,
};

use app::{TarmacAppView, bind_global_keys};

/// Bundled font files loaded unmodified (`docs/design/fonts.md`).
const FONT_FILES: [&str; 4] = [
    "ubuntu-sans-mono.ttf",
    "ubuntu-sans-mono-italic.ttf",
    "ubuntu.ttf",
    "misans-regular.ttf",
];

fn font_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TARMAC_FONT_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("fonts");
        if sibling.is_dir() {
            return sibling;
        }
        let mac_res = dir.join("../Resources/fonts");
        if mac_res.is_dir() {
            return mac_res;
        }
    }
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/assets/fonts"
    ))
}

fn load_fonts(cx: &mut App) {
    let dir = font_dir();
    let mut fonts = Vec::new();
    for name in FONT_FILES {
        let path = dir.join(name);
        if let Ok(bytes) = std::fs::read(&path) {
            fonts.push(Cow::Owned(bytes));
        }
    }
    if !fonts.is_empty() {
        let _ = cx.text_system().add_fonts(fonts);
    }
}

fn main() {
    let application = gpui_platform::application().with_assets(sidebar::icons::IconAssets);
    application.run(|cx: &mut App| {
        load_fonts(cx);
        bind_global_keys(cx);
        let bounds = Bounds::centered(None, size(px(1200.0), px(760.0)), cx);
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Tarmac".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    app_id: Some("tarmac".to_owned()),
                    window_decorations: Some(WindowDecorations::Client),
                    window_min_size: Some(size(px(640.0), px(420.0))),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| TarmacAppView::new(window, cx)),
            )
            .expect("failed to open Tarmac window");
        let _ = window.update(cx, |view, window, cx| {
            let entity = cx.entity();
            window.on_window_should_close(cx, move |window, cx| {
                entity.update(cx, |this, cx| this.should_close_window(window, cx))
            });
            window.focus(&view.focus_handle(cx), cx);
            cx.activate(true);
        });
        cx.on_window_closed(|cx, _| cx.quit()).detach();
    });
}
