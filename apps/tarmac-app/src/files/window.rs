//! Independent per-project File Browser desktop window (`docs/app-rust-spec.md` §15).
//!
//! Each open `(host_id, root)` gets at most one `FileWindowView`, wrapped in `gpui_component::Root`.
//! Closing a file window checks only that project's unsaved tabs, frees its watch/search resources
//! and never quits Tarmac or stops the daemon.

use gpui::{
    AnyElement, Context, Decorations, Entity, FocusHandle, Focusable, IntoElement, KeyDownEvent,
    MouseButton, Render, Window, WindowControlArea, div, prelude::*, px, svg,
};
use tarmac_sys::env::TitlebarStyle;

use super::ProjectKey;
use crate::app::{
    CloseFileTab, DeleteSelected, FindInFiles, GoToLine, QuickOpen, RenameSelected, SaveFile,
    TarmacAppView,
};
use crate::files::{SideView, ui::FileOp, view};
use crate::remote::config::LOCAL_HOST;
use crate::sidebar::icons;
use crate::theme::{self, ThemePalette, with_alpha};
use crate::titlebar::model::{exceeds_drag_threshold, shows_client_window_controls};

pub const FILE_WINDOW_TITLEBAR_HEIGHT: f32 = 40.0;

pub struct FileWindowView {
    app: Entity<TarmacAppView>,
    key: ProjectKey,
    focus: FocusHandle,
    titlebar_drag_origin: Option<gpui::Point<gpui::Pixels>>,
}

struct FileTitlebarMeta {
    branch: Option<String>,
    host_label: String,
    host_online: bool,
    is_local: bool,
    can_insert_ref: bool,
}

impl FileWindowView {
    pub fn new(app: Entity<TarmacAppView>, key: ProjectKey, cx: &mut Context<Self>) -> Self {
        cx.observe(&app, |_, _, cx| cx.notify()).detach();
        Self {
            app,
            key,
            focus: cx.focus_handle(),
            titlebar_drag_origin: None,
        }
    }

    pub fn should_close_window(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        let key = self.key.clone();
        self.app
            .update(cx, |app, cx| app.request_close_file_window(&key, cx))
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key != "escape" {
            return;
        }
        let key = self.key.clone();
        let focus = self.focus.clone();
        let handled = self.app.update(cx, |app, cx| {
            let mut closed_palette = false;
            if app.files_ui.palette.as_ref().is_some_and(|p| p.key == key) {
                app.files_ui.palette = None;
                closed_palette = true;
            }
            if app
                .files_ui
                .tree_edit
                .as_ref()
                .is_some_and(|e| e.key == key)
            {
                app.files_ui.tree_edit = None;
                closed_palette = true;
            }
            if closed_palette {
                app.files_ui.refocus_window = Some(key.clone());
            }
            let closed_goto = if app.files_ui.go_to.as_ref().is_some_and(|(k, _)| k == &key) {
                app.files_ui.go_to = None;
                true
            } else {
                false
            };
            let closed_menu = if app.files_ui.tab_menu.as_ref().is_some_and(|m| m.key == key) {
                app.files_ui.tab_menu = None;
                true
            } else {
                false
            };
            if app
                .files_ui
                .dialog
                .as_ref()
                .is_some_and(|d| d.project_key() == Some(&key))
            {
                app.dialog_choice("cancel", cx);
                return true;
            }
            if closed_palette || closed_goto || closed_menu {
                cx.notify();
                return true;
            }
            false
        });
        if handled {
            window.focus(&focus, cx);
            cx.stop_propagation();
        }
    }

