//! Overlay modals (exit confirmation, legacy v3/v4 daemon upgrade) and opt-in onboarding cards
//! (hooks config install/upgrade/undo and shell-rc tmux guard), styled with Apple dual theme.

pub mod hooks;
pub mod remote;
pub mod shell_rc;

use gpui::{AnyElement, BoxShadow, Context, Window, div, point, prelude::*, px};
use tarmac_agents::config::Action;

use crate::app::TarmacAppView;
use crate::cards::hooks::{HookStatus, HooksCardState};
use crate::cards::shell_rc::ShellRcCardState;
use crate::state::{ConnectionState, ExitPrompt};
use crate::theme::{self, ThemePalette, with_alpha};

pub fn render(
    state: &crate::state::AppState,
    _window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> Option<AnyElement> {
    let palette = state.palette();
    if state.exit_prompt != ExitPrompt::None {
        return Some(render_exit_dialog(
            &state.exit_prompt,
            state.has_connected_remote(),
            &palette,
            cx,
        ));
    }
    if let Some(prompt) = &state.remove_host_prompt {
        return Some(remote::render_remove_host_prompt(prompt, &palette, cx));
    }
    if let Some(prompt) = &state.push_prompt {
        return Some(remote::render_push_prompt(prompt, &palette, cx));
    }
    if let Some(dialog) = &state.host_dialog {
        return Some(remote::render_host_dialog(dialog, &palette, cx));
    }
    if let ConnectionState::LegacyDaemon(detail) = &state.connection {
        return Some(render_legacy_dialog(detail, &palette, cx));
    }
    if state.shell_rc_card.should_show() {
        return Some(render_shell_rc_card(&state.shell_rc_card, &palette, cx));
    }
    if should_show_hooks_card(state) {
        return Some(render_hooks_card(&state.hooks_card, &palette, cx));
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
    palette: &ThemePalette,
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
                palette,
                cx.listener(|this, _, _, cx| {
                    this.cancel_exit(cx);
                }),
            ))
            .child(
                div()
                    .id("exit-confirm")
                    .px(px(14.0))
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(with_alpha(palette.sys_red, 0.45))
                    .bg(palette.sys_red_soft)
                    .text_size(px(12.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.sys_red)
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
        palette,
    )
}

fn render_legacy_dialog(
    detail: &str,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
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
                palette,
                cx.listener(|this, _, _, cx| {
                    this.confirm_quit_app_only(cx);
                }),
            ))
            .child(secondary_button(
                "legacy-retry-upgrade",
                "重试连接",
                palette,
                cx.listener(|this, _, _, cx| {
                    this.retry_legacy_upgrade(cx);
                }),
            ))
            .child(primary_button(
                "legacy-shutdown-upgrade",
                "结束旧会话并升级",
                palette,
                cx.listener(|this, _, _, cx| {
                    this.shutdown_legacy_daemon(cx);
                }),
            ))
            .into_any_element(),
        palette,
    )
}

fn render_hooks_card(
    card: &HooksCardState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let provider = card.provider.expect("hooks card provider checked");
    let title = if card.status == Some(HookStatus::Stale) {
        format!("升级 {} {} 配置", provider.label(), provider.subject())
    } else {
        format!("安装 {} {} 配置", provider.label(), provider.subject())
    };

    let mut body = div().flex().flex_col().gap(px(8.0)).child(
        div()
            .text_size(px(12.0))
            .text_color(palette.text_secondary)
            .child(provider.description()),
    );

    if let Some(preview) = &card.preview {
        let mut plan_box = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(9.0))
            .rounded(px(9.0))
            .bg(palette.surface_2)
            .border_1()
            .border_color(palette.hairline)
            .child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(11.0))
                    .text_color(palette.text_primary)
                    .child(format!("目标：{}", preview.plan.target.display())),
            );
        if preview.requires_agent_trust {
            plan_box = plan_box.child(
                div()
                    .text_size(px(11.0))
                    .text_color(palette.sys_orange)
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
                Action::Add => palette.sys_green,
                Action::Remove => palette.sys_red,
            };
            plan_box = plan_box.child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(10.5))
                    .text_color(color)
                    .child(format!("{prefix} [{}] {}", change.event, change.command)),
            );
        }
        if preview.plan.changes.len() > 8 {
            plan_box = plan_box.child(
                div()
                    .text_size(px(10.5))
                    .text_color(palette.text_secondary)
                    .child(format!("…共 {} 项变更", preview.plan.changes.len())),
            );
        }
        body = body.child(plan_box);
    }

    if let Some(notice) = &card.notice {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(palette.sys_green)
                .child(notice.clone()),
        );
    }
    if let Some(err) = &card.error {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(palette.sys_red)
                .child(err.clone()),
        );
    }

    let mut actions = div().flex().flex_row().justify_end().gap(px(8.0));
    actions = actions.child(secondary_button(
        "hooks-dismiss",
        "暂不提醒",
        palette,
        cx.listener(|this, _, _, cx| {
            this.dismiss_hooks_card(cx);
        }),
    ));
    if card.applied.is_some() {
        actions = actions.child(secondary_button(
            "hooks-undo",
            "撤销写入",
            palette,
            cx.listener(|this, _, _, cx| {
                this.undo_hooks_card(cx);
            }),
        ));
    } else if card.preview.is_some() {
        actions = actions.child(primary_button(
            "hooks-apply",
            "授权写入",
            palette,
            cx.listener(|this, _, _, cx| {
                this.apply_hooks_card(cx);
            }),
        ));
    } else {
        actions = actions.child(primary_button(
            "hooks-preview",
            "查看改动",
            palette,
            cx.listener(|this, _, _, cx| {
                this.preview_hooks_card(cx);
            }),
        ));
    }

    floating_card(
        &title,
        body.into_any_element(),
        actions.into_any_element(),
        palette,
    )
}

