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

use gpui::{AnyElement, Context, Entity, Hsla, MouseButton, Window, div, prelude::*, px, svg};
use tarmac_proto::{Provider, ReasoningEffort, SessionInfo};

use crate::app::TarmacAppView;
use crate::remote::config::{LOCAL_HOST, split_id};
use crate::sidebar::icons;
use crate::sidebar::model::{Brand, RestoreDecision, base_name, live_dir, restore_decision};
use crate::state::ConnectionState;
use crate::theme::{self, ThemePalette, with_alpha};
use crate::widgets::bars::{effort_color, effort_meter};

pub use view::TerminalPaneView;

/// Pure view-model for the 38 px compact bar above the active terminal canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSubbarModel {
    pub host_id: String,
    pub brand: Brand,
    pub brand_label: String,
    pub is_agent: bool,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub model_source: &'static str,
    pub root: String,
    pub project_name: String,
    pub branch: String,
}

pub fn terminal_subbar_model(sess: &SessionInfo, branch: &str) -> TerminalSubbarModel {
    let host_id = split_id(&sess.session_id).0.to_owned();
    let provider = sess.foreground.as_ref().and_then(|fg| fg.provider);
    let brand = match provider {
        Some(Provider::Claude) => Brand::Claude,
        Some(Provider::Codex) => Brand::Codex,
        Some(Provider::Kimi) => Brand::Kimi,
        Some(Provider::Agy) => Brand::Agy,
        None => Brand::Shell,
    };
    let brand_label = match (
        provider,
        sess.foreground.as_ref().and_then(|f| f.profile.as_deref()),
    ) {
        (Some(Provider::Codex), Some(profile)) => format!("Codex · {profile}"),
        _ => brand.display_name().to_owned(),
    };
    let is_agent = provider.is_some();
    let foreign = sess
        .agent
        .as_ref()
        .is_some_and(|agent| Some(agent.provider) != provider);
    let (model, reasoning_effort) = if is_agent && !foreign {
        let m = sess
            .agent
            .as_ref()
            .and_then(|a| a.model.clone())
            .filter(|s| !s.trim().is_empty());
        let e = sess.agent.as_ref().and_then(|a| a.reasoning_effort);
        (m, e)
    } else {
        (None, None)
    };
    let model_source = match provider {
        Some(Provider::Claude) => "statusLine / transcript",
        Some(Provider::Codex) => "rollout turn_context",
        Some(Provider::Agy) => "statusLine / transcript",
        Some(Provider::Kimi) => "wire.jsonl",
        None => "",
    };
    let root = live_dir(sess).to_owned();
    let project_name = base_name(&root);
    TerminalSubbarModel {
        host_id,
        brand,
        brand_label,
        is_agent,
        model,
        reasoning_effort,
        model_source,
        root,
        project_name,
        branch: branch.to_owned(),
    }
}

fn brand_color(brand: Brand, palette: &ThemePalette) -> Hsla {
    match brand {
        Brand::Claude => palette.brand_claude,
        Brand::Codex => palette.brand_codex,
        Brand::Kimi => palette.brand_kimi,
        Brand::Agy => palette.brand_agy,
        Brand::Shell => palette.brand_shell,
    }
}

fn subbar_branch(state: &crate::state::AppState, host_id: &str, root: &str) -> String {
    if host_id == LOCAL_HOST {
        state.branches.get(root).cloned().unwrap_or_default()
    } else {
        state
            .remote_branches
            .get(&(host_id.to_owned(), root.to_owned()))
            .cloned()
            .unwrap_or_default()
    }
}