    fn render_titlebar(
        &self,
        palette: &ThemePalette,
        meta: FileTitlebarMeta,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let FileTitlebarMeta {
            branch,
            host_label,
            host_online,
            is_local,
            can_insert_ref,
        } = meta;
        let style = tarmac_sys::env::titlebar_style();
        let client_decorated = matches!(window.window_decorations(), Decorations::Client { .. });
        let show_controls = shows_client_window_controls(style, client_decorated);

        let (pill_bg, pill_fg, dot_col) = if is_local {
            (palette.pill_bg, palette.text_secondary, None)
        } else if host_online {
            (
                palette.sys_blue_soft,
                palette.sys_blue,
                Some(palette.sys_green),
            )
        } else {
            (
                palette.pill_bg,
                palette.text_tertiary,
                Some(palette.text_quaternary),
            )
        };

        let left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .min_w_0()
            .flex_1()
            .child(
                svg()
                    .path(icons::FOLDER_OPEN)
                    .size(px(14.0))
                    .flex_shrink_0()
                    .text_color(palette.sys_blue),
            )
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_size(px(13.0))
                    .text_color(palette.text_primary)
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .child(self.key.name()),
            )
            .when_some(branch.filter(|b| !b.is_empty()), |el, b| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(7.0))
                        .py(px(1.5))
                        .rounded(px(6.0))
                        .bg(palette.pill_bg)
                        .border_1()
                        .border_color(palette.pill_border)
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(icons::BRANCH)
                                .size(px(11.0))
                                .text_color(palette.text_tertiary),
                        )
                        .child(
                            div()
                                .font_family(theme::FONT_MONO)
                                .text_size(px(11.0))
                                .text_color(palette.text_secondary)
                                .child(b),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(7.0))
                    .py(px(1.5))
                    .rounded(px(999.0))
                    .bg(pill_bg)
                    .flex_shrink_0()
                    .when_some(dot_col, |el, dot| {
                        el.child(div().w(px(5.0)).h(px(5.0)).rounded(px(3.0)).bg(dot))
                    })
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(pill_fg)
                            .child(host_label),
                    ),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(11.0))
                    .text_color(palette.text_tertiary)
                    .child(self.key.root.clone()),
            );

        let app_insert = self.app.clone();
        let insert_key = self.key.clone();
        let app_git = self.app.clone();
        let git_host = self.key.host.clone();
        let git_root = self.key.root.clone();
        let hover_bg = palette.fill_hover;
        let hover_fg = palette.text_primary;

        let drag_region = div()
            .id("file-window-drag-region")
            .flex()
            .flex_row()
            .items_center()
            .flex_1()
            .min_w_0()
            .h_full()
            .when(style == TitlebarStyle::WindowsHitTest, |el| {
                el.window_control_area(WindowControlArea::Drag)
            })
            .when(style != TitlebarStyle::WindowsHitTest, |el| {
                el.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseDownEvent, _, _| {
                        this.titlebar_drag_origin = Some(event.position);
                    }),
                )
                .on_mouse_move(
                    cx.listener(|this, event: &gpui::MouseMoveEvent, window, _| {
                        if let Some(origin) = this.titlebar_drag_origin {
                            let dx = f32::from(event.position.x - origin.x);
                            let dy = f32::from(event.position.y - origin.y);
                            if exceeds_drag_threshold(dx, dy) {
                                this.titlebar_drag_origin = None;
                                window.start_window_move();
                            }
                        }
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| {
                        this.titlebar_drag_origin = None;
                    }),
                )
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, _| {
                        if event.click_count() == 2 {
                            this.titlebar_drag_origin = None;
                            match style {
                                TitlebarStyle::LinuxClient => window.zoom_window(),
                                TitlebarStyle::MacOsTrafficLights => window.titlebar_double_click(),
                                TitlebarStyle::WindowsHitTest => {}
                            }
                        }
                    }),
                )
                .when(
                    style == TitlebarStyle::LinuxClient && client_decorated,
                    |el| {
                        el.on_mouse_down(MouseButton::Right, |event, window, _| {
                            window.show_window_menu(event.position);
                        })
                    },
                )
            })
            .child(left);

        let right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .h_full()
            .child(
                div()
                    .id("file-win-insert-ref")
                    .flex()
                    .items_center()
                    .h(px(25.0))
                    .px(px(9.0))
                    .rounded(px(999.0))
                    .bg(if can_insert_ref {
                        palette.sys_blue_soft
                    } else {
                        palette.pill_bg
                    })
                    .border_1()
                    .border_color(if can_insert_ref {
                        with_alpha(palette.sys_blue, 0.34)
                    } else {
                        palette.pill_border
                    })
                    .text_size(px(11.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(if can_insert_ref {
                        palette.sys_blue
                    } else {
                        palette.text_tertiary
                    })
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(move |_, _, cx| {
                        let k = insert_key.clone();
                        app_insert.update(cx, |app, cx| app.files_insert_active_reference(&k, cx));
                    })
                    .child("插入路径引用到当前会话"),
            )
            .child(
                div()
                    .id("file-win-open-git")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(26.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .text_size(px(11.0))
                    .text_color(palette.text_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(move |_, window, cx| {
                        let (h, r) = (git_host.clone(), git_root.clone());
                        app_git.update(cx, |app, cx| app.open_git_history(h, r, window, cx));
                    })
                    .child(
                        svg()
                            .path(icons::BRANCH)
                            .size(px(12.0))
                            .text_color(palette.text_secondary),
                    )
                    .child("Git 历史"),
            )
            .when(show_controls, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .h_full()
                        .pl(px(4.0))
                        .child(window_ctrl_btn(
                            "file-win-min",
                            icons::WIN_MIN,
                            false,
                            palette,
                            WindowControlArea::Min,
                            style,
                            |_, window, _| window.minimize_window(),
                        ))
                        .child(window_ctrl_btn(
                            "file-win-max",
                            if window.is_maximized() {
                                icons::WIN_RESTORE
                            } else {
                                icons::WIN_MAX
                            },
                            false,
                            palette,
                            WindowControlArea::Max,
                            style,
                            |_, window, _| window.zoom_window(),
                        ))
                        .child(window_ctrl_btn(
                            "file-win-close",
                            icons::WIN_CLOSE,
                            true,
                            palette,
                            WindowControlArea::Close,
                            style,
                            cx.listener(|this, _, window, cx| {
                                if this.should_close_window(window, cx) {
                                    window.remove_window();
                                }
                            }),
                        )),
                )
            });

        let left_pad = if style == TitlebarStyle::MacOsTrafficLights {
            px(76.0)
        } else {
            px(12.0)
        };
        let right_pad = if show_controls { px(0.0) } else { px(10.0) };

        div()
            .id("file-window-titlebar")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .h(px(FILE_WINDOW_TITLEBAR_HEIGHT))
            .pl(left_pad)
            .pr(right_pad)
            .bg(palette.titlebar_bg)
            .border_b_1()
            .border_color(palette.hairline)
            .child(drag_region)
            .child(right)
            .into_any_element()
    }
}

