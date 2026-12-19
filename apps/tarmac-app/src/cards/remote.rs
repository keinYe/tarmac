//! Remote host dialogs: add/edit host, checklist & first-time password onboarding,
//! single-file `tarmac` auto-push confirmation, and remove-host confirmation
//! (`docs/app-remote-spec.md`).

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gpui::{AnyElement, Context, KeyDownEvent, div, prelude::*, px};

use crate::app::TarmacAppView;
use crate::remote::config::{HostConfig, HostDraft, valid_draft};
use crate::remote::first_connect::{ProbeResult, ProbeStatus};
use crate::remote::hosts::CheckResult;
use crate::remote::push::PushPlan;
use crate::theme::{self, ThemePalette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogField {
    Name,
    Address,
    User,
    Port,
    Command,
    Password,
}

#[derive(Debug, Clone)]
pub struct HostDialogState {
    pub editing_id: Option<String>,
    pub name: String,
    pub address: String,
    pub user: String,
    pub port: String,
    pub command: String,
    pub ssh_compression: bool,
    pub password: String,
    pub active_field: DialogField,
    pub checking: bool,
    pub check_result: Option<CheckResult>,
    pub first_connect_step: bool,
    pub probing: bool,
    pub probe: Option<(ProbeResult, String)>,
    pub deploying: bool,
    pub error: Option<String>,
}

impl HostDialogState {
    pub fn new_add() -> Self {
        Self {
            editing_id: None,
            name: String::new(),
            address: String::new(),
            user: String::new(),
            port: String::new(),
            command: String::new(),
            ssh_compression: true,
            password: String::new(),
            active_field: DialogField::Address,
            checking: false,
            check_result: None,
            first_connect_step: false,
            probing: false,
            probe: None,
            deploying: false,
            error: None,
        }
    }

    pub fn new_edit(cfg: &HostConfig) -> Self {
        Self {
            editing_id: Some(cfg.id.clone()),
            name: cfg.name.clone(),
            address: cfg.address.clone(),
            user: cfg.user.clone().unwrap_or_default(),
            port: cfg.port.map(|p| p.to_string()).unwrap_or_default(),
            command: cfg.command.clone().unwrap_or_default(),
            ssh_compression: cfg.ssh_compression.unwrap_or(true),
            password: String::new(),
            active_field: DialogField::Name,
            checking: false,
            check_result: None,
            first_connect_step: false,
            probing: false,
            probe: None,
            deploying: false,
            error: None,
        }
    }

    pub fn draft(&self) -> Result<HostDraft, String> {
        let port = if self.port.trim().is_empty() {
            None
        } else {
            let p: u16 = self
                .port
                .trim()
                .parse()
                .map_err(|_| "端口必须是 1～65535 的整数".to_owned())?;
            if p == 0 {
                return Err("端口必须是 1～65535 的整数".to_owned());
            }
            Some(p)
        };
        let address = self.address.trim().to_owned();
        let name = if self.name.trim().is_empty() {
            address.clone()
        } else {
            self.name.trim().to_owned()
        };
        let draft = HostDraft {
            name,
            address,
            user: (!self.user.trim().is_empty()).then(|| self.user.trim().to_owned()),
            port,
            command: (!self.command.trim().is_empty()).then(|| self.command.trim().to_owned()),
            ssh_compression: Some(self.ssh_compression),
        };
        if !valid_draft(&draft) {
            return Err("主机配置格式无效（不能包含空格、控制字符或以 - 开头）".to_owned());
        }
        Ok(draft)
    }

    pub fn cycle_field(&mut self, reverse: bool) {
        let order: &[DialogField] = if self.first_connect_step {
            &[DialogField::Password]
        } else {
            &[
                DialogField::Name,
                DialogField::Address,
                DialogField::User,
                DialogField::Port,
                DialogField::Command,
            ]
        };
        let idx = order
            .iter()
            .position(|f| *f == self.active_field)
            .unwrap_or(0);
        let next = if reverse {
            (idx + order.len() - 1) % order.len()
        } else {
            (idx + 1) % order.len()
        };
        self.active_field = order[next];
    }

    pub fn active_text_mut(&mut self) -> &mut String {
        match self.active_field {
            DialogField::Name => &mut self.name,
            DialogField::Address => &mut self.address,
            DialogField::User => &mut self.user,
            DialogField::Port => &mut self.port,
            DialogField::Command => &mut self.command,
            DialogField::Password => &mut self.password,
        }
    }

    pub fn paste_text(&mut self, raw: &str) {
        let filtered: String = raw.chars().filter(|c| !c.is_control()).collect();
        if !filtered.is_empty() {
            self.active_text_mut().push_str(&filtered);
        }
    }

    pub fn handle_key_down(&mut self, event: &KeyDownEvent) -> DialogKeyOutcome {
        let ks = &event.keystroke;
        if ks.key == "escape" {
            self.password.clear();
            return DialogKeyOutcome::Close;
        }
        if (ks.modifiers.control || ks.modifiers.platform)
            && !ks.modifiers.alt
            && ks.key.eq_ignore_ascii_case("v")
        {
            return DialogKeyOutcome::Paste;
        }
        if ks.modifiers.control
            && !ks.modifiers.alt
            && !ks.modifiers.platform
            && ks.key.eq_ignore_ascii_case("u")
        {
            self.active_text_mut().clear();
            return DialogKeyOutcome::Handled;
        }
        if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
            return DialogKeyOutcome::Ignored;
        }
        match ks.key.as_str() {
            "tab" => {
                self.cycle_field(ks.modifiers.shift);
                DialogKeyOutcome::Handled
            }
            "backspace" => {
                self.active_text_mut().pop();
                DialogKeyOutcome::Handled
            }
            "space" => {
                self.active_text_mut().push(' ');
                DialogKeyOutcome::Handled
            }
            _ => {
                if let Some(ch) = &ks.key_char
                    && !ch.chars().any(char::is_control)
                {
                    self.active_text_mut().push_str(ch);
                    return DialogKeyOutcome::Handled;
                }
                DialogKeyOutcome::Ignored
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKeyOutcome {
    Ignored,
    Handled,
    Paste,
    Close,
}

#[derive(Debug, Clone)]
pub struct PushPromptState {
    pub host_id: String,
    pub host_name: String,
    pub address: String,
    pub remote_version: Option<String>,
    pub plan: Option<PushPlan>,
    pub in_progress: bool,
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveHostPromptState {
    pub host_id: String,
    pub host_name: String,
    pub address: String,
    pub host_online: bool,
    pub revoke_key: bool,
    pub in_progress: bool,
    pub error: Option<String>,
}

pub fn render_host_dialog(
    dialog: &HostDialogState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let title = if dialog.editing_id.is_some() {
        "编辑远程主机"
    } else {
        "添加远程主机"
    };

    let mut content = div().flex().flex_col().gap(px(8.0));

    if !dialog.first_connect_step {
        content = content
            .child(input_row(
                "host-f-name",
                "名称",
                &dialog.name,
                "例如 workstation",
                false,
                dialog.active_field == DialogField::Name,
                palette,
                cx.listener(|this, _, _, cx| this.set_host_dialog_field(DialogField::Name, cx)),
            ))
            .child(input_row(
                "host-f-addr",
                "地址/别名",
                &dialog.address,
                "IP、域名或 ~/.ssh/config 别名",
                false,
                dialog.active_field == DialogField::Address,
                palette,
                cx.listener(|this, _, _, cx| this.set_host_dialog_field(DialogField::Address, cx)),
            ))
            .child(input_row(
                "host-f-user",
                "用户名",
                &dialog.user,
                "留空使用默认用户",
                false,
                dialog.active_field == DialogField::User,
                palette,
                cx.listener(|this, _, _, cx| this.set_host_dialog_field(DialogField::User, cx)),
            ))
            .child(input_row(
                "host-f-port",
                "端口",
                &dialog.port,
                "22",
                false,
                dialog.active_field == DialogField::Port,
                palette,
                cx.listener(|this, _, _, cx| this.set_host_dialog_field(DialogField::Port, cx)),
            ))
            .child(input_row(
                "host-f-cmd",
                "远端命令",
                &dialog.command,
                "留空使用 ~/.local/share/tarmac/<版本>/tarmac bridge",
                false,
                dialog.active_field == DialogField::Command,
                palette,
                cx.listener(|this, _, _, cx| this.set_host_dialog_field(DialogField::Command, cx)),
            ))
            .child(div().flex().child(super::secondary_button(
                "host-ssh-compression",
                if dialog.ssh_compression {
                    "SSH 压缩：开启"
                } else {
                    "SSH 压缩：关闭"
                },
                palette,
                cx.listener(|this, _, _, cx| this.toggle_host_ssh_compression(cx)),
            )));
    } else {
        let probe_box = match &dialog.probe {
            Some((probe, known_name)) => {
                let status_line = match probe.status {
                    ProbeStatus::Unknown => format!("首次连接主机 {known_name}，请核对公钥指纹："),
                    ProbeStatus::Match => format!("主机 {known_name} 指纹匹配："),
                    ProbeStatus::Changed => format!(
                        "警告：主机 {known_name} 指纹已变化（原 {}）！新指纹：",
                        probe.previous.join(", ")
                    ),
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(px(9.0))
                    .rounded(px(9.0))
                    .bg(palette.surface_2)
                    .border_1()
                    .border_color(if probe.status == ProbeStatus::Changed {
                        palette.sys_red
                    } else {
                        palette.hairline
                    })
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(if probe.status == ProbeStatus::Changed {
                                palette.sys_red
                            } else {
                                palette.text_secondary
                            })
                            .child(status_line),
                    )
                    .child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(11.0))
                            .text_color(palette.text_primary)
                            .child(format!("{} {}", probe.key.key_type, probe.key.fingerprint)),
                    )
            }
            None => div()
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(if dialog.probing {
                    "正在获取主机公钥指纹…"
                } else {
                    "尚未获取主机指纹"
                }),
        };
        content = content.child(probe_box).child(input_row(
            "host-f-pw",
            "一次性密码",
            &dialog.password,
            "仅本次部署公钥使用，不保存、不写入日志",
            true,
            dialog.active_field == DialogField::Password,
            palette,
            cx.listener(|this, _, _, cx| this.set_host_dialog_field(DialogField::Password, cx)),
        ));
    }

    if let Some(res) = &dialog.check_result {
        let mut steps_box = div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .p(px(9.0))
            .rounded(px(9.0))
            .bg(palette.surface_2)
            .border_1()
            .border_color(palette.hairline);
        for step in &res.steps {
            let mark = if step.ok { "✓" } else { "✗" };
            let col = if step.ok {
                palette.sys_green
            } else {
                palette.sys_red
            };
            let mut text = format!("{mark} {}", step.label);
            if let Some(detail) = &step.detail {
                text.push_str(&format!(" — {detail}"));
            }
            steps_box = steps_box.child(div().text_size(px(11.0)).text_color(col).child(text));
        }
        content = content.child(steps_box);
    }

    if let Some(err) = &dialog.error {
        content = content.child(
            div()
                .text_size(px(11.5))
                .text_color(palette.sys_red)
                .child(err.clone()),
        );
    }

    let mut actions = div().flex().flex_row().justify_end().gap(px(8.0));
    actions = actions.child(super::secondary_button(
        "host-dlg-cancel",
        "取消",
        palette,
        cx.listener(|this, _, _, cx| this.close_host_dialog(cx)),
    ));

    if dialog.first_connect_step {
        actions = actions.child(super::secondary_button(
            "host-dlg-back",
            "返回",
            palette,
            cx.listener(|this, _, _, cx| this.leave_first_connect_step(cx)),
        ));
        if dialog.probe.is_some() && !dialog.deploying {
            actions = actions.child(super::primary_button(
                "host-dlg-deploy",
                "接受指纹并部署密钥",
                palette,
                cx.listener(|this, _, _, cx| this.submit_first_connect(cx)),
            ));
        }
    } else {
        if let Some(check) = &dialog.check_result {
            if check.first_connect {
                actions = actions.child(super::secondary_button(
                    "host-dlg-first-connect",
                    "首次连接（密码部署密钥）",
                    palette,
                    cx.listener(|this, _, _, cx| this.enter_first_connect_step(cx)),
                ));
            }
            if check.ok {
                actions = actions.child(super::primary_button(
                    "host-dlg-save",
                    "保存主机",
                    palette,
                    cx.listener(|this, _, _, cx| this.save_host_dialog(cx)),
                ));
            }
        }
        if !dialog.checking && dialog.check_result.as_ref().is_none_or(|c| !c.ok) {
            actions = actions.child(super::primary_button(
                "host-dlg-check",
                "连接并检查",
                palette,
                cx.listener(|this, _, _, cx| this.check_host_dialog(cx)),
            ));
        }
    }

    super::modal_frame(
        title,
        "通过系统 ssh 连接远端 tarmac bridge；首次密码登录由 russh 完成。",
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(content)
            .child(actions)
            .into_any_element(),
        palette,
    )
}

pub fn render_push_prompt(
    prompt: &PushPromptState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut body = div().flex().flex_col().gap(px(8.0));
    let ver_desc = prompt
        .remote_version
        .as_deref()
        .map(|v| format!("远端版本 {v}"))
        .unwrap_or_else(|| "远端未找到对应版本".to_owned());
    body = body.child(
        div()
            .text_size(px(12.0))
            .text_color(palette.text_secondary)
            .child(format!(
                "目标主机：{}（{}） · {}",
                prompt.host_name, prompt.address, ver_desc
            )),
    );

    if let Some(plan) = &prompt.plan {
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(9.0))
                .rounded(px(9.0))
                .bg(palette.surface_2)
                .border_1()
                .border_color(palette.hairline)
                .font_family(theme::FONT_MONO)
                .text_size(px(11.0))
                .text_color(palette.text_primary)
                .child(format!("目标路径：{}", plan.remote_binary))
                .child(format!(
                    "版本：{} · 大小：{} KiB",
                    plan.version,
                    plan.byte_len / 1024
                ))
                .child(format!("SHA-256：{}", &plan.sha256[..16])),
        );
    } else if prompt.error.is_none() {
        body = body.child(
            div()
                .text_size(px(12.0))
                .text_color(palette.text_tertiary)
                .child("正在准备本地 Linux x64 二进制校验信息…"),
        );
    }

    if let Some(err) = &prompt.error {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(palette.sys_red)
                .child(err.clone()),
        );
    }

    let mut actions = div().flex().flex_row().justify_end().gap(px(8.0));
    actions = actions.child(super::secondary_button(
        "push-cancel",
        if prompt.in_progress {
            "中止推送"
        } else {
            "取消"
        },
        palette,
        cx.listener(|this, _, _, cx| this.cancel_push_prompt(cx)),
    ));
    if prompt.plan.is_some() && !prompt.in_progress {
        actions = actions.child(super::primary_button(
            "push-confirm",
            "确认推送并重连",
            palette,
            cx.listener(|this, _, _, cx| this.confirm_push_prompt(cx)),
        ));
    }

    super::modal_frame(
        "推送同版本 Tarmac 到远程主机",
        "将先校验远端架构为 Linux x86_64，上传后校验 SHA-256 再原子替换；不会覆盖正在运行的旧版本。",
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(body)
            .child(actions)
            .into_any_element(),
        palette,
    )
}

