//! Left sidebar view (`docs/app-rust-spec.md` section 10.4 & `docs/app-remote-spec.md`):
//! multi-host grouping (remote first, local last), directory groups, collapse, activity dots
//! (`状态未知` when disconnected), unread badges, recent projects, shortcuts, and errors.

pub(crate) mod icons;
pub mod model;
pub mod projects;

use std::time::Instant;

use gpui::{AnyElement, Context, MouseButton, Window, div, prelude::*, px, svg};
use tarmac_proto::Activity;

use crate::app::TarmacAppView;
use crate::remote::config::remote_id;
use crate::remote::hosts::HostState;
use crate::state::{ConnectionState, ProjectMenuKind};
use crate::theme;
use model::{Brand, HostSidebarSection, RestoreDecision, host_sections_model};

fn brand_color(brand: Brand) -> u32 {
    match brand {
        Brand::Claude => theme::CLAUDE,
        Brand::Codex => theme::CODEX,
        Brand::Kimi => theme::KIMI,
        Brand::Agy => theme::AGY,
        Brand::Shell => theme::SHELL,
    }
}

fn activity_meta(activity: Option<Activity>, unknown: bool) -> Option<(&'static str, u32, bool)> {
    if unknown {
        return Some(("状态未知", theme::EXITED, true));
    }
    match activity {
        Some(Activity::Working) => Some(("工作中", theme::WORKING, false)),
        Some(Activity::Waiting) => Some(("等待输入", theme::WAITING, false)),
        Some(Activity::Idle) => Some(("空闲", theme::IDLE, true)),
        Some(Activity::Permission) => Some(("等待授权", theme::APPROVAL, false)),
        Some(Activity::Running) => Some(("运行中", theme::RUNNING, false)),
        Some(Activity::Exited) => Some(("已退出", theme::EXITED, false)),
        None => None,
    }
}

fn host_status_color(state: Option<HostState>) -> u32 {
    match state {
        Some(HostState::Connected) => theme::WAITING,
        Some(HostState::Connecting | HostState::Waiting) => theme::WORKING,
        Some(HostState::VersionMismatch | HostState::LegacyDaemon | HostState::MissingBinary) => {
            theme::APPROVAL
        }
        Some(HostState::Stopped) | None => theme::FAINT,
    }
}

pub fn render(
    state: &crate::state::AppState,
    _window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let sections = host_sections_model(state);
    let show_host_headers = !state.hosts.is_empty();
    let total_count: usize = sections.iter().map(|s| s.count).sum();
    let now = Instant::now();

    let mut body = div().flex().flex_col().gap(px(4.0));

    body = body.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .px(px(8.0))
            .pt(px(6.0))
            .pb(px(2.0))
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::color(theme::FAINT))
                    .child(format!("会话（{total_count}）")),
            )
            .child(
                div()
                    .id("add-remote-host-btn")
                    .ml_auto()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(theme::color(theme::LINE))
                    .text_size(px(10.5))
                    .text_color(theme::color(theme::DIM))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.open_add_host_dialog(cx)))
                    .child("+ 远程主机"),
            ),
    );

    for (sec_idx, section) in sections.into_iter().enumerate() {
        let armed = state
            .clear_recent_armed
            .as_ref()
            .is_some_and(|(h, until)| h == &section.host_id && *until > now);
        body = render_host_section(
            body,
            sec_idx,
            section,
            show_host_headers,
            armed,
            &state.files,
            cx,
        );
    }

    let err_banner = match (&state.connection, &state.last_error) {
        (ConnectionState::Reconnecting(msg), _) => Some(msg.clone()),
        (_, Some(msg)) => Some(msg.clone()),
        _ => None,
    };

    div()
        .flex()
        .flex_col()
        .w(px(theme::SIDEBAR_WIDTH))
        .h_full()
        .bg(theme::color(theme::BG))
        .border_r_1()
        .border_color(theme::color(theme::EDGE))
        .child(
            div()
                .id("sidebar-scroll-area")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(8.0))
                .py(px(6.0))
                .child(body),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(12.0))
                .border_t_1()
                .border_color(theme::color(theme::EDGE))
                .when_some(err_banner, |el, msg| {
                    el.child(
                        div()
                            .px(px(8.0))
                            .py(px(6.0))
                            .rounded(px(6.0))
                            .bg(theme::danger_tint())
                            .text_size(px(12.0))
                            .text_color(theme::color(theme::APPROVAL))
                            .child(msg),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_x(px(8.0))
                        .gap_y(px(6.0))
                        .child(shortcut_button(
                            "new-shell-btn",
                            "Ctrl+Shift+N",
                            "新建 Shell",
                            cx.listener(|this, _, _, cx| this.new_shell(cx)),
                        ))
                        .child(shortcut_button(
                            "toggle-history-btn",
                            "Ctrl+Shift+H",
                            "记录",
                            cx.listener(|this, _, _, cx| this.toggle_history(cx)),
                        )),
                ),
        )
        .into_any_element()
}

