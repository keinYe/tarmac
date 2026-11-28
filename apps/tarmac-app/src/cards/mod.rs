//! Overlay modals (exit confirmation, legacy v3 daemon upgrade) and opt-in onboarding cards
//! (hooks config install/upgrade/undo and shell-rc tmux guard).

pub mod hooks;
pub mod remote;
pub mod shell_rc;

use gpui::{AnyElement, Context, Window, div, prelude::*, px};
use tarmac_agents::config::Action;

use crate::app::TarmacAppView;
use crate::cards::hooks::{HookStatus, HooksCardState};
use crate::cards::shell_rc::ShellRcCardState;
use crate::state::{ConnectionState, ExitPrompt};
use crate::theme;

pub fn render(
    state: &crate::state::AppState,
    _window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> Option<AnyElement> {
    if state.exit_prompt != ExitPrompt::None {
        return Some(render_exit_dialog(
            &state.exit_prompt,
            state.has_connected_remote(),
            cx,
        ));
    }
    if let Some(prompt) = &state.remove_host_prompt {
        return Some(remote::render_remove_host_prompt(prompt, cx));
    }
    if let Some(prompt) = &state.push_prompt {
        return Some(remote::render_push_prompt(prompt, cx));
    }
    if let Some(dialog) = &state.host_dialog {
        return Some(remote::render_host_dialog(dialog, cx));
    }
    if let ConnectionState::LegacyDaemon(detail) = &state.connection {
        return Some(render_legacy_dialog(detail, cx));
    }
    if state.shell_rc_card.should_show() {
        return Some(render_shell_rc_card(&state.shell_rc_card, cx));
    }
    if should_show_hooks_card(state) {
        return Some(render_hooks_card(&state.hooks_card, cx));
    }
    None
}

fn should_show_hooks_card(state: &crate::state::AppState) -> bool {
    let Some(provider) = state.hooks_card.provider else {
        return false;
    };
    if state.dismissed_cards.contains(&provider.dismiss_key()) {
        return false;
    }
    if state.hooks_card.applied.is_some()
        || state.hooks_card.preview.is_some()
        || state.hooks_card.error.is_some()
        || state.hooks_card.notice.is_some()
    {
        return true;
    }
    matches!(
        state.hooks_card.status,
        Some(HookStatus::Missing | HookStatus::Stale)
    )
}

fn render_exit_dialog(
    prompt: &ExitPrompt,
    has_connected_remote: bool,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let sessions_body = if has_connected_remote {
        "其中的本机 Shell 和 agent 将停止，正在执行的任务会中断；已连接的远程主机上的会话将继续运行。"
    } else {
        "其中的 Shell 和 agent 将停止，正在执行的任务会中断。其他终端中独立打开的会话不受影响。"
    };
    let (title, body, primary_label, sessions_mode) = match prompt {
        ExitPrompt::ConfirmSessions => (
            "退出将结束此 App 托管的全部本机会话",
            sessions_body,
            "结束会话并退出",
            true,
        ),
        ExitPrompt::DaemonUnavailable(reason) => (
            "暂时无法确认后台会话已关闭",
            reason.as_str(),
            "仅退出 App",
            false,
        ),
        ExitPrompt::None => unreachable!(),
    };

    modal_frame(
        title,
        body,
        div()
            .flex()
            .flex_row()
            .justify_end()
            .gap(px(8.0))
            .child(secondary_button(
                "exit-cancel",
                "取消",
                cx.listener(|this, _, _, cx| {
                    this.cancel_exit(cx);
                }),
            ))
            .child(
                div()
                    .id("exit-confirm")
                    .px(px(12.0))
                    .py(px(5.0))
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(theme::color(theme::APPROVAL))
                    .bg(theme::danger_tint())
                    .text_size(px(12.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::color(theme::APPROVAL))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if sessions_mode {
                            this.confirm_exit_sessions(cx);
                        } else {
                            this.confirm_quit_app_only(cx);
                        }
                    }))
                    .child(primary_label),
            )
            .into_any_element(),
    )
}

fn render_legacy_dialog(detail: &str, cx: &mut Context<TarmacAppView>) -> AnyElement {
    modal_frame(
        "检测到旧版 Tarmac daemon 仍在运行",
        detail,
        div()
            .flex()
            .flex_row()
            .justify_end()
            .gap(px(8.0))
            .child(secondary_button(
                "legacy-keep-old",
                "退出继续用旧版",
                cx.listener(|this, _, _, cx| {
                    this.confirm_quit_app_only(cx);
                }),
            ))
            .child(secondary_button(
                "legacy-retry-upgrade",
                "重试连接",
                cx.listener(|this, _, _, cx| {
                    this.retry_legacy_upgrade(cx);
                }),
            ))
            .child(primary_button(
                "legacy-shutdown-upgrade",
                "结束旧会话并升级",
                cx.listener(|this, _, _, cx| {
                    this.shutdown_legacy_daemon(cx);
                }),
            ))
            .into_any_element(),
    )
}

