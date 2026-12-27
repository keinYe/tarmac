//! Left sidebar view (`docs/app-rust-spec.md` §10.2 & §10.4):
//! Apple-style multi-host session tree, dual hover action icons (Git history + Files window),
//! 10 px rounded active session rows with Context watermark bar & reasoning effort tag, and a
//! single unified "历史项目" section at the bottom merging local and remote recent projects.

pub(crate) mod icons;
pub mod model;
pub mod projects;

use std::collections::HashSet;
use std::time::Instant;

use gpui::{AnyElement, Context, Hsla, MouseButton, Window, div, prelude::*, px, svg};
use tarmac_proto::Activity;

use crate::app::TarmacAppView;
use crate::files::ProjectKey;
use crate::remote::config::remote_id;
use crate::remote::hosts::HostState;
use crate::state::{AppState, ConnectionState, ProjectMenuKind};
use crate::theme::{self, ThemePalette, with_alpha};
use crate::widgets::bars::{capsule_bar, effort_color};
use crate::widgets::chrome::text_tooltip;
use crate::widgets::context_color;
use model::{
    Brand, HostSidebarSection, RestoreDecision, SidebarGroup, UnifiedRecentProject, base_name,
    host_sections_model, unified_recent_projects,
};

fn brand_hex(brand: Brand, palette: &ThemePalette) -> (u32, Hsla) {
    match brand {
        Brand::Claude => (theme::CLAUDE, palette.brand_claude),
        Brand::Codex => (
            if palette.mode.is_dark() {
                theme::CODEX
            } else {
                0x4b5563
            },
            palette.brand_codex,
        ),
        Brand::Kimi => (theme::KIMI, palette.brand_kimi),
        Brand::Agy => (theme::AGY, palette.brand_agy),
        Brand::Shell => (theme::SHELL, palette.brand_shell),
    }
}

fn activity_meta(
    activity: Option<Activity>,
    unknown: bool,
    palette: &ThemePalette,
) -> Option<(&'static str, Hsla, bool)> {
    if unknown {
        return Some(("状态未知", palette.text_tertiary, true));
    }
    match activity {
        Some(Activity::Working) => Some(("工作中", palette.sys_orange, false)),
        Some(Activity::Waiting) => Some(("等待输入", palette.sys_green, false)),
        Some(Activity::Idle) => Some(("空闲", palette.text_tertiary, true)),
        Some(Activity::Permission) => Some(("等待授权", palette.sys_red, false)),
        Some(Activity::Running) => Some(("运行中", palette.text_secondary, false)),
        Some(Activity::Exited) => Some(("已退出", palette.text_tertiary, false)),
        None => None,
    }
}

fn host_status_color(state: Option<HostState>, palette: &ThemePalette) -> Hsla {
    match state {
        Some(HostState::Connected) => palette.sys_green,
        Some(HostState::Connecting | HostState::Waiting) => palette.sys_orange,
        Some(HostState::VersionMismatch | HostState::LegacyDaemon | HostState::MissingBinary) => {
            palette.sys_red
        }
        Some(HostState::Stopped) | None => palette.text_tertiary,
    }
}