fn render_subbar(
    model: TerminalSubbarModel,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let b_col = brand_color(model.brand, palette);
    let (git_host, git_root) = (model.host_id.clone(), model.root.clone());
    let (files_host, files_root) = (model.host_id.clone(), model.root.clone());
    let has_root = !model.root.is_empty();
    let show_model_capsule =
        model.is_agent && (model.model.is_some() || model.reasoning_effort.is_some());

    let bar_bg = if palette.mode.is_dark() {
        theme::rgba(0x16181d, 0.96)
    } else {
        palette.surface_2
    };
    let on_dark_surface = palette.mode.is_dark();

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .min_w_0()
        .flex_1()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .h(px(24.0))
                .px(px(9.0))
                .rounded(px(999.0))
                .bg(with_alpha(b_col, 0.16))
                .flex_shrink_0()
                .child(div().w(px(6.0)).h(px(6.0)).rounded(px(3.0)).bg(b_col))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(b_col)
                        .child(model.brand_label),
                ),
        );

    if show_model_capsule {
        let model_toast = {
            let m_name = model.model.as_deref().unwrap_or("模型未知");
            let eff_txt = match model.reasoning_effort {
                Some(e) => format!(" · 推理 {}", e.display_label()),
                None => " · 推理级别未上报".to_owned(),
            };
            format!("模型 {m_name}{eff_txt}（来源：{}）", model.model_source)
        };
        let cap_hover_bg = palette.fill_active;
        let cap_hover_border = palette.hairline_strong;
        let mut cap = div()
            .id("terminal-model-capsule")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.0))
            .h(px(24.0))
            .px(px(9.0))
            .rounded(px(999.0))
            .bg(palette.pill_bg)
            .border_1()
            .border_color(palette.pill_border)
            .flex_shrink_0()
            .cursor_pointer()
            .hover(move |s| s.bg(cap_hover_bg).border_color(cap_hover_border))
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.git_history_toast(model_toast.clone(), cx);
            }));
        if let Some(ref model_name) = model.model {
            cap = cap.child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(11.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary)
                    .max_w(px(220.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(model_name.clone()),
            );
        }
        if model.model.is_some() && model.reasoning_effort.is_some() {
            cap = cap.child(div().w(px(1.0)).h(px(11.0)).bg(palette.hairline_strong));
        }
        if let Some(effort) = model.reasoning_effort {
            let e_col = effort_color(effort, palette);
            cap = cap
                .child(effort_meter(effort, palette, on_dark_surface))
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(10.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(e_col)
                        .child(effort.display_label()),
                );
        }
        left = left.child(cap);
    }

    if has_root {
        left = left.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(11.0))
                        .text_color(palette.text_tertiary)
                        .child(model.root.clone()),
                )
                .when(!model.branch.is_empty(), |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.0))
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(5.0))
                            .bg(palette.pill_bg)
                            .flex_shrink_0()
                            .child(
                                svg()
                                    .path(icons::BRANCH)
                                    .size(px(10.5))
                                    .text_color(palette.text_tertiary),
                            )
                            .child(
                                div()
                                    .font_family(theme::FONT_MONO)
                                    .text_size(px(10.5))
                                    .text_color(palette.text_secondary)
                                    .child(model.branch.clone()),
                            ),
                    )
                }),
        );
    }

    let chip_hover_bg = palette.sys_blue_soft;
    let chip_hover_border = with_alpha(palette.sys_blue, 0.42);
    let chip_hover_fg = palette.sys_blue;
    let right = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .flex_shrink_0()
        .when(has_root, |el| {
            el.child(
                div()
                    .id("terminal-subbar-git")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded(px(999.0))
                    .bg(palette.pill_bg)
                    .border_1()
                    .border_color(palette.pill_border)
                    .text_size(px(11.0))
                    .text_color(palette.text_secondary)
                    .cursor_pointer()
                    .hover(move |s| {
                        s.bg(chip_hover_bg)
                            .border_color(chip_hover_border)
                            .text_color(chip_hover_fg)
                    })
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_git_history(git_host.clone(), git_root.clone(), window, cx);
                    }))
                    .child(
                        svg()
                            .path(icons::BRANCH)
                            .size(px(12.0))
                            .text_color(palette.text_secondary),
                    )
                    .child("Git 窗口"),
            )
            .child(
                div()
                    .id("terminal-subbar-files")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded(px(999.0))
                    .bg(palette.pill_bg)
                    .border_1()
                    .border_color(palette.pill_border)
                    .text_size(px(11.0))
                    .text_color(palette.text_secondary)
                    .cursor_pointer()
                    .hover(move |s| {
                        s.bg(chip_hover_bg)
                            .border_color(chip_hover_border)
                            .text_color(chip_hover_fg)
                    })
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_project_files(files_host.clone(), files_root.clone(), window, cx);
                    }))
                    .child(
                        svg()
                            .path(icons::EXTERNAL_WINDOW)
                            .size(px(12.0))
                            .text_color(palette.text_secondary),
                    )
                    .child("文件窗口"),
            )
        });

    div()
        .id("terminal-subbar")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .h(px(38.0))
        .px(px(14.0))
        .bg(bar_bg)
        .border_b_1()
        .border_color(palette.hairline)
        .child(left)
        .child(right)
        .into_any_element()
}