fn render_shell_rc_card(
    card: &ShellRcCardState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut body = div().flex().flex_col().gap(px(8.0)).child(
        div()
            .text_size(px(12.0))
            .text_color(palette.text_secondary)
            .child("检测到会话内启用了 tmux。Tarmac 已内置多会话管理；可授权在 Shell 启动文件中添加 # tarmac-app 标记行，仅在 Tarmac 终端内跳过自动启动 tmux。"),
    );

    if card.preview_open
        && let Some(plan) = &card.plan
    {
        let mut plan_box = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(9.0))
            .rounded(px(9.0))
            .bg(palette.surface_2)
            .border_1()
            .border_color(palette.hairline);
        if let Some(reason) = &plan.unsupported {
            plan_box = plan_box.child(
                div()
                    .text_size(px(11.0))
                    .text_color(palette.sys_orange)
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
                    .text_color(palette.text_primary)
                    .child(format!("文件：{}", file.target.display())),
            );
            for ch in file.changes.iter().take(6) {
                for line in &ch.after {
                    plan_box = plan_box.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(10.5))
                            .text_color(palette.sys_green)
                            .child(format!("+ {line}")),
                    );
                }
            }
            if !file.unrecognized.is_empty() {
                plan_box = plan_box.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(palette.sys_orange)
                        .child("以下语句无法自动改写，请手动加入 [[ -z \"$TARMAC_SESSION_ID\" ]] 条件："),
                );
                for item in file.unrecognized.iter().take(6) {
                    plan_box = plan_box.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(10.5))
                            .text_color(palette.text_secondary)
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
                    .text_color(palette.text_secondary)
                    .child("没有在启动文件中找到自动启动 tmux 的写法，它可能在被 source 的其他文件里。"),
            );
        }
        body = body.child(plan_box);
    }

    if let Some(notice) = &card.notice {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(palette.sys_green)
                .child(notice.clone()),
        );
    }
    if let Some(err) = &card.error {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(palette.sys_red)
                .child(err.clone()),
        );
    }

    let mut actions = div().flex().flex_row().justify_end().gap(px(8.0));
    actions = actions.child(secondary_button(
        "shell-rc-dismiss",
        "本次不再提示",
        palette,
        cx.listener(|this, _, _, cx| {
            this.dismiss_shell_rc_card(cx);
        }),
    ));
    if card.applied.is_some() {
        actions = actions.child(secondary_button(
            "shell-rc-undo",
            "撤销写入",
            palette,
            cx.listener(|this, _, _, cx| {
                this.undo_shell_rc_card(cx);
            }),
        ));
    } else if card.preview_open {
        if card.has_auto_changes() {
            actions = actions.child(primary_button(
                "shell-rc-apply",
                "授权写入",
                palette,
                cx.listener(|this, _, _, cx| {
                    this.apply_shell_rc_card(cx);
                }),
            ));
        }
    } else {
        actions = actions.child(primary_button(
            "shell-rc-preview",
            "查看改动",
            palette,
            cx.listener(|this, _, _, cx| {
                this.preview_shell_rc_card(cx);
            }),
        ));
    }

    floating_card(
        "建议在 Tarmac 会话内禁用自动 tmux",
        body.into_any_element(),
        actions.into_any_element(),
        palette,
    )
}

pub(crate) fn primary_button<F>(
    id: &'static str,
    label: &'static str,
    palette: &ThemePalette,
    on_click: F,
) -> AnyElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
{
    div()
        .id(id)
        .px(px(14.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(palette.sys_blue)
        .text_size(px(12.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::color(0xffffff))
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

pub(crate) fn secondary_button<F>(
    id: &'static str,
    label: &'static str,
    palette: &ThemePalette,
    on_click: F,
) -> AnyElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
{
    let hover_bg = palette.fill_hover;
    div()
        .id(id)
        .px(px(13.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(palette.surface_2)
        .border_1()
        .border_color(palette.hairline_strong)
        .text_size(px(12.5))
        .text_color(palette.text_primary)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

fn card_shadow(palette: &ThemePalette) -> Vec<BoxShadow> {
    let shadow_color = if palette.mode.is_dark() {
        with_alpha(gpui::rgb(0x000000).into(), 0.56)
    } else {
        with_alpha(gpui::rgb(0x0f172a).into(), 0.18)
    };
    vec![BoxShadow {
        color: shadow_color,
        offset: point(px(0.0), px(16.0)),
        blur_radius: px(36.0),
        spread_radius: px(0.0),
        inset: false,
    }]
}

fn floating_card(
    title: &str,
    body: AnyElement,
    actions: AnyElement,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .absolute()
        .right(px(18.0))
        .bottom(px(18.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .w(px(430.0))
        .p(px(16.0))
        .rounded(px(14.0))
        .bg(palette.popover_bg)
        .border_1()
        .border_color(palette.popover_border)
        .shadow(card_shadow(palette))
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.text_primary)
                .child(title.to_owned()),
        )
        .child(body)
        .child(actions)
        .into_any_element()
}

pub(crate) fn modal_frame(
    title: &str,
    body: &str,
    actions: AnyElement,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(palette.scrim)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .w(px(476.0))
                .p(px(20.0))
                .rounded(px(14.0))
                .bg(palette.popover_bg)
                .border_1()
                .border_color(palette.popover_border)
                .shadow(card_shadow(palette))
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(title.to_owned()),
                )
                .when(!body.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(12.5))
                            .text_color(palette.text_secondary)
                            .child(body.to_owned()),
                    )
                })
                .child(actions),
        )
        .into_any_element()
}
