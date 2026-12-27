//! Independent per-project Read-Only Git History desktop window (`docs/app-rust-spec.md` §15).
//!
//! Each open `(host_id, root)` gets at most one `GitHistoryWindowView`, managed through
//! `WindowRegistry`. Closing a Git History window releases only its cache and never quits Tarmac
//! or stops the daemon.

use gpui::{
    AnyElement, Context, Decorations, Entity, FocusHandle, Focusable, IntoElement, MouseButton,
    Render, Window, WindowControlArea, div, prelude::*, px, svg,
};
use tarmac_sys::env::TitlebarStyle;

use super::model::{GitShowState, commit_reference};
use super::view;
use crate::app::TarmacAppView;
use crate::files::ProjectKey;
use crate::remote::config::LOCAL_HOST;
use crate::sidebar::icons;
use crate::theme::{self, ThemePalette, with_alpha};
use crate::titlebar::model::{exceeds_drag_threshold, shows_client_window_controls};

pub const GIT_WINDOW_TITLEBAR_HEIGHT: f32 = 40.0;

pub struct GitHistoryWindowView {
    app: Entity<TarmacAppView>,
    key: ProjectKey,
    focus: FocusHandle,
    titlebar_drag_origin: Option<gpui::Point<gpui::Pixels>>,
    panes: view::GitPanes,
}

struct GitTitlebarMeta {
    branch: Option<String>,
    host_label: String,
    host_online: bool,
    is_local: bool,
    selected_commit_ref: Option<String>,
}

impl GitHistoryWindowView {
    pub fn new(app: Entity<TarmacAppView>, key: ProjectKey, cx: &mut Context<Self>) -> Self {
        cx.observe(&app, |_, _, cx| cx.notify()).detach();
        Self {
            app,
            key,
            focus: cx.focus_handle(),
            titlebar_drag_origin: None,
            panes: view::GitPanes::new(),
        }
    }

    pub fn should_close_window(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        let key = self.key.clone();
        self.app
            .update(cx, |app, cx| app.close_git_history_state(&key, cx));
        true
    }