pub fn render(
    state: &crate::state::AppState,
    git_open: &HashSet<ProjectKey>,
    _window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let palette = state.palette();
    let sections = host_sections_model(state);
    let unified_recent = unified_recent_projects(state);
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
            .pb(px(4.0))
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.text_tertiary)
                    .child(format!("会话（{total_count}）")),
            )
            .child(
                div()
                    .id("add-remote-host-btn")
                    .ml_auto()
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(999.0))
                    .bg(palette.pill_bg)
                    .border_1()
                    .border_color(palette.pill_border)
                    .text_size(px(10.5))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(palette.text_secondary)
                    .cursor_pointer()
                    .hover({
                        let h = palette.fill_active;
                        let fg = palette.text_primary;
                        move |s| s.bg(h).text_color(fg)
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.open_add_host_dialog(cx)))
                    .child("+ 远程主机"),
            ),
    );

    for (sec_idx, section) in sections.into_iter().enumerate() {
        body = render_host_section(
            body,
            sec_idx,
            section,
            show_host_headers,
            state,
            git_open,
            &palette,
            cx,
        );
    }

    if !unified_recent.is_empty() {
        let clear_armed = state
            .clear_recent_armed
            .as_ref()
            .is_some_and(|(h, until)| h == "__all__" && *until > now);
        body = render_unified_recent(body, unified_recent, clear_armed, &palette, cx);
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
        .bg(palette.sidebar_bg)
        .border_r_1()
        .border_color(palette.hairline)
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
                .py(px(10.0))
                .border_t_1()
                .border_color(palette.hairline)
                .when_some(err_banner, |el, msg| {
                    el.child(
                        div()
                            .px(px(8.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(palette.sys_red_soft)
                            .text_size(px(11.5))
                            .text_color(palette.sys_red)
                            .child(msg),
                    )
                })
                .child({
                    let hover_bg = with_alpha(palette.sys_blue, 0.88);
                    div()
                        .id("new-shell-btn")
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .w_full()
                        .h(px(32.0))
                        .px(px(10.0))
                        .rounded(px(9.0))
                        .bg(palette.sys_blue)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(|this, _, _, cx| this.new_shell(cx)))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::color(0xffffff))
                                .child("+ 新建 Shell"),
                        )
                        .child(
                            div()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(4.5))
                                .bg(with_alpha(theme::color(0xffffff), 0.18))
                                .font_family(theme::FONT_MONO)
                                .text_size(px(10.0))
                                .text_color(with_alpha(theme::color(0xffffff), 0.92))
                                .child("Ctrl+Shift+N"),
                        )
                }),
        )
        .into_any_element()
}

