//! Center terminal host: mounts the selected resident `TerminalPaneView` or status overlays
//! (`yielded`, 3-retry failure, exited, empty).

mod element;
mod geometry;
mod keys;
mod palette;
mod paste;
mod scroll;
mod stream;
mod view;

use gpui::{AnyElement, Context, Entity, Window, div, prelude::*, px};

use crate::app::TarmacAppView;
use crate::remote::config::split_id;
use crate::sidebar::model::{RestoreDecision, restore_decision};
use crate::state::ConnectionState;
use crate::theme;

pub use view::TerminalPaneView;

pub fn render(
    state: &crate::state::AppState,
    pane_views: &std::collections::HashMap<String, Entity<TerminalPaneView>>,
    _window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let selected = state.selected_session();
    let pane_state = selected.and_then(|s| state.panes.get(&s.session_id));

    let body = if let Some(sess) = selected {
        let sid = sess.session_id.clone();
        let iid = sess.instance_id.clone();
        let host_id = split_id(&sid).0;

        if state.is_host_disconnected(host_id) {
            let hid = host_id.to_owned();
            let host_err = state
                .host_view(host_id)
                .and_then(|h| h.error.as_deref())
                .unwrap_or("连接已断开");
            overlay_card(
                "远程连接已断开，agent 仍在远程运行（状态未知）",
                host_err,
                Some(("remote-reconnect-btn", "立即重连", true)),
                cx.listener(move |this, _, _, cx| {
                    this.reconnect_host(hid.clone(), cx);
                }),
            )
        } else if pane_state.is_some_and(|p| p.yielded) {
            overlay_card(
                "这个会话正在另一个 Tarmac 窗口中操作",
                "同一时间只允许一个窗口输入控制；点击下方按钮强制接管。",
                Some(("takeover-btn", "在这里继续", true)),
                cx.listener(move |this, _, _, cx| {
                    this.takeover_session(sid.clone(), iid.clone(), cx);
                }),
            )
        } else if let Some(msg) = pane_state.filter(|p| p.blocked).map(|p| {
            p.last_error
                .clone()
                .unwrap_or_else(|| "会话恢复多次失败".to_owned())
        }) {
            overlay_card(
                "终端恢复失败已停止自动重连",
                &msg,
                Some(("retry-pane-btn", "点击重试", true)),
                cx.listener(move |this, _, _, cx| {
                    this.manual_retry_session(sid.clone(), iid.clone(), cx);
                }),
            )
        } else if !sess.alive {
            render_exited_or_restore(sess, sid, iid, cx)
        } else if let Some(entity) = pane_views.get(&sess.session_id) {
            div()
                .size_full()
                .pl(px(8.0))
                .pt(px(4.0))
                .child(entity.clone())
                .into_any_element()
        } else {
            overlay_card_plain("正在打开终端会话…", &sess.cwd)
        }
    } else {
        let subtitle = match &state.connection {
            ConnectionState::Connecting => "正在连接本机 daemon…",
            ConnectionState::Connected => "在左栏点击历史项目或按 Ctrl+Shift+N 新建 Shell",
            ConnectionState::Reconnecting(_) => "正在重连本机 daemon…",
            ConnectionState::LegacyDaemon(_) => "请先选择升级旧版 daemon 或退出",
            ConnectionState::ShuttingDown => "正在退出…",
        };
        overlay_card_plain("尚未打开会话", subtitle)
    };

    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .bg(theme::color(theme::BG))
        .child(body)
        .into_any_element()
}

fn overlay_card_plain(title: &str, detail: &str) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .size_full()
        .gap(px(10.0))
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme::color(theme::DIM))
                .child(title.to_owned()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme::color(theme::FAINT))
                .child(detail.to_owned()),
        )
        .into_any_element()
}