pub fn render_remove_host_prompt(
    prompt: &RemoveHostPromptState,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut body = div().flex().flex_col().gap(px(8.0)).child(
        div()
            .text_size(px(12.0))
            .text_color(palette.text_secondary)
            .child(format!(
                "移除主机「{}（{}）」不会结束对方正在运行的会话。",
                prompt.host_name, prompt.address
            )),
    );

    if prompt.host_online {
        let mark = if prompt.revoke_key { "☑" } else { "☐" };
        body = body.child(
            div()
                .id("remove-revoke-toggle")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.toggle_remove_revoke_key(cx)))
                .text_size(px(12.0))
                .text_color(palette.text_primary)
                .child(format!(
                    "{mark} 同时删除对方 authorized_keys 中的 Tarmac 公钥"
                )),
        );
    }

    if let Some(err) = &prompt.error {
        body = body.child(
            div()
                .text_size(px(11.5))
                .text_color(palette.sys_red)
                .child(err.clone()),
        );
    }

    let mut actions = div().flex().flex_row().justify_end().gap(px(8.0));
    actions = actions.child(super::secondary_button(
        "remove-host-cancel",
        "取消",
        palette,
        cx.listener(|this, _, _, cx| this.cancel_remove_host(cx)),
    ));
    if !prompt.in_progress {
        actions = actions.child(super::primary_button(
            "remove-host-confirm",
            "确认移除",
            palette,
            cx.listener(|this, _, _, cx| this.confirm_remove_host(cx)),
        ));
    }

    super::modal_frame(
        "从列表移除远程主机",
        "",
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(body)
            .child(actions)
            .into_any_element(),
        palette,
    )
}