/// One project with its sessions, and its linked worktrees below them (section 15.10).
#[allow(clippy::too_many_arguments)]
fn render_group(
    group: SidebarGroup,
    host_id: &str,
    next_idx: &mut usize,
    nested: bool,
    state: &AppState,
    git_open: &HashSet<ProjectKey>,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> gpui::Div {
    let host_id = host_id.to_owned();
    let row_key = *next_idx;
    *next_idx += 1;
    let collapse_key = remote_id(&host_id, &group.path);
    let chev = if group.collapsed { "▸" } else { "▾" };
    let project = ProjectKey::new(host_id.clone(), group.path.clone());
    let files_open = state.files.open_windows.contains(&project);
    let git_win_open = git_open.contains(&project);
    let hover_group = gpui::SharedString::from(format!("project-row-{row_key}"));
    let (click_host, click_root) = (host_id.clone(), group.path.clone());
    let (menu_host, menu_root) = (host_id.clone(), group.path.clone());
    let (git_host, git_root) = (host_id.clone(), group.path.clone());
    let (files_host, files_root) = (host_id.clone(), group.path.clone());

    let row_hover = palette.fill_hover;
    let icon_hover = palette.fill_active;
    let git_fg = if git_win_open {
        palette.sys_mint
    } else {
        palette.text_secondary
    };
    let files_fg = if files_open {
        palette.sys_blue
    } else {
        palette.text_secondary
    };
    let icon_hover_fg = palette.text_primary;

    let hint = match &group.worktree_of {
        Some(main) => format!("{} · {} 的 Git worktree", group.path, base_name(main)),
        None => group.path.clone(),
    };
    let (changes_host, changes_root) = (host_id.clone(), group.path.clone());
    let (menu_sess_host, menu_sess_root) = (host_id.clone(), group.path.clone());

    let mut group_el = div()
        .flex()
        .flex_col()
        .when(nested, |el| {
            el.mt(px(3.0))
                .mb(px(2.0))
                .ml(px(13.0))
                .pl(px(3.0))
                .border_l_1()
                .border_color(palette.hairline_strong)
        })
        .child(
            div()
                .id(("group-row", row_key))
                .group(hover_group.clone())
                .relative()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .px(px(8.0))
                .py(px(4.5))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(row_hover))
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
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
                .child(
                    div()
                        .w(px(11.0))
                        .text_size(px(10.5))
                        .text_color(palette.text_tertiary)
                        .child(chev),
                )
                .when(!nested, |el| {
                    el.child(
                        svg()
                            .path(if files_open {
                                icons::FOLDER_OPEN
                            } else {
                                icons::FOLDER
                            })
                            .size(px(13.5))
                            .flex_shrink_0()
                            .text_color(palette.sys_blue),
                    )
                })
                .child(
                    div()
                        .id(("group-name", row_key))
                        .tooltip(text_tooltip(hint, palette))
                        .flex_1()
                        .min_w(px(64.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_size(px(12.5))
                        .text_color(palette.text_primary)
                        .child(group.name),
                )
                .when(!group.branch.is_empty(), |el| {
                    el.child(
                        div()
                            .id(("group-branch", row_key))
                            .tooltip(text_tooltip(group.branch.clone(), palette))
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .min_w_0()
                            .max_w(px(76.0))
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(5.0))
                            .bg(palette.pill_bg)
                            .child(
                                svg()
                                    .path(icons::BRANCH)
                                    .size(px(11.0))
                                    .flex_shrink_0()
                                    .text_color(palette.text_tertiary),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .font_family(theme::FONT_MONO)
                                    .text_size(px(10.5))
                                    .text_color(palette.text_secondary)
                                    .child(group.branch),
                            ),
                    )
                })
                .when(group.worktree_of.is_some(), |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(palette.sys_mint_soft)
                            .text_size(px(9.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(palette.sys_mint)
                            .child("worktree"),
                    )
                })
                .when_some(group.changes, |el, changes| {
                    let (solid, on_solid) = (palette.sys_orange, theme::color(0xffffff));
                    el.child(
                        div()
                            .id(("group-changes", row_key))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .min_w(px(18.0))
                            .h(px(17.0))
                            .px(px(5.0))
                            .rounded(px(999.0))
                            .bg(palette.sys_orange_soft)
                            .font_family(theme::FONT_MONO)
                            .text_size(px(10.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(palette.sys_orange)
                            .hover(move |s| s.bg(solid).text_color(on_solid))
                            .tooltip(text_tooltip(changes.hint(), palette))
                            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_project_changes(
                                    changes_host.clone(),
                                    changes_root.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .child(changes.label()),
                    )
                })
                // Dual action icons: Git History window + Project Files window
                .child(
                    div()
                        .id(("group-git", row_key))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .flex_shrink_0()
                        .rounded(px(6.0))
                        .when(git_win_open, |el| {
                            el.bg(palette.sys_mint_soft)
                                .border_1()
                                .border_color(with_alpha(palette.sys_mint, 0.34))
                                .opacity(1.0)
                        })
                        .when(!git_win_open, |el| {
                            el.opacity(0.55)
                                .group_hover(hover_group.clone(), |s| s.opacity(1.0))
                                .hover(move |s| s.bg(icon_hover).text_color(icon_hover_fg))
                        })
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_git_history(git_host.clone(), git_root.clone(), window, cx);
                        }))
                        .child(svg().path(icons::BRANCH).size(px(13.0)).text_color(git_fg)),
                )
                .child(
                    div()
                        .id(("group-files", row_key))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .flex_shrink_0()
                        .rounded(px(6.0))
                        .when(files_open, |el| {
                            el.bg(palette.sys_blue_soft)
                                .border_1()
                                .border_color(with_alpha(palette.sys_blue, 0.34))
                                .opacity(1.0)
                        })
                        .when(!files_open, |el| {
                            el.opacity(0.55)
                                .group_hover(hover_group, |s| s.opacity(1.0))
                                .hover(move |s| s.bg(icon_hover).text_color(icon_hover_fg))
                        })
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_project_files(
                                files_host.clone(),
                                files_root.clone(),
                                window,
                                cx,
                            );
                        }))
                        .child(
                            svg()
                                .path(icons::EXTERNAL_WINDOW)
                                .size(px(12.5))
                                .text_color(files_fg),
                        ),
                ),
        );

    if !group.collapsed {
        let mut rows_col = div()
            .flex()
            .flex_col()
            .ml(px(13.0))
            .pl(px(9.0))
            .border_l_1()
            .border_color(palette.hairline);

        for (s_idx, row) in group.sessions.into_iter().enumerate() {
            let sid = row.session_id.clone();
            let sid_close = row.session_id.clone();
            let iid_close = row.instance_id.clone();
            let (bhex, bhsla) = if row.unknown_state {
                (theme::EXITED, palette.text_tertiary)
            } else {
                brand_hex(row.brand, palette)
            };
            let badge_bg = with_alpha(bhsla, 0.14);
            let item_id = row_key * 1000 + s_idx;
            let sess_hover = palette.fill_hover;
            let menu_kind = ProjectMenuKind::Session {
                session_id: row.session_id.clone(),
                instance_id: row.instance_id.clone(),
            };
            let menu_open = state
                .project_menu
                .as_ref()
                .is_some_and(|menu| menu.kind == menu_kind);
            let (menu_host, menu_root) = (menu_sess_host.clone(), menu_sess_root.clone());

            let mut row_el = div()
                .id(("sess-row", item_id))
                .relative()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .mt(px(2.0))
                .px(px(8.0))
                .py(px(6.5))
                .rounded(px(10.0))
                .cursor_pointer()
                .when(row.active, |el| {
                    el.bg(palette.sys_blue_soft)
                        .border_1()
                        .border_color(with_alpha(palette.sys_blue, 0.28))
                })
                .when(!row.active, |el| el.hover(move |s| s.bg(sess_hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_session(sid.clone(), cx);
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                        this.open_project_menu(
                            menu_kind.clone(),
                            menu_host.clone(),
                            menu_root.clone(),
                            event.position,
                            cx,
                        );
                    }),
                )
                // Drawn over the row, so that opening the menu does not move its content.
                .when(menu_open, |el| {
                    el.child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(palette.sys_blue),
                    )
                })
                .when(row.active, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left(px(-10.0))
                            .top(px(8.0))
                            .bottom(px(8.0))
                            .w(px(2.5))
                            .rounded(px(2.0))
                            .bg(palette.sys_blue),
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
                            bhex,
                            badge_bg,
                            row.unknown_state,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_size(px(12.5))
                                .text_color(bhsla)
                                .child(row.name),
                        )
                        .when_some(
                            activity_meta(row.activity, row.unknown_state, palette),
                            |el, (label, dot_col, hollow)| {
                                let is_perm = !row.unknown_state
                                    && row.activity == Some(Activity::Permission);
                                let dot = if hollow {
                                    div()
                                        .w(px(7.0))
                                        .h(px(7.0))
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(dot_col)
                                } else {
                                    div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(dot_col)
                                };
                                if is_perm {
                                    el.child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.0))
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded(px(999.0))
                                            .bg(palette.sys_red_soft)
                                            .child(dot)
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(palette.sys_red)
                                                    .child(label),
                                            ),
                                    )
                                } else {
                                    el.child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.0))
                                            .child(dot)
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(palette.text_secondary)
                                                    .child(label),
                                            ),
                                    )
                                }
                            },
                        )
                        .when(!row.unknown_state && row.unread > 0, |el| {
                            el.child(
                                div()
                                    .ml_auto()
                                    .min_w(px(18.0))
                                    .px(px(5.5))
                                    .py(px(0.5))
                                    .rounded(px(999.0))
                                    .bg(palette.sys_blue)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family(theme::FONT_MONO)
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_size(px(10.0))
                                    .text_color(theme::color(0xffffff))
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
                                    .text_color(palette.text_tertiary)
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
                        .text_size(px(11.5))
                        .text_color(if row.unknown_state {
                            palette.text_tertiary
                        } else if row.hint {
                            palette.sys_red
                        } else {
                            palette.text_secondary
                        })
                        .child(row.preview),
                );
            }

            // Bottom micro-bar: Context watermark bar + reasoning effort short badge
            if !row.unknown_state && (row.context_label.is_some() || row.reasoning_effort.is_some())
            {
                let mut micro = div()
                    .ml(px(24.0))
                    .pt(px(2.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0));
                if let Some(lbl) = row.context_label {
                    let bar_pct = row.context_percent.map(f64::from);
                    let col = context_color(bar_pct, palette);
                    micro = micro
                        .child(div().flex_1().min_w(px(36.0)).child(capsule_bar(
                            None,
                            3.5,
                            bar_pct.unwrap_or(28.0),
                            col,
                            palette.ring_track,
                        )))
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(theme::FONT_MONO)
                                .text_size(px(10.0))
                                .text_color(if row.context_danger {
                                    palette.sys_red
                                } else {
                                    palette.text_tertiary
                                })
                                .child(lbl),
                        );
                }
                if let Some(effort) = row.reasoning_effort {
                    let ecol = effort_color(effort, palette);
                    micro = micro.child(
                        div()
                            .ml_auto()
                            .px(px(5.0))
                            .py(px(0.5))
                            .rounded(px(4.0))
                            .bg(with_alpha(ecol, 0.16))
                            .font_family(theme::FONT_MONO)
                            .text_size(px(9.5))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(ecol)
                            .child(effort.short_label()),
                    );
                }
                row_el = row_el.child(micro);
            }

            rows_col = rows_col.child(row_el);
        }
        group_el = group_el.child(rows_col);
        for worktree in group.worktrees {
            group_el = group_el.child(render_group(
                worktree, &host_id, next_idx, true, state, git_open, palette, cx,
            ));
        }
    }
    group_el
}

