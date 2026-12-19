//! Right panel view model (ported from `apps/desktop/src/panels.ts` `historyModel`).

use tarmac_proto::{Activity, ReasoningEffort, SessionInfo};

use crate::time::{civil_from_ms, days_from_civil, format_time_hhmm, parse_iso_ms};
use crate::titlebar::model::{TokenUsageView, token_usage_model};

#[derive(Debug, Clone, PartialEq)]
pub struct InspectorModel {
    pub history: HistoryModel,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub usage: Option<TokenUsageView>,
}

pub fn inspector_model(
    info: Option<&SessionInfo>,
    now_ms: i64,
    utc_offset_minutes: i32,
) -> InspectorModel {
    let history = history_model(info, now_ms, utc_offset_minutes);
    let Some(info) = info else {
        return InspectorModel {
            history,
            model: None,
            reasoning_effort: None,
            usage: None,
        };
    };
    let fg_provider = info.foreground.as_ref().and_then(|fg| fg.provider);
    let foreign = info
        .agent
        .as_ref()
        .is_some_and(|agent| Some(agent.provider) != fg_provider);
    let (model, reasoning_effort) = if fg_provider.is_some() && !foreign {
        let m = info
            .agent
            .as_ref()
            .and_then(|a| a.model.clone())
            .filter(|s| !s.trim().is_empty());
        let e = info.agent.as_ref().and_then(|a| a.reasoning_effort);
        (m, e)
    } else {
        (None, None)
    };
    let usage = token_usage_model(Some(info), now_ms, utc_offset_minutes);
    InspectorModel {
        history,
        model,
        reasoning_effort,
        usage,
    }
}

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
    pub day_group: String,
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

pub fn day_group_label(iso: &str, now_ms: i64, utc_offset_minutes: i32) -> String {
    let Some(at_ms) = parse_iso_ms(iso) else {
        return "日期未知".to_owned();
    };
    let (ry, rm, rd, _, _) = civil_from_ms(at_ms, utc_offset_minutes);
    let (ny, nm, nd, _, _) = civil_from_ms(now_ms, utc_offset_minutes);
    let rec_days = days_from_civil(ry, i64::from(rm), i64::from(rd));
    let now_days = days_from_civil(ny, i64::from(nm), i64::from(nd));
    match now_days - rec_days {
        0 => "今天".to_owned(),
        1 => "昨天".to_owned(),
        _ => format!("{ry:04}-{rm:02}-{rd:02}"),
    }
}

pub fn history_model(
    info: Option<&SessionInfo>,
    now_ms: i64,
    utc_offset_minutes: i32,
) -> HistoryModel {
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
                day_group: day_group_label(&r.at, now_ms, utc_offset_minutes),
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
        let now_same_day = parse_iso_ms("2026-11-13T18:00:00Z").unwrap();
        let model = history_model(Some(&base_info()), now_same_day, 0);
        assert_eq!(model.records[0].day_group, "今天");
        assert_eq!(model.records[0].time, "12:05");
        assert_eq!(model.records[0].text, "first line\nsecond");

        let now_next_day = parse_iso_ms("2026-11-14T08:00:00Z").unwrap();
        assert_eq!(
            history_model(Some(&base_info()), now_next_day, 0).records[0].day_group,
            "昨天"
        );
        let now_later = parse_iso_ms("2026-11-20T08:00:00Z").unwrap();
        assert_eq!(
            history_model(Some(&base_info()), now_later, 0).records[0].day_group,
            "2026-11-13"
        );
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
            history_model(None, now_same_day, 0).diagnostics,
            vec![("状态", "无运行中的会话".to_owned())]
        );

        let mut exited = base_info();
        exited.alive = false;
        exited.exit_code = Some(127);
        assert_eq!(
            history_model(Some(&exited), now_same_day, 0).diagnostics[0].1,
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
            model: None,
            reasoning_effort: None,
        });
        assert!(
            history_model(Some(&foreign), now_same_day, 0)
                .records
                .is_empty()
        );
    }

    #[test]
    fn inspector_model_exposes_model_effort_context_tokens_and_hides_for_foreign_or_shell() {
        use tarmac_proto::{ContextUsage, TokenUsage};

        let mut info = base_info();
        info.agent = Some(AgentView {
            provider: Provider::Codex,
            agent_session_id: "a1".to_owned(),
            agent_run_id: "43".to_owned(),
            activity: Activity::Waiting,
            reason: None,
            turn_id: None,
            pending_tools: Vec::new(),
            model: Some("gpt-5.4".to_owned()),
            reasoning_effort: Some(ReasoningEffort::XHigh),
        });
        info.usage = Some(TokenUsage {
            provider: Provider::Codex,
            agent_session_id: "a1".to_owned(),
            agent_run_id: "43".to_owned(),
            total_tokens: 120_000,
            input_tokens: 100_000,
            output_tokens: 20_000,
            cache_read_tokens: 80_000,
            cache_write_tokens: 0,
            scope: None,
            rate_limits: None,
            context: Some(ContextUsage {
                used_tokens: 150_000,
                limit_tokens: Some(200_000),
                used_percent: Some(75.0),
            }),
        });

        let model = inspector_model(Some(&info), 1_700_000_000_000, 0);
        assert_eq!(model.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(model.reasoning_effort, Some(ReasoningEffort::XHigh));
        let usage = model.usage.as_ref().expect("usage present");
        assert_eq!(usage.cache_hit_percent, Some(80.0));
        assert_eq!(
            usage.context.as_ref().and_then(|c| c.used_percent),
            Some(75.0)
        );

        // Native shell clears model & effort.
        let mut shell = info.clone();
        shell.foreground.as_mut().unwrap().provider = None;
        let shell_model = inspector_model(Some(&shell), 1_700_000_000_000, 0);
        assert_eq!(shell_model.model, None);
        assert_eq!(shell_model.reasoning_effort, None);
    }
}