pub fn render(
    state: &crate::state::AppState,
    pane_views: &std::collections::HashMap<String, Entity<TerminalPaneView>>,
    _window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let palette = state.palette();
    let selected = state.selected_session();
    let pane_state = selected.and_then(|s| state.panes.get(&s.session_id));

    let mut subbar: Option<AnyElement> = None;

    let body = if let Some(sess) = selected {
        let sid = sess.session_id.clone();
        let iid = sess.instance_id.clone();
        let host_id = split_id(&sid).0;
        let disconnected = state.is_host_disconnected(host_id);

        if sess.alive && !disconnected {
            let root = live_dir(sess);
            let branch = subbar_branch(state, host_id, root);
            let subbar_model = terminal_subbar_model(sess, &branch);
            subbar = Some(render_subbar(subbar_model, &palette, cx));
        }

        if disconnected {
            let hid = host_id.to_owned();
            let host_err = state
                .host_view(host_id)
                .and_then(|h| h.error.as_deref())
                .unwrap_or("连接已断开");
            overlay_card(
                "远程连接已断开，agent 仍在远程运行（状态未知）",
                host_err,
                Some(("remote-reconnect-btn", "立即重连", true)),
                &palette,
                cx.listener(move |this, _, _, cx| {
                    this.reconnect_host(hid.clone(), cx);
                }),
            )
        } else if pane_state.is_some_and(|p| p.yielded) {
            overlay_card(
                "这个会话正在另一个 Tarmac 窗口中操作",
                "同一时间只允许一个窗口输入控制；点击下方按钮强制接管。",
                Some(("takeover-btn", "在这里继续", true)),
                &palette,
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
                &palette,
                cx.listener(move |this, _, _, cx| {
                    this.manual_retry_session(sid.clone(), iid.clone(), cx);
                }),
            )
        } else if !sess.alive {
            render_exited_or_restore(sess, sid, iid, &palette, cx)
        } else if let Some(entity) = pane_views.get(&sess.session_id) {
            div()
                .flex_1()
                .min_h_0()
                .size_full()
                .pl(px(8.0))
                .pt(px(4.0))
                .child(entity.clone())
                .into_any_element()
        } else {
            overlay_card_plain("正在打开终端会话…", &sess.cwd, &palette)
        }
    } else {
        let subtitle = match &state.connection {
            ConnectionState::Connecting => "正在连接本机 daemon…",
            ConnectionState::Connected => "在左栏点击历史项目或按 Ctrl+Shift+N 新建 Shell",
            ConnectionState::Reconnecting(_) => "正在重连本机 daemon…",
            ConnectionState::LegacyDaemon(_) => "请先选择升级旧版 daemon 或退出",
            ConnectionState::ShuttingDown => "正在退出…",
        };
        overlay_card_plain("尚未打开会话", subtitle, &palette)
    };

    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .bg(palette.terminal_bg)
        .when_some(subbar, |el, bar| el.child(bar))
        .child(body)
        .into_any_element()
}

fn overlay_card_plain(title: &str, detail: &str, palette: &ThemePalette) -> AnyElement {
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
                .text_color(palette.text_secondary)
                .child(title.to_owned()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(palette.text_tertiary)
                .child(detail.to_owned()),
        )
        .into_any_element()
}

fn overlay_card(
    title: &str,
    detail: &str,
    action: Option<(&'static str, &'static str, bool)>,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .size_full()
        .gap(px(10.0))
        .px(px(24.0))
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.text_primary)
                .child(title.to_owned()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(detail.to_owned()),
        )
        .when_some(action, |el, (id, label, primary)| {
            el.child(action_button(id, label, primary, palette, on_click))
        })
        .into_any_element()
}

fn action_button(
    id: &'static str,
    label: &str,
    primary: bool,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .px(px(14.0))
        .py(px(6.5))
        .rounded(px(8.0))
        .bg(if primary {
            palette.sys_blue
        } else {
            palette.surface_2
        })
        .border_1()
        .border_color(if primary {
            palette.sys_blue
        } else {
            palette.hairline_strong
        })
        .text_size(px(12.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(if primary {
            theme::color(0xffffff)
        } else {
            palette.text_primary
        })
        .cursor_pointer()
        .on_click(on_click)
        .child(label.to_owned())
        .into_any_element()
}

fn render_exited_or_restore(
    sess: &tarmac_proto::SessionInfo,
    sid: String,
    iid: String,
    palette: &ThemePalette,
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
                        palette,
                        cx.listener(move |this, _, _, cx| {
                            this.resume_restored_session(sid_r.clone(), iid_r.clone(), cx);
                        }),
                    ),
                    action_button(
                        "restore-shell-btn",
                        "在原目录新建 Shell",
                        false,
                        palette,
                        cx.listener(move |this, _, _, cx| {
                            this.recreate_shell_for_restored(sid_s.clone(), iid_s.clone(), cx);
                        }),
                    ),
                    action_button(
                        "restore-dismiss-btn",
                        "移除记录",
                        false,
                        palette,
                        cx.listener(move |this, _, _, cx| {
                            this.close_session(sid.clone(), iid.clone(), cx);
                        }),
                    ),
                ],
                palette,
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
                        palette,
                        cx.listener(move |this, _, _, cx| {
                            this.recreate_shell_for_restored(sid_s.clone(), iid_s.clone(), cx);
                        }),
                    ),
                    action_button(
                        "restore-dismiss-btn",
                        "移除记录",
                        false,
                        palette,
                        cx.listener(move |this, _, _, cx| {
                            this.close_session(sid.clone(), iid.clone(), cx);
                        }),
                    ),
                ],
                palette,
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
                    palette,
                    cx.listener(move |this, _, _, cx| {
                        this.close_session(sid.clone(), iid.clone(), cx);
                    }),
                )],
                palette,
            )
        }
        None => {
            let detail = format!(
                "目录：{} · 退出码 {:?}",
                sess.cwd,
                sess.exit_code.unwrap_or(-1)
            );
            overlay_card_plain("此会话已退出", &detail, palette)
        }
    }
}

