//! Right panel view model (ported from `apps/desktop/src/panels.ts` `historyModel`).

use tarmac_proto::{Activity, SessionInfo};

use crate::time::format_time_hhmm;

pub fn activity_label(activity: Activity) -> &'static str {
    match activity {
        Activity::Running => "运行中",
        Activity::Working => "工作中",
        Activity::Permission => "等待授权",
        Activity::Waiting => "等待输入",
        Activity::Idle => "空闲",
        Activity::Exited => "已退出",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecordView {
    pub id: String,
    pub time: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryModel {
    pub records: Vec<HistoryRecordView>,
    pub diagnostics: Vec<(&'static str, String)>,
    pub alerts: Vec<String>,
    pub notes: Vec<String>,
}

pub fn history_model(info: Option<&SessionInfo>, utc_offset_minutes: i32) -> HistoryModel {
    let Some(info) = info else {
        return HistoryModel {
            records: Vec::new(),
            diagnostics: vec![("状态", "无运行中的会话".to_owned())],
            alerts: Vec::new(),
            notes: Vec::new(),
        };
    };
    let fg_provider = info.foreground.as_ref().and_then(|fg| fg.provider);
    let foreign = info
        .agent
        .as_ref()
        .is_some_and(|agent| Some(agent.provider) != fg_provider);

    let activity = if !info.alive {
        match info.exit_code {
            Some(code) => format!("已退出（{code}）"),
            None => "已退出（未知）".to_owned(),
        }
    } else if foreign {
        "运行中".to_owned()
    } else if let Some(agent) = &info.agent {
        activity_label(agent.activity).to_owned()
    } else if fg_provider.is_some() {
        "运行中".to_owned()
    } else {
        "Shell".to_owned()
    };

    let mut notes = Vec::new();
    if let Some(note) = &info.history.display_note
        && !note.is_empty()
    {
        notes.push(note.clone());
    }
    if let Some(reason) = info.agent.as_ref().and_then(|a| a.reason.as_ref())
        && !reason.is_empty()
    {
        notes.push(reason.clone());
    }
    if !info.hooks.verified {
        notes.push("输入记录尚未接入".to_owned());
    }

    let mut alerts = Vec::new();
    if let Some(err) = &info.error
        && !err.is_empty()
    {
        alerts.push(err.clone());
    }
    if let Some(err) = &info.hooks.error
        && !err.is_empty()
    {
        alerts.push(err.clone());
    }
    if let Some(err) = &info.hooks.config_error
        && !err.is_empty()
    {
        alerts.push(format!("配置检测：{err}"));
    }
    if let Some(err) = &info.history.error
        && !err.is_empty()
    {
        alerts.push(err.clone());
    }

    let records = if foreign {
        Vec::new()
    } else {
        info.history
            .records
            .iter()
            .map(|r| HistoryRecordView {
                id: r.event_id.clone(),
                time: format_time_hhmm(&r.at, utc_offset_minutes),
                text: r.prompt.trim().to_owned(),
            })
            .collect()
    };

    let hooks_status = if info.hooks.verified {
        "已验证"
    } else if info.hooks.configured {
        "待验证"
    } else {
        "未配置"
    };

    HistoryModel {
        records,
        diagnostics: vec![
            ("状态", format!("{activity} · PID {}", info.pid)),
            ("hooks", hooks_status.to_owned()),
            ("恢复", "结构化快照".to_owned()),
        ],
        alerts,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tarmac_proto::{AgentView, Foreground, HistoryView, HookHealth, InputRecord, Provider};

    fn base_info() -> SessionInfo {
        SessionInfo {
            session_id: "s".to_owned(),
            instance_id: "i".to_owned(),
            pid: 42,
            command: "/bin/zsh".to_owned(),
            args: vec!["-l".to_owned()],
            cwd: "/p/start".to_owned(),
            cols: 80,
            rows: 24,
            alive: true,
            exit_code: None,
            error: None,
            foreground: Some(Foreground {
                pid: 43,
                name: "codex".to_owned(),
                cwd: "/p/my-app".to_owned(),
                provider: Some(Provider::Codex),
                profile: None,
            }),
            shell_takeover: None,
            usage: None,
            usage_error: None,
            agent: None,
            hooks: HookHealth {
                configured: true,
                verified: false,
                source: None,
                config_error: Some("Invalid JSON".to_owned()),
                last_success_at: None,
                error: None,
            },
            history: HistoryView {
                records: vec![InputRecord {
                    event_id: "e".to_owned(),
                    provider: Provider::Codex,
                    agent_session_id: "a".to_owned(),
                    seq: 1,
                    at: "2026-11-13T12:05:00Z".to_owned(),
                    prompt: "\n  first line\nsecond".to_owned(),
                    tarmac_session_id: None,
                }],
                read_seq: 0,
                unread: 2,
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
    fn history_model_lists_records_diagnostics_alerts_and_foreign_isolation() {
        let model = history_model(Some(&base_info()), 0);
        assert_eq!(model.records[0].time, "12:05");
        assert_eq!(model.records[0].text, "first line\nsecond");
        assert_eq!(
            model.diagnostics,
            vec![
                ("状态", "运行中 · PID 42".to_owned()),
                ("hooks", "待验证".to_owned()),
                ("恢复", "结构化快照".to_owned()),
            ]
        );
        assert_eq!(model.alerts, vec!["配置检测：Invalid JSON"]);
        assert!(model.notes.iter().any(|n| n == "输入记录尚未接入"));

        assert_eq!(
            history_model(None, 0).diagnostics,
            vec![("状态", "无运行中的会话".to_owned())]
        );

        let mut exited = base_info();
        exited.alive = false;
        exited.exit_code = Some(127);
        assert_eq!(
            history_model(Some(&exited), 0).diagnostics[0].1,
            "已退出（127） · PID 42"
        );

        let mut foreign = base_info();
        foreign.foreground.as_mut().unwrap().provider = Some(Provider::Kimi);
        foreign.agent = Some(AgentView {
            provider: Provider::Codex,
            agent_session_id: "old".to_owned(),
            agent_run_id: "43".to_owned(),
            activity: Activity::Permission,
            reason: None,
            turn_id: None,
            pending_tools: Vec::new(),
        });
        assert!(history_model(Some(&foreign), 0).records.is_empty());
    }
}