    fn render_titlebar(
        &self,
        palette: &ThemePalette,
        meta: GitTitlebarMeta,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let style = tarmac_sys::env::titlebar_style();
        let client_decorated = matches!(window.window_decorations(), Decorations::Client { .. });
        let show_controls = shows_client_window_controls(style, client_decorated);
        let GitTitlebarMeta {
            branch,
            host_label,
            host_online,
            is_local,
            selected_commit_ref,
        } = meta;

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
                    .path(icons::BRANCH)
                    .size(px(14.0))
                    .flex_shrink_0()
                    .text_color(palette.sys_mint),
            )
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_size(px(13.0))
                    .text_color(palette.text_primary)
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .child(format!("{} · Git 历史", self.key.name())),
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
                            div()
                                .font_family(theme::FONT_MONO)
                                .text_size(px(11.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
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

        let drag_region = div()
            .id("git-window-drag-region")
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

        let hover_bg = palette.fill_hover;
        let hover_fg = palette.text_primary;
        let app_insert = self.app.clone();
        let insert_host = self.key.host.clone();
        let can_insert = selected_commit_ref.is_some();
        let app_refresh = self.app.clone();
        let key_refresh = self.key.clone();
        let app_files = self.app.clone();
        let files_host = self.key.host.clone();
        let files_root = self.key.root.clone();

        let right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .h_full()
            .child(
                div()
                    .id("git-win-insert-ref")
                    .flex()
                    .items_center()
                    .h(px(25.0))
                    .px(px(9.0))
                    .rounded(px(999.0))
                    .bg(if can_insert {
                        palette.sys_blue_soft
                    } else {
                        palette.pill_bg
                    })
                    .border_1()
                    .border_color(if can_insert {
                        with_alpha(palette.sys_blue, 0.34)
                    } else {
                        palette.pill_border
                    })
                    .text_size(px(11.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(if can_insert {
                        palette.sys_blue
                    } else {
                        palette.text_tertiary
                    })
                    .when(can_insert, |el| el.cursor_pointer())
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .when_some(selected_commit_ref, |el, cite| {
                        el.on_click(move |_, _, cx| {
                            let h = insert_host.clone();
                            let c = cite.clone();
                            app_insert.update(cx, |app, cx| {
                                app.git_history_insert_reference(&h, c, cx);
                            });
                        })
                    })
                    .child("插入提交引用到当前会话"),
            )
            .child(
                div()
                    .id("git-win-refresh")
                    .flex()
                    .items_center()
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
                    .on_click(move |_, _, cx| {
                        let k = key_refresh.clone();
                        app_refresh.update(cx, |app, cx| app.git_history_refresh(&k, cx));
                    })
                    .child("刷新"),
            )
            .child(
                div()
                    .id("git-win-open-files")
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
                        let (h, r) = (files_host.clone(), files_root.clone());
                        app_files.update(cx, |app, cx| app.open_project_files(h, r, window, cx));
                    })
                    .child(
                        svg()
                            .path(icons::FOLDER)
                            .size(px(12.0))
                            .text_color(palette.text_secondary),
                    )
                    .child("文件"),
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
                            "git-win-min",
                            icons::WIN_MIN,
                            false,
                            palette,
                            WindowControlArea::Min,
                            style,
                            |_, window, _| window.minimize_window(),
                        ))
                        .child(window_ctrl_btn(
                            "git-win-max",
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
                            "git-win-close",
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
            .id("git-window-titlebar")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .h(px(GIT_WINDOW_TITLEBAR_HEIGHT))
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

impl Focusable for GitHistoryWindowView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for GitHistoryWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let key = self.key.clone();
        let panes = &mut self.panes;
        let (palette, meta, body, toast) = self.app.update(cx, |app_view, app_cx| {
            let palette = app_view.state.palette();
            let is_local = key.host == LOCAL_HOST;
            let (host_label, host_online, utc_offset) = if is_local {
                let off = app_view
                    .state
                    .curr_system
                    .as_ref()
                    .and_then(|s| s.utc_offset)
                    .unwrap_or(0);
                ("本机".to_owned(), true, off)
            } else {
                let name = app_view
                    .state
                    .host_view(&key.host)
                    .map(|h| h.config.name.clone())
                    .unwrap_or_else(|| key.host.clone());
                let online = !app_view.state.is_host_disconnected(&key.host);
                let off = app_view
                    .state
                    .remote_system
                    .get(&key.host)
                    .and_then(|(_, c)| c.as_ref())
                    .and_then(|s| s.utc_offset)
                    .unwrap_or(0);
                (name, online, off)
            };
            let hist = app_view.git_history.get(&key);
            let branch = hist.and_then(|h| h.branch.clone()).or_else(|| {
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
            let selected_commit_ref = hist.and_then(|h| match h.selected_detail() {
                Some(GitShowState::Ready(detail)) => Some(commit_reference(detail, None)),
                _ => None,
            });
            let body = view::render_for(
                &key,
                &app_view.state,
                hist,
                view::GitPlace {
                    host_label: &host_label,
                    branch: branch.as_deref(),
                    utc_offset,
                },
                panes,
                window,
                app_cx,
            );
            let toast = app_view
                .state
                .toast_notice
                .as_ref()
                .filter(|(_, until)| *until > std::time::Instant::now())
                .map(|(msg, _)| msg.clone());
            (
                palette,
                GitTitlebarMeta {
                    branch,
                    host_label,
                    host_online,
                    is_local,
                    selected_commit_ref,
                },
                body,
                toast,
            )
        });

        let titlebar = self.render_titlebar(&palette, meta, window, cx);

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(palette.win_bg)
            .text_color(palette.text_primary)
            .font_family(theme::FONT_UI)
            .track_focus(&self.focus)
            .child(titlebar)
            .child(body)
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
