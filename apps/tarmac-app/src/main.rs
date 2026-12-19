#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Tarmac desktop GUI entry point (`docs/app-rust-spec.md` section 10).

mod app;
mod cards;
mod daemon;
mod files;
mod git_history;
mod notify;
mod panels;
mod remote;
mod sidebar;
mod state;
mod terminal;
mod theme;
mod time;
mod titlebar;
mod usage_dashboard;
mod widgets;
mod windows;

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use gpui::{
    App, AppContext, Focusable, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions,
};

use app::{TarmacAppView, bind_global_keys};

/// Bundled font files loaded unmodified (`docs/design/fonts.md`).
const FONT_FILES: [&str; 5] = [
    "ubuntu-sans-mono.ttf",
    "ubuntu-sans-mono-italic.ttf",
    "ubuntu.ttf",
    "misans-regular.ttf",
    "symbols-nerd-font-mono.ttf",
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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/fonts")
}

fn load_fonts(cx: &mut App) {
    let dir = font_dir();
    let paths: Vec<PathBuf> = FONT_FILES.iter().map(|name| dir.join(name)).collect();
    // Fallback fonts are looked up by name outside GPUI on macOS (`tarmac_sys::fonts`).
    tarmac_sys::fonts::register_process_fonts(&paths);
    let mut fonts = Vec::new();
    for path in &paths {
        if let Ok(bytes) = std::fs::read(path) {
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
        files::editor::init_components(cx);
        bind_global_keys(cx);
        let (bounds, min_size, display_id) =
            windows::fit_window_bounds(None, windows::MAIN_WINDOW_SPEC, 0, cx);
        let mut app_view = None;
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Tarmac".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    display_id,
                    app_id: Some("tarmac".to_owned()),
                    app_owns_titlebar_drag: true,
                    window_decorations: Some(WindowDecorations::Client),
                    window_min_size: Some(min_size),
                    ..Default::default()
                },
                |window, cx| {
                    let view = cx.new(|cx| TarmacAppView::new(window, cx));
                    app_view = Some(view.clone());
                    // gpui-component overlays (editor menus, search) need its Root on top.
                    cx.new(|cx| gpui_component::Root::new(view, window, cx))
                },
            )
            .expect("failed to open Tarmac window");
        let entity = app_view.expect("window created");
        let main_handle: gpui::AnyWindowHandle = window.into();
        entity.update(cx, |this, _| this.set_main_window(main_handle));
        let _ = window.update(cx, |_, window, cx| {
            let close_entity = entity.clone();
            window.on_window_should_close(cx, move |window, cx| {
                close_entity.update(cx, |this, cx| this.should_close_window(window, cx))
            });
            window.focus(&entity.read(cx).focus_handle(cx), cx);
            cx.activate(true);
        });
        let app_for_close = entity.clone();
        cx.on_window_closed(move |cx, _| {
            let live = cx.windows();
            if !live.contains(&main_handle) {
                app_for_close.update(cx, |this, cx| this.close_all_secondary_windows(cx));
                cx.quit();
            } else {
                app_for_close.update(cx, |this, cx| {
                    this.reconcile_closed_secondary_windows(&live, cx);
                });
            }
        })
        .detach();
    });
}