fn window_ctrl_btn(
    id: &'static str,
    icon_path: &'static str,
    is_close: bool,
    palette: &ThemePalette,
    area: WindowControlArea,
    style: TitlebarStyle,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let fg = palette.text_secondary;
    let hover_bg = if is_close {
        palette.sys_red
    } else {
        palette.fill_hover
    };
    let hover_fg = if is_close {
        theme::color(0xffffff)
    } else {
        palette.text_primary
    };
    div()
        .id(id)
        .group(id)
        .flex()
        .items_center()
        .justify_center()
        .w(px(38.0))
        .h_full()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .when(style == TitlebarStyle::WindowsHitTest, |el| {
            el.window_control_area(area)
        })
        .when(style == TitlebarStyle::LinuxClient, |el| {
            el.on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(on_click)
        })
        .child(
            svg()
                .path(icon_path)
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(fg)
                .group_hover(id, move |s| s.text_color(hover_fg)),
        )
        .into_any_element()
}

impl Focusable for FileWindowView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for FileWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let key = self.key.clone();
        let (
            palette,
            branch,
            host_label,
            host_online,
            is_local,
            can_insert_ref,
            body,
            overlay,
            toast,
            refocus,
        ) = self.app.update(cx, |app_view, app_cx| {
            app_view
                .files_ui
                .sync_for(&key, &mut app_view.state.files, window, app_cx);
            if app_view
                .files_ui
                .palette_stale_for(&key, &app_view.state.files)
            {
                app_view
                    .files_ui
                    .rank_palette(&app_view.state.files, app_cx);
            }
            if app_view
                .state
                .files
                .project_view(&key)
                .is_some_and(|p| p.side_view == SideView::Search)
            {
                app_view.files_ui.sync_search_input_for(
                    &key,
                    &app_view.state.files,
                    window,
                    app_cx,
                );
            }
            app_view.prepare_markdown_for(&key, app_cx);
            app_view.flush_files();

            let refocus = if app_view.files_ui.refocus_window.as_ref() == Some(&key) {
                app_view.files_ui.refocus_window = None;
                true
            } else {
                false
            };

            let palette = app_view.state.palette();
            let is_local = key.host == LOCAL_HOST;
            let (host_label, host_online) = if is_local {
                ("本机".to_owned(), true)
            } else {
                let name = app_view
                    .state
                    .host_view(&key.host)
                    .map(|h| h.config.name.clone())
                    .unwrap_or_else(|| key.host.clone());
                let online = !app_view.state.is_host_disconnected(&key.host);
                (name, online)
            };
            let branch = app_view
                .state
                .files
                .project_view(&key)
                .and_then(|p| p.branch.clone())
                .or_else(|| {
                    if is_local {
                        app_view.state.branches.get(&key.root).cloned()
                    } else {
                        app_view
                            .state
                            .remote_branches
                            .get(&(key.host.clone(), key.root.clone()))
                            .cloned()
                    }
                });
            let has_active_tab = app_view
                .state
                .files
                .project_view(&key)
                .and_then(|p| p.active_tab())
                .is_some();
            let has_live_target = app_view
                .files_targets(&key.host)
                .iter()
                .any(|t| t.disabled.is_none());
            let can_insert_ref = has_active_tab && has_live_target;
            let toast = app_view
                .state
                .toast_notice
                .as_ref()
                .filter(|(_, until)| *until > std::time::Instant::now())
                .map(|(msg, _)| msg.clone());
            let body = view::render_for(&key, &app_view.state, &app_view.files_ui, window, app_cx);
            let overlay = app_view.render_file_window_overlays(&key, app_cx);
            (
                palette,
                branch,
                host_label,
                host_online,
                is_local,
                can_insert_ref,
                body,
                overlay,
                toast,
                refocus,
            )
        });

        if refocus {
            window.focus(&self.focus, cx);
        }

        let titlebar = self.render_titlebar(
            &palette,
            FileTitlebarMeta {
                branch,
                host_label,
                host_online,
                is_local,
                can_insert_ref,
            },
            window,
            cx,
        );

        let app_mouse = self.app.clone();
        let key_mouse = self.key.clone();
        let app_key = self.app.clone();
        let key_cap = self.key.clone();

        let app_save = self.app.clone();
        let key_save = self.key.clone();
        let app_goto = self.app.clone();
        let key_goto = self.key.clone();
        let app_quick = self.app.clone();
        let key_quick = self.key.clone();
        let app_find = self.app.clone();
        let key_find = self.key.clone();
        let app_op = self.app.clone();
        let key_op = self.key.clone();
        let app_ren = self.app.clone();
        let key_ren = self.key.clone();
        let app_del = self.app.clone();
        let key_del = self.key.clone();
        let app_close_tab = self.app.clone();
        let key_close_tab = self.key.clone();

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(palette.win_bg)
            .text_color(palette.text_primary)
            .font_family(theme::FONT_UI)
            .key_context("FileBrowser")
            .track_focus(&self.focus)
            .capture_any_mouse_down(move |_, _, cx| {
                let k = key_mouse.clone();
                app_mouse.update(cx, |app, _| {
                    app.state.files.showing = Some(k);
                });
            })
            .capture_key_down(move |_, _, cx| {
                let k = key_cap.clone();
                app_key.update(cx, |app, _| {
                    app.state.files.showing = Some(k);
                });
            })
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(move |_: &SaveFile, _, cx| {
                let k = key_save.clone();
                app_save.update(cx, |app, cx| {
                    app.state.files.showing = Some(k);
                    app.files_save_active(cx);
                });
            })
            .on_action(move |_: &GoToLine, window, cx| {
                let k = key_goto.clone();
                app_goto.update(cx, |app, cx| {
                    app.state.files.showing = Some(k);
                    app.files_go_to_line(window, cx);
                });
            })
            .on_action(move |_: &QuickOpen, window, cx| {
                let k = key_quick.clone();
                app_quick.update(cx, |app, cx| {
                    app.state.files.showing = Some(k);
                    app.files_quick_open(window, cx);
                });
            })
            .on_action(move |_: &FindInFiles, window, cx| {
                let k = key_find.clone();
                app_find.update(cx, |app, cx| {
                    app.state.files.showing = Some(k);
                    app.files_find_in_files(window, cx);
                });
            })
            .on_action(move |op: &FileOp, window, cx| {
                let k = key_op.clone();
                app_op.update(cx, |app, cx| {
                    app.state.files.showing = Some(k);
                    app.files_op(op, window, cx);
                });
            })
            .on_action(move |_: &RenameSelected, window, cx| {
                let k = key_ren.clone();
                app_ren.update(cx, |app, cx| {
                    app.state.files.showing = Some(k.clone());
                    if let Some(path) = app.files_ui.tree_selected.get(&k).cloned() {
                        app.files_op(
                            &FileOp {
                                op: "rename".to_owned(),
                                path,
                                session: String::new(),
                            },
                            window,
                            cx,
                        );
                    }
                });
            })
            .on_action(move |_: &DeleteSelected, window, cx| {
                let k = key_del.clone();
                app_del.update(cx, |app, cx| {
                    app.state.files.showing = Some(k.clone());
                    if let Some(path) = app.files_ui.tree_selected.get(&k).cloned() {
                        app.files_op(
                            &FileOp {
                                op: "delete".to_owned(),
                                path,
                                session: String::new(),
                            },
                            window,
                            cx,
                        );
                    }
                });
            })
            .on_action(move |_: &CloseFileTab, _, cx| {
                let k = key_close_tab.clone();
                app_close_tab.update(cx, |app, cx| {
                    app.state.files.showing = Some(k.clone());
                    if let Some(index) = app.state.files.project_view(&k).and_then(|p| p.active) {
                        app.files_request_close_tab(index, cx);
                    }
                });
            })
            .child(titlebar)
            .child(body)
            .when_some(overlay, |el, ov| el.child(ov))
            .when_some(toast, |el, msg| {
                el.child(
                    div()
                        .absolute()
                        .right(px(16.0))
                        .bottom(px(16.0))
                        .px(px(13.0))
                        .py(px(8.5))
                        .rounded(px(10.0))
                        .bg(palette.popover_bg)
                        .border_1()
                        .border_color(palette.popover_border)
                        .shadow_lg()
                        .text_size(px(12.0))
                        .text_color(palette.text_primary)
                        .child(msg),
                )
            })
    }
}