fn render_host_section(
    mut body: gpui::Div,
    sec_idx: usize,
    section: HostSidebarSection,
    show_host_headers: bool,
    armed: bool,
    files: &crate::files::FileBrowser,
    cx: &mut Context<TarmacAppView>,
) -> gpui::Div {
    let host_id = section.host_id.clone();

    if show_host_headers {
        let mut hdr = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .pt(px(if sec_idx == 0 { 4.0 } else { 10.0 }))
            .pb(px(2.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::color(theme::DIM))
                    .child(
                        if section.address.is_empty() || section.address == section.title {
                            section.title.clone()
                        } else {
                            format!("{} · {}", section.title, section.address)
                        },
                    ),
            );

        if let Some(status) = section.status_label {
            hdr = hdr.child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme::color(host_status_color(section.host_state)))
                    .child(status),
            );
        }

        if section.is_local {
            let hid = host_id.clone();
            hdr = hdr.child(mini_action(
                ("host-new-shell", sec_idx),
                "+ 新建",
                cx.listener(move |this, _, _, cx| this.new_shell_on_host(hid.clone(), cx)),
            ));
        } else {
            if section.host_state == Some(HostState::Connected) {
                let hid = host_id.clone();
                hdr = hdr.child(mini_action(
                    ("host-new-shell", sec_idx),
                    "+",
                    cx.listener(move |this, _, _, cx| this.new_shell_on_host(hid.clone(), cx)),
                ));
            }
            if section.can_push {
                let hid = host_id.clone();
                hdr = hdr.child(mini_action(
                    ("host-push", sec_idx),
                    "推送",
                    cx.listener(move |this, _, _, cx| this.open_push_prompt(hid.clone(), cx)),
                ));
            }
            if matches!(
                section.host_state,
                Some(HostState::Connected | HostState::Waiting | HostState::Connecting)
            ) {
                let hid = host_id.clone();
                hdr = hdr.child(mini_action(
                    ("host-disc", sec_idx),
                    "断开",
                    cx.listener(move |this, _, _, cx| this.disconnect_host(hid.clone(), cx)),
                ));
            } else {
                let hid = host_id.clone();
                hdr = hdr.child(mini_action(
                    ("host-reconn", sec_idx),
                    "重连",
                    cx.listener(move |this, _, _, cx| this.reconnect_host(hid.clone(), cx)),
                ));
            }
            let hid_edit = host_id.clone();
            hdr = hdr.child(mini_action(
                ("host-edit", sec_idx),
                "编",
                cx.listener(move |this, _, _, cx| this.open_edit_host_dialog(hid_edit.clone(), cx)),
            ));
            let hid_rm = host_id.clone();
            hdr = hdr.child(mini_action(
                ("host-rm", sec_idx),
                "删",
                cx.listener(move |this, _, _, cx| this.open_remove_host_prompt(hid_rm.clone(), cx)),
            ));
        }
        body = body.child(hdr);

        if let Some(err) = section.error
            && section.host_state != Some(HostState::Connected)
        {
            body = body.child(
                div()
                    .px(px(8.0))
                    .text_size(px(10.5))
                    .text_color(theme::color(theme::FAINT))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(err),
            );
        }
    }

    if section.groups.is_empty() && section.restorable.is_empty() {
        if !section.is_local
            && section.host_state == Some(HostState::Connected)
            && section.recent.is_empty()
        {
            let hid = host_id.clone();
            body = body.child(
                div()
                    .id(("remote-empty-create", sec_idx))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .text_size(px(12.0))
                    .text_color(theme::color(theme::ACCENT))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.new_shell_on_host(hid.clone(), cx);
                    }))
                    .child("暂无会话 · 新建 Shell"),
            );
        } else if !show_host_headers {
            body = body.child(
                div()
                    .px(px(8.0))
                    .py(px(8.0))
                    .text_size(px(12.0))
                    .text_color(theme::color(theme::FAINT))
                    .child("暂无运行中的会话"),
            );
        }
    } else {
        for (g_idx, group) in section.groups.into_iter().enumerate() {
            let collapse_key = remote_id(&host_id, &group.path);
            let chev = if group.collapsed { "▸" } else { "▾" };
            let row_key = sec_idx * 1000 + g_idx;
            let project = crate::files::ProjectKey::new(host_id.clone(), group.path.clone());
            let files_open = files.is_open(&project);
            let files_showing = files.showing.as_ref() == Some(&project);
            let hover_group = gpui::SharedString::from(format!("project-row-{row_key}"));
            let (click_host, click_root) = (host_id.clone(), group.path.clone());
            let (menu_host, menu_root) = (host_id.clone(), group.path.clone());
            let (button_host, button_root) = (host_id.clone(), group.path.clone());
            let mut group_el = div().flex().flex_col().child(
                div()
                    .id(("group-row", row_key))
                    .group(hover_group.clone())
                    .relative()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .when(files_showing, |el| el.bg(theme::accent_tint()))
                    .hover(|s| s.bg(theme::color(theme::RAISE)))
                    // Single click folds; a double click undoes that fold and opens the
                    // project's files (spec section 15.1).
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            // The second click of a double click undoes the first one's fold.
                            this.toggle_group(collapse_key.clone(), cx);
                            if event.click_count() >= 2 {
                                this.open_project_files(
                                    click_host.clone(),
                                    click_root.clone(),
                                    window,
                                    cx,
                                );
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                            this.open_project_menu(
                                ProjectMenuKind::Files,
                                menu_host.clone(),
                                menu_root.clone(),
                                event.position,
                                cx,
                            );
                        }),
                    )
                    .when(files_showing, |el| {
                        el.child(
                            div()
                                .absolute()
                                .left(px(-9.0))
                                .top(px(6.0))
                                .bottom(px(6.0))
                                .w(px(2.0))
                                .rounded(px(2.0))
                                .bg(theme::color(theme::ACCENT)),
                        )
                    })
                    .child(
                        div()
                            .w(px(12.0))
                            .text_size(px(11.0))
                            .text_color(theme::color(theme::FAINT))
                            .child(chev),
                    )
                    .when(files_open, |el| {
                        el.child(
                            svg()
                                .path(icons::FOLDER_OPEN)
                                .size(px(14.0))
                                .flex_shrink_0()
                                .text_color(theme::color(theme::ACCENT)),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_size(px(13.0))
                            .text_color(theme::color(theme::TEXT))
                            .child(group.name),
                    )
                    .when(!group.branch.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .min_w_0()
                                .max_w(px(120.0))
                                .child(
                                    svg()
                                        .path(icons::BRANCH)
                                        .size(px(12.0))
                                        .flex_shrink_0()
                                        .text_color(theme::color(theme::BRANCH)),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .font_family(theme::FONT_MONO)
                                        .text_size(px(11.5))
                                        .text_color(theme::color(theme::BRANCH))
                                        .child(group.branch),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id(("group-files", row_key))
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(22.0))
                            .flex_shrink_0()
                            .rounded(px(5.0))
                            .opacity(0.0)
                            .group_hover(hover_group, |s| s.opacity(1.0))
                            .hover(|s| s.bg(theme::color(theme::LINE)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_project_files(
                                    button_host.clone(),
                                    button_root.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                svg()
                                    .path(icons::FOLDER_OPEN)
                                    .size(px(14.0))
                                    .text_color(theme::color(theme::DIM)),
                            ),
                    ),
            );

            if !group.collapsed {
                let mut rows_col = div()
                    .flex()
                    .flex_col()
                    .ml(px(15.0))
                    .pl(px(10.0))
                    .border_l_1()
                    .border_color(theme::color(theme::LINE));

                for (s_idx, row) in group.sessions.into_iter().enumerate() {
                    let sid = row.session_id.clone();
                    let sid_close = row.session_id.clone();
                    let iid_close = row.instance_id.clone();
                    let bcolor = if row.unknown_state {
                        theme::EXITED
                    } else {
                        brand_color(row.brand)
                    };
                    let mut badge_bg = theme::color(bcolor);
                    badge_bg.a = 0.13;
                    let item_id = sec_idx * 100_000 + g_idx * 1000 + s_idx;

                    let mut row_el = div()
                        .id(("sess-row", item_id))
                        .relative()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .mt(px(2.0))
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .when(row.active, |el| el.bg(theme::accent_tint()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_session(sid.clone(), cx);
                        }))
                        .when(row.active, |el| {
                            el.child(
                                div()
                                    .absolute()
                                    .left(px(-11.0))
                                    .top(px(7.0))
                                    .bottom(px(7.0))
                                    .w(px(2.0))
                                    .rounded(px(2.0))
                                    .bg(theme::color(theme::ACCENT)),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(icons::brand_badge(
                                    row.brand,
                                    bcolor,
                                    badge_bg,
                                    row.unknown_state,
                                ))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_size(px(13.0))
                                        .text_color(theme::color(bcolor))
                                        .child(row.name),
                                )
                                .when_some(
                                    activity_meta(row.activity, row.unknown_state),
                                    |el, (label, dot_col, hollow)| {
                                        let dot = if hollow {
                                            div()
                                                .w(px(7.0))
                                                .h(px(7.0))
                                                .rounded(px(4.0))
                                                .border_1()
                                                .border_color(theme::color(dot_col))
                                        } else {
                                            div()
                                                .w(px(7.0))
                                                .h(px(7.0))
                                                .rounded(px(4.0))
                                                .bg(theme::color(dot_col))
                                        };
                                        el.child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(4.0))
                                                .child(dot)
                                                .child(
                                                    div()
                                                        .text_size(px(11.5))
                                                        .text_color(theme::color(theme::DIM))
                                                        .child(label),
                                                ),
                                        )
                                    },
                                )
                                .when(!row.unknown_state && row.unread > 0, |el| {
                                    el.child(
                                        div()
                                            .ml_auto()
                                            .px(px(6.0))
                                            .rounded(px(9.0))
                                            .bg(theme::working_tint())
                                            .font_family(theme::FONT_MONO)
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_size(px(11.0))
                                            .text_color(theme::color(theme::WORKING))
                                            .child(row.unread.to_string()),
                                    )
                                })
                                .when(!row.unknown_state, |el| {
                                    el.child(
                                        div()
                                            .id(("close-sess", item_id))
                                            .when(row.unread == 0, |el| el.ml_auto())
                                            .px(px(4.0))
                                            .rounded(px(4.0))
                                            .text_size(px(11.5))
                                            .text_color(theme::color(theme::FAINT))
                                            .cursor_pointer()
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.close_session(
                                                    sid_close.clone(),
                                                    iid_close.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child("×"),
                                    )
                                }),
                        );

                    if !row.preview.is_empty() {
                        row_el = row_el.child(
                            div()
                                .ml(px(24.0))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_size(px(12.0))
                                .text_color(theme::color(if row.unknown_state {
                                    theme::EXITED
                                } else if row.hint {
                                    theme::APPROVAL
                                } else {
                                    0xc4c9ce
                                }))
                                .child(row.preview),
                        );
                    }
                    rows_col = rows_col.child(row_el);
                }
                group_el = group_el.child(rows_col);
            }
            body = body.child(group_el);
        }
    }

    if !section.restorable.is_empty() {
        body = body.child(
            div()
                .px(px(8.0))
                .pt(px(10.0))
                .pb(px(4.0))
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::color(theme::FAINT))
                .child("上次会话（可恢复）"),
        );
        for (idx, row) in section.restorable.into_iter().enumerate() {
            let sid_sel = row.session_id.clone();
            let sid_rm = row.session_id.clone();
            let iid_rm = row.instance_id.clone();
            let bcolor = brand_color(row.brand);
            let badge_bg = if row.active {
                theme::brand_tint(bcolor)
            } else {
                theme::color(theme::RAISE)
            };
            let (subtitle, sub_color) = match &row.decision {
                RestoreDecision::CanResume { brand_label, .. } => {
                    (format!("可续接 {brand_label}"), theme::ACCENT)
                }
                RestoreDecision::ShellOnly { .. } => ("仅可新建 Shell".to_owned(), theme::DIM),
                RestoreDecision::DirMissing { .. } => {
                    ("原目录已不存在".to_owned(), theme::APPROVAL)
                }
            };
            body = body.child(
                div()
                    .id(("restore-row", sec_idx * 1000 + idx))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(if row.active {
                        theme::color(theme::RAISE)
                    } else {
                        gpui::transparent_black()
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_session(sid_sel.clone(), cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(icons::brand_badge(row.brand, bcolor, badge_bg, false))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(px(12.5))
                                    .text_color(theme::color(theme::TEXT))
                                    .child(row.project_name),
                            )
                            .child(
                                div()
                                    .id(("dismiss-restore", sec_idx * 1000 + idx))
                                    .px(px(4.0))
                                    .rounded(px(4.0))
                                    .text_size(px(11.5))
                                    .text_color(theme::color(theme::FAINT))
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.close_session(sid_rm.clone(), iid_rm.clone(), cx);
                                    }))
                                    .child("×"),
                            ),
                    )
                    .child(
                        div()
                            .ml(px(24.0))
                            .text_size(px(11.0))
                            .text_color(theme::color(sub_color))
                            .child(subtitle),
                    ),
            );
        }
    }

    if !section.recent.is_empty() {
        let hid_clear = host_id.clone();
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .px(px(8.0))
                .pt(px(10.0))
                .pb(px(4.0))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::color(theme::FAINT))
                        .child("历史项目"),
                )
                .child(
                    div()
                        .id(("clear-recent-btn", sec_idx))
                        .ml_auto()
                        .px(px(4.0))
                        .rounded(px(4.0))
                        .text_size(px(11.5))
                        .text_color(theme::color(if armed {
                            theme::APPROVAL
                        } else {
                            theme::FAINT
                        }))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.click_clear_recent(hid_clear.clone(), cx);
                        }))
                        .child(if armed { "确认清除" } else { "清除" }),
                ),
        );

        for (r_idx, recent) in section.recent.into_iter().enumerate() {
            let (click_host, click_root) = (host_id.clone(), recent.path.clone());
            let (menu_host, menu_root) = (host_id.clone(), recent.path);
            body = body.child(
                div()
                    .id(("recent-proj", sec_idx * 100 + r_idx))
                    .flex()
                    .flex_row()
                    .items_center()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::color(theme::RAISE)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_shell_in(click_host.clone(), click_root.clone(), cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                            this.open_project_menu(
                                ProjectMenuKind::History,
                                menu_host.clone(),
                                menu_root.clone(),
                                event.position,
                                cx,
                            );
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(13.0))
                            .text_color(theme::color(0xc4c9ce))
                            .child(recent.name),
                    ),
            );
        }
    }

    body
}

fn mini_action(
    id: (&'static str, usize),
    label: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px(px(4.0))
        .py(px(1.0))
        .rounded(px(4.0))
        .border_1()
        .border_color(theme::color(theme::LINE))
        .text_size(px(10.0))
        .text_color(theme::color(theme::DIM))
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

fn shortcut_button(
    id: &'static str,
    keys_label: &'static str,
    title: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .cursor_pointer()
        .on_click(on_click)
        .child(
            div()
                .px(px(4.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(theme::color(theme::RAISE))
                .border_1()
                .border_color(theme::color(theme::LINE))
                .font_family(theme::FONT_MONO)
                .text_size(px(10.0))
                .text_color(theme::color(theme::TEXT))
                .child(keys_label),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme::color(theme::DIM))
                .child(title),
        )
        .into_any_element()
}