fn overlay_card(
    title: &str,
    detail: &str,
    action: Option<(&'static str, &'static str, bool)>,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .size_full()
        .gap(px(10.0))
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::color(theme::TEXT))
                .child(title.to_owned()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme::color(theme::DIM))
                .child(detail.to_owned()),
        )
        .when_some(action, |el, (id, label, primary)| {
            el.child(action_button(id, label, primary, on_click))
        })
        .into_any_element()
}

fn action_button(
    id: &'static str,
    label: &str,
    primary: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px(px(14.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(theme::color(if primary {
            theme::ACCENT
        } else {
            theme::RAISE
        }))
        .border_1()
        .border_color(theme::color(if primary {
            theme::ACCENT
        } else {
            theme::LINE
        }))
        .text_size(px(12.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::color(if primary { theme::BG } else { theme::TEXT }))
        .cursor_pointer()
        .on_click(on_click)
        .child(label.to_owned())
        .into_any_element()
}

fn render_exited_or_restore(
    sess: &tarmac_proto::SessionInfo,
    sid: String,
    iid: String,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    match restore_decision(sess) {
        Some(RestoreDecision::CanResume {
            brand_label,
            command,
            cwd,
            ..
        }) => {
            let sid_r = sid.clone();
            let iid_r = iid.clone();
            let sid_s = sid.clone();
            let iid_s = iid.clone();
            let detail = format!("原目录：{cwd}\n命令：{}", command.join(" "));
            overlay_actions(
                &format!("上次 {brand_label} 会话可恢复"),
                &detail,
                vec![
                    action_button(
                        "restore-resume-btn",
                        &format!("续接 {brand_label} 对话"),
                        true,
                        cx.listener(move |this, _, _, cx| {
                            this.resume_restored_session(sid_r.clone(), iid_r.clone(), cx);
                        }),
                    ),
                    action_button(
                        "restore-shell-btn",
                        "在原目录新建 Shell",
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.recreate_shell_for_restored(sid_s.clone(), iid_s.clone(), cx);
                        }),
                    ),
                    action_button(
                        "restore-dismiss-btn",
                        "移除记录",
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.close_session(sid.clone(), iid.clone(), cx);
                        }),
                    ),
                ],
            )
        }
        Some(RestoreDecision::ShellOnly { reason, cwd }) => {
            let sid_s = sid.clone();
            let iid_s = iid.clone();
            let detail = format!("原目录：{cwd} · {reason}");
            overlay_actions(
                "仅可在原目录重建终端",
                &detail,
                vec![
                    action_button(
                        "restore-shell-btn",
                        "在原目录新建 Shell",
                        true,
                        cx.listener(move |this, _, _, cx| {
                            this.recreate_shell_for_restored(sid_s.clone(), iid_s.clone(), cx);
                        }),
                    ),
                    action_button(
                        "restore-dismiss-btn",
                        "移除记录",
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.close_session(sid.clone(), iid.clone(), cx);
                        }),
                    ),
                ],
            )
        }
        Some(RestoreDecision::DirMissing { cwd }) => {
            let detail = format!("原工作目录已不存在：{cwd}");
            overlay_actions(
                "上次会话目录不存在",
                &detail,
                vec![action_button(
                    "restore-dismiss-btn",
                    "移除记录",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.close_session(sid.clone(), iid.clone(), cx);
                    }),
                )],
            )
        }
        None => {
            let detail = format!(
                "目录：{} · 退出码 {:?}",
                sess.cwd,
                sess.exit_code.unwrap_or(-1)
            );
            overlay_card_plain("此会话已退出", &detail)
        }
    }
}

fn overlay_actions(title: &str, detail: &str, buttons: Vec<AnyElement>) -> AnyElement {
    let mut row = div().flex().flex_row().items_center().gap(px(8.0));
    for btn in buttons {
        row = row.child(btn);
    }
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .size_full()
        .gap(px(12.0))
        .px(px(24.0))
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::color(theme::TEXT))
                .child(title.to_owned()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme::color(theme::DIM))
                .child(detail.to_owned()),
        )
        .child(row)
        .into_any_element()
}