#[allow(clippy::too_many_arguments)]
fn input_row(
    id: &'static str,
    label: &'static str,
    value: &str,
    placeholder: &'static str,
    masked: bool,
    active: bool,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let display = if value.is_empty() {
        placeholder.to_owned()
    } else if masked {
        "•".repeat(value.chars().count())
    } else {
        value.to_owned()
    };
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .on_click(on_click)
        .child(
            div()
                .w(px(78.0))
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .px(px(9.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(palette.surface_2)
                .border_1()
                .border_color(if active {
                    palette.sys_blue
                } else {
                    palette.hairline_strong
                })
                .font_family(theme::FONT_MONO)
                .text_size(px(12.0))
                .text_color(if value.is_empty() {
                    palette.text_tertiary
                } else {
                    palette.text_primary
                })
                .overflow_hidden()
                .whitespace_nowrap()
                .child(display),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{DialogField, DialogKeyOutcome, HostDialogState};
    use gpui::{KeyDownEvent, Keystroke, Modifiers};

    fn key_event(key: &str, key_char: Option<&str>, modifiers: Modifiers) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: Keystroke {
                modifiers,
                key: key.to_owned(),
                key_char: key_char.map(str::to_owned),
            },
            is_held: false,
            prefer_character_input: false,
        }
    }

    #[test]
    fn host_dialog_escape_clears_password_and_requests_close() {
        let mut dlg = HostDialogState::new_add();
        dlg.password = "temp-secret".to_owned();
        let outcome = dlg.handle_key_down(&key_event("escape", None, Modifiers::default()));
        assert_eq!(outcome, DialogKeyOutcome::Close);
        assert!(dlg.password.is_empty());
    }

    #[test]
    fn host_dialog_ctrl_u_clears_only_active_field() {
        let mut dlg = HostDialogState::new_add();
        dlg.address = "10.0.0.2".to_owned();
        dlg.user = "dev".to_owned();
        dlg.active_field = DialogField::Address;

        let mods = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            dlg.handle_key_down(&key_event("u", None, mods)),
            DialogKeyOutcome::Handled
        );
        assert!(dlg.address.is_empty());
        assert_eq!(dlg.user, "dev");
    }

    #[test]
    fn host_dialog_paste_shortcut_and_sanitization() {
        let mut dlg = HostDialogState::new_add();
        dlg.active_field = DialogField::Address;

        let ctrl_v = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            dlg.handle_key_down(&key_event("v", None, ctrl_v)),
            DialogKeyOutcome::Paste
        );

        let cmd_v = Modifiers {
            platform: true,
            ..Modifiers::default()
        };
        assert_eq!(
            dlg.handle_key_down(&key_event("V", None, cmd_v)),
            DialogKeyOutcome::Paste
        );

        dlg.paste_text("192.168.1.10\r\n\t");
        assert_eq!(dlg.address, "192.168.1.10");
    }
}