fn render_hooks_card(card: &HooksCardState, cx: &mut Context<TarmacAppView>) -> AnyElement {
    let provider = card.provider.expect("hooks card provider checked");
    let title = if card.status == Some(HookStatus::Stale) {
        format!("升级 {} Hooks 配置", provider.label())
    } else {
        format!("安装 {} Hooks 配置", provider.label())
    };

    let mut body = div().flex().flex_col().gap(px(8.0)).child(
        div()
            .text_size(px(12.0))
            .text_color(theme::color(theme::DIM))
            .child("安装带 # tarmac-app 标记的本地 hook，以显示精确状态、工具审批提醒与输入历史；写入前会先展示将改动的路径与条目，并保留原文件备份。"),
    );

    if let Some(preview) = &card.preview {
        let mut plan_box = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(theme::color(theme::BG))
            .border_1()
            .border_color(theme::color(theme::LINE))
            .child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(11.0))
                    .text_color(theme::color(theme::TEXT))
                    .child(format!("目标：{}", preview.plan.target.display())),
            );
        if preview.requires_agent_trust {
            plan_box = plan_box.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme::color(theme::WORKING))
                    .child(
                        "提示：若该 agent 要求目录信任或设置页启用 hooks，请在 agent 中确认开启。",
                    ),
            );
        }
        for change in preview.plan.changes.iter().take(8) {
            let prefix = match change.action {
                Action::Add => "+",
                Action::Remove => "-",
            };
            let color = match change.action {
                Action::Add => theme::WAITING,
                Action::Remove => theme::APPROVAL,
            };
            plan_box = plan_box.child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(10.5))
                    .text_color(theme::color(color))
                    .child(format!("{prefix} [{}] {}", change.event, change.command)),
            );
        }
        if preview.plan.changes.len() > 8 {
            plan_box = plan_box.child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme::color(theme::DIM))
                    .child(format!("…共 {} 项变更", preview.plan.changes.len())),
            );
        }
        body = body.child(plan_box);
    }

    if let Some(notice) = &card.notice {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::color(theme::WAITING))
                .child(notice.clone()),
        );
    }
    if let Some(err) = &card.error {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::color(theme::APPROVAL))
                .child(err.clone()),
        );
    }

    let mut actions = div().flex().flex_row().justify_end().gap(px(8.0));
    actions = actions.child(secondary_button(
        "hooks-dismiss",
        "暂不提醒",
        cx.listener(|this, _, _, cx| {
            this.dismiss_hooks_card(cx);
        }),
    ));
    if card.applied.is_some() {
        actions = actions.child(secondary_button(
            "hooks-undo",
            "撤销写入",
            cx.listener(|this, _, _, cx| {
                this.undo_hooks_card(cx);
            }),
        ));
    } else if card.preview.is_some() {
        actions = actions.child(primary_button(
            "hooks-apply",
            "授权写入",
            cx.listener(|this, _, _, cx| {
                this.apply_hooks_card(cx);
            }),
        ));
    } else {
        actions = actions.child(primary_button(
            "hooks-preview",
            "查看改动",
            cx.listener(|this, _, _, cx| {
                this.preview_hooks_card(cx);
            }),
        ));
    }

    floating_card(&title, body.into_any_element(), actions.into_any_element())
}