#[allow(clippy::too_many_arguments)]
fn render_host_section(
    mut body: gpui::Div,
    sec_idx: usize,
    section: HostSidebarSection,
    show_host_headers: bool,
    state: &AppState,
    git_open: &HashSet<ProjectKey>,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> gpui::Div {
    let host_id = section.host_id.clone();

    if show_host_headers {
        let host_group = gpui::SharedString::from(format!("host-hdr-{sec_idx}"));
        let mut hdr = div()
            .id(("host-header", sec_idx))
            .group(host_group.clone())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .px(px(8.0))
            .pt(px(if sec_idx == 0 { 4.0 } else { 10.0 }))
            .pb(px(3.0))
            .child(
                div()
                    .w(px(6.0))
                    .h(px(6.0))
                    .rounded(px(3.0))
                    .bg(if section.is_local {
                        palette.sys_blue
                    } else {
                        host_status_color(section.host_state, palette)
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.text_secondary)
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
                    .text_size(px(10.0))
                    .text_color(host_status_color(section.host_state, palette))
                    .child(status),
            );
        }

        if section.is_local {
            let hid = host_id.clone();
            hdr = hdr.child(mini_action(
                ("host-new-shell", sec_idx),
                "+",
                palette,
                cx.listener(move |this, _, _, cx| this.new_shell_on_host(hid.clone(), cx)),
            ));
        } else {
            let mut actions = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(3.0))
                .opacity(0.75)
                .group_hover(host_group, |s| s.opacity(1.0));
            if section.host_state == Some(HostState::Connected) {
                let hid = host_id.clone();
                actions = actions.child(mini_action(
                    ("host-new-shell", sec_idx),
                    "+",
                    palette,
                    cx.listener(move |this, _, _, cx| this.new_shell_on_host(hid.clone(), cx)),
                ));
            }
            if section.can_push {
                let hid = host_id.clone();
                actions = actions.child(mini_action(
                    ("host-push", sec_idx),
                    "推",
                    palette,
                    cx.listener(move |this, _, _, cx| this.open_push_prompt(hid.clone(), cx)),
                ));
            }
            if matches!(
                section.host_state,
                Some(HostState::Connected | HostState::Waiting | HostState::Connecting)
            ) {
                let hid = host_id.clone();
                actions = actions.child(mini_action(
                    ("host-disc", sec_idx),
                    "断",
                    palette,
                    cx.listener(move |this, _, _, cx| this.disconnect_host(hid.clone(), cx)),
                ));
            } else {
                let hid = host_id.clone();
                actions = actions.child(mini_action(
                    ("host-reconn", sec_idx),
                    "连",
                    palette,
                    cx.listener(move |this, _, _, cx| this.reconnect_host(hid.clone(), cx)),
                ));
            }
            let hid_edit = host_id.clone();
            actions = actions.child(mini_action(
                ("host-edit", sec_idx),
                "编",
                palette,
                cx.listener(move |this, _, _, cx| this.open_edit_host_dialog(hid_edit.clone(), cx)),
            ));
            let hid_rm = host_id.clone();
            actions = actions.child(mini_action(
                ("host-rm", sec_idx),
                "删",
                palette,
                cx.listener(move |this, _, _, cx| this.open_remove_host_prompt(hid_rm.clone(), cx)),
            ));
            hdr = hdr.child(actions);
        }
        body = body.child(hdr);

        if let Some(err) = section.error
            && section.host_state != Some(HostState::Connected)
        {
            body = body.child(
                div()
                    .px(px(8.0))
                    .text_size(px(10.5))
                    .text_color(palette.text_tertiary)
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
                    .rounded(px(8.0))
                    .text_size(px(12.0))
                    .text_color(palette.sys_blue)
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
                    .text_color(palette.text_tertiary)
                    .child("暂无运行中的会话"),
            );
        }
    } else {
        let mut group_idx = sec_idx * 1000;
        for group in section.groups {
            body = body.child(render_group(
                group,
                &host_id,
                &mut group_idx,
                false,
                state,
                git_open,
                palette,
                cx,
            ));
        }
    }

    if !section.restorable.is_empty() {
        body = body.child(
            div()
                .px(px(8.0))
                .pt(px(10.0))
                .pb(px(4.0))
                .text_size(px(11.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.text_tertiary)
                .child("上次会话（可恢复）"),
        );
        for (idx, row) in section.restorable.into_iter().enumerate() {
            let sid_sel = row.session_id.clone();
            let sid_rm = row.session_id.clone();
            let iid_rm = row.instance_id.clone();
            let (bhex, bhsla) = brand_hex(row.brand, palette);
            let badge_bg = with_alpha(bhsla, 0.14);
            let (subtitle, sub_color) = match &row.decision {
                RestoreDecision::CanResume { brand_label, .. } => {
                    (format!("可续接 {brand_label}"), palette.sys_blue)
                }
                RestoreDecision::ShellOnly { .. } => {
                    ("仅可新建 Shell".to_owned(), palette.text_secondary)
                }
                RestoreDecision::DirMissing { .. } => {
                    ("原目录已不存在".to_owned(), palette.sys_red)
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
                    .rounded(px(9.0))
                    .bg(if row.active {
                        palette.fill_active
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
                            .child(icons::brand_badge(row.brand, bhex, badge_bg, false))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(px(12.5))
                                    .text_color(palette.text_primary)
                                    .child(row.project_name),
                            )
                            .child(
                                div()
                                    .id(("dismiss-restore", sec_idx * 1000 + idx))
                                    .px(px(4.0))
                                    .rounded(px(4.0))
                                    .text_size(px(11.5))
                                    .text_color(palette.text_tertiary)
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
                            .text_color(sub_color)
                            .child(subtitle),
                    ),
            );
        }
    }

    body
}

/// Renders the single bottom "历史项目" section merging local and remote projects with host
/// source pills (`本机` / online remote with green dot / offline remote greyed out).
fn render_unified_recent(
    mut body: gpui::Div,
    items: Vec<UnifiedRecentProject>,
    armed: bool,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> gpui::Div {
    body = body.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .px(px(8.0))
            .pt(px(12.0))
            .pb(px(4.0))
            .border_t_1()
            .border_color(palette.hairline)
            .mt(px(6.0))
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.text_tertiary)
                    .child("历史项目"),
            )
            .child(
                div()
                    .id("clear-recent-all-btn")
                    .ml_auto()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(5.0))
                    .text_size(px(11.0))
                    .text_color(if armed {
                        palette.sys_red
                    } else {
                        palette.text_tertiary
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.click_clear_recent("__all__".to_owned(), cx);
                    }))
                    .child(if armed { "确认清除" } else { "清除" }),
            ),
    );

    let hover_bg = palette.fill_hover;
    for (idx, item) in items.into_iter().enumerate() {
        let (click_host, click_root, click_name, online) = (
            item.host_id.clone(),
            item.path.clone(),
            item.host_name.clone(),
            item.host_online,
        );
        let (menu_host, menu_root) = (item.host_id, item.path);

        let (pill_bg, pill_fg, dot_color) = if item.is_local {
            (palette.pill_bg, palette.text_secondary, None)
        } else if item.host_online {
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

        body = body.child(
            div()
                .id(("unified-recent-proj", idx))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !online {
                        this.notify_offline_recent_host(&click_name, cx);
                    } else {
                        this.open_shell_in(click_host.clone(), click_root.clone(), cx);
                    }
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
                    svg()
                        .path(icons::FOLDER)
                        .size(px(13.0))
                        .flex_shrink_0()
                        .text_color(if item.host_online {
                            palette.text_tertiary
                        } else {
                            palette.text_quaternary
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(12.5))
                        .text_color(if item.host_online {
                            palette.text_primary
                        } else {
                            palette.text_tertiary
                        })
                        .child(item.name),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(px(999.0))
                        .bg(pill_bg)
                        .flex_shrink_0()
                        .when_some(dot_color, |el, dot| {
                            el.child(div().w(px(5.0)).h(px(5.0)).rounded(px(3.0)).bg(dot))
                        })
                        .child(
                            div()
                                .text_size(px(10.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(pill_fg)
                                .child(item.host_name),
                        ),
                ),
        );
    }

    body
}

fn mini_action(
    id: (&'static str, usize),
    label: &'static str,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let hover_bg = palette.fill_active;
    let hover_fg = palette.text_primary;
    div()
        .id(id)
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(5.0))
        .bg(palette.pill_bg)
        .border_1()
        .border_color(palette.pill_border)
        .text_size(px(10.0))
        .text_color(palette.text_secondary)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .on_click(on_click)
        .child(label)
        .into_any_element()
}