fn overlay_actions(
    title: &str,
    detail: &str,
    buttons: Vec<AnyElement>,
    palette: &ThemePalette,
) -> AnyElement {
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
                .text_color(palette.text_primary)
                .child(title.to_owned()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(detail.to_owned()),
        )
        .child(row)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tarmac_proto::{Activity, AgentView, Foreground, HistoryView, HookHealth};

    fn sample_session(
        provider: Option<Provider>,
        agent_provider: Option<Provider>,
        model: Option<&str>,
        effort: Option<ReasoningEffort>,
    ) -> SessionInfo {
        SessionInfo {
            session_id: "s1".to_owned(),
            instance_id: "i1".to_owned(),
            pid: 100,
            command: "/bin/zsh".to_owned(),
            args: Vec::new(),
            cwd: "/home/me/app".to_owned(),
            cols: 80,
            rows: 24,
            alive: true,
            exit_code: None,
            error: None,
            foreground: Some(Foreground {
                pid: 101,
                name: "agent".to_owned(),
                cwd: "/home/me/app".to_owned(),
                provider,
                profile: None,
            }),
            shell_takeover: None,
            usage: None,
            usage_error: None,
            agent: agent_provider.map(|p| AgentView {
                provider: p,
                agent_session_id: "a1".to_owned(),
                agent_run_id: "101".to_owned(),
                activity: Activity::Waiting,
                reason: None,
                turn_id: None,
                pending_tools: Vec::new(),
                model: model.map(str::to_owned),
                reasoning_effort: effort,
            }),
            hooks: HookHealth {
                configured: false,
                verified: false,
                source: None,
                config_error: None,
                last_success_at: None,
                error: None,
            },
            history: HistoryView {
                records: Vec::new(),
                read_seq: 0,
                unread: 0,
                captured_since: None,
                error: None,
                display_note: None,
            },
            origin: None,
            title: None,
            restore: None,
        }
    }

    #[test]
    fn terminal_subbar_model_handles_model_effort_degradation_and_shell_hiding() {
        let with_both = sample_session(
            Some(Provider::Claude),
            Some(Provider::Claude),
            Some("claude-opus-4-6"),
            Some(ReasoningEffort::High),
        );
        let m = terminal_subbar_model(&with_both, "main");
        assert!(m.is_agent);
        assert_eq!(m.brand, Brand::Claude);
        assert_eq!(m.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(m.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(m.project_name, "app");
        assert_eq!(m.branch, "main");

        let model_only = sample_session(
            Some(Provider::Kimi),
            Some(Provider::Kimi),
            Some("kimi-k2"),
            None,
        );
        let m2 = terminal_subbar_model(&model_only, "");
        assert!(m2.is_agent);
        assert_eq!(m2.model.as_deref(), Some("kimi-k2"));
        assert_eq!(m2.reasoning_effort, None);

        let shell = sample_session(
            None,
            Some(Provider::Codex),
            Some("gpt-5.4"),
            Some(ReasoningEffort::XHigh),
        );
        let m3 = terminal_subbar_model(&shell, "dev");
        assert!(!m3.is_agent);
        assert_eq!(m3.brand, Brand::Shell);
        assert_eq!(m3.model, None);
        assert_eq!(m3.reasoning_effort, None);

        let foreign = sample_session(
            Some(Provider::Codex),
            Some(Provider::Claude),
            Some("claude-opus-4-6"),
            Some(ReasoningEffort::High),
        );
        let m4 = terminal_subbar_model(&foreign, "main");
        assert!(m4.is_agent);
        assert_eq!(m4.model, None);
        assert_eq!(m4.reasoning_effort, None);
    }
}