fn render_shell_rc_card(card: &ShellRcCardState, cx: &mut Context<TarmacAppView>) -> AnyElement {
    let mut body = div().flex().flex_col().gap(px(8.0)).child(
        div()
            .text_size(px(12.0))
            .text_color(theme::color(theme::DIM))
            .child("检测到会话内启用了 tmux。Tarmac 已内置多会话管理；可授权在 Shell 启动文件中添加 # tarmac-app 标记行，仅在 Tarmac 终端内跳过自动启动 tmux。"),
    );

    if card.preview_open
        && let Some(plan) = &card.plan
    {
        let mut plan_box = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(theme::color(theme::BG))
            .border_1()
            .border_color(theme::color(theme::LINE));
        if let Some(reason) = &plan.unsupported {
            plan_box = plan_box.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme::color(theme::WORKING))
                    .child(format!(
                        "{reason}，请手动在自动启动 tmux 的条件中加入 [[ -z \"$TARMAC_SESSION_ID\" ]] 。"
                    )),
            );
        }
        let mut any_entry = plan.unsupported.is_some();
        for file in &plan.files {
            if file.changes.is_empty() && file.unrecognized.is_empty() {
                continue;
            }
            any_entry = true;
            plan_box = plan_box.child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(11.0))
                    .text_color(theme::color(theme::TEXT))
                    .child(format!("文件：{}", file.target.display())),
            );
            for ch in file.changes.iter().take(6) {
                for line in &ch.after {
                    plan_box = plan_box.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(10.5))
                            .text_color(theme::color(theme::WAITING))
                            .child(format!("+ {line}")),
                    );
                }
            }
            if !file.unrecognized.is_empty() {
                plan_box = plan_box.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme::color(theme::WORKING))
                        .child("以下语句无法自动改写，请手动加入 [[ -z \"$TARMAC_SESSION_ID\" ]] 条件："),
                );
                for item in file.unrecognized.iter().take(6) {
                    plan_box = plan_box.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(10.5))
                            .text_color(theme::color(theme::DIM))
                            .child(format!(
                                "{}:{}  {}",
                                file.file.display(),
                                item.line,
                                item.text
                            )),
                    );
                }
            }
        }
        if !any_entry {
            plan_box = plan_box.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme::color(theme::DIM))
                    .child("没有在启动文件中找到自动启动 tmux 的写法，它可能在被 source 的其他文件里。"),
            );
        }
        body = body.child(plan_box);
    }

    if let Some(notice) = &card.notice {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::color(theme::WAITING))
                .child(notice.clone()),
        );
    }
    if let Some(err) = &card.error {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::color(theme::APPROVAL))
                .child(err.clone()),
        );
    }

    let mut actions = div().flex().flex_row().justify_end().gap(px(8.0));
    actions = actions.child(secondary_button(
        "shell-rc-dismiss",
        "本次不再提示",
        cx.listener(|this, _, _, cx| {
            this.dismiss_shell_rc_card(cx);
        }),
    ));
    if card.applied.is_some() {
        actions = actions.child(secondary_button(
            "shell-rc-undo",
            "撤销写入",
            cx.listener(|this, _, _, cx| {
                this.undo_shell_rc_card(cx);
            }),
        ));
    } else if card.preview_open {
        if card.has_auto_changes() {
            actions = actions.child(primary_button(
                "shell-rc-apply",
                "授权写入",
                cx.listener(|this, _, _, cx| {
                    this.apply_shell_rc_card(cx);
                }),
            ));
        }
    } else {
        actions = actions.child(primary_button(
            "shell-rc-preview",
            "查看改动",
            cx.listener(|this, _, _, cx| {
                this.preview_shell_rc_card(cx);
            }),
        ));
    }

    floating_card(
        "建议在 Tarmac 会话内禁用自动 tmux",
        body.into_any_element(),
        actions.into_any_element(),
    )
}

fn primary_button<F>(id: &'static str, label: &'static str, on_click: F) -> AnyElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
{
    div()
        .id(id)
        .px(px(12.0))
        .py(px(5.0))
        .rounded(px(5.0))
        .bg(theme::color(theme::ACCENT))
        .text_size(px(12.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::color(theme::BG))
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

fn secondary_button<F>(id: &'static str, label: &'static str, on_click: F) -> AnyElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
{
    div()
        .id(id)
        .px(px(12.0))
        .py(px(5.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme::color(theme::LINE))
        .text_size(px(12.5))
        .text_color(theme::color(theme::TEXT))
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

fn floating_card(title: &str, body: AnyElement, actions: AnyElement) -> AnyElement {
    div()
        .absolute()
        .right(px(18.0))
        .bottom(px(18.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .w(px(420.0))
        .p(px(14.0))
        .rounded(px(10.0))
        .bg(theme::color(theme::RAISE))
        .border_1()
        .border_color(theme::color(theme::LINE))
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::color(theme::TEXT))
                .child(title.to_owned()),
        )
        .child(body)
        .child(actions)
        .into_any_element()
}

fn modal_frame(title: &str, body: &str, actions: AnyElement) -> AnyElement {
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::scrim())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .w(px(460.0))
                .p(px(18.0))
                .rounded(px(10.0))
                .bg(theme::color(theme::RAISE))
                .border_1()
                .border_color(theme::color(theme::LINE))
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::color(theme::TEXT))
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::color(theme::DIM))
                        .child(body.to_owned()),
                )
                .child(actions),
        )
        .into_any_element()
}
