//! JSON shapes of every request and event (spec sections 2.3, 2.4) and their round trips.

use serde_json::{Value, json};
use tarmac_proto::*;

fn request_roundtrip(request: Request, expected: Value) {
    let frame = RequestFrame {
        id: "7".to_owned(),
        request,
    };
    let line = encode_frame(&frame).unwrap();
    assert_eq!(line.last(), Some(&b'\n'));
    let written: Value = serde_json::from_slice(&line).unwrap();
    let mut expected = expected;
    let object = expected.as_object_mut().unwrap();
    object.insert("v".to_owned(), json!(PROTOCOL_VERSION));
    object.insert("id".to_owned(), json!("7"));
    assert_eq!(written, expected);
    let kind = written["type"].as_str().unwrap();
    assert!(Request::TYPES.contains(&kind), "{kind} is listed");
    assert_eq!(
        RequestFrame::decode(&line[..line.len() - 1]).unwrap(),
        frame
    );
}

fn event_roundtrip(event: ServerEvent, expected: Value) {
    let frame = ServerFrame::Event(event);
    let line = encode_frame(&frame).unwrap();
    let written: Value = serde_json::from_slice(&line).unwrap();
    let mut expected = expected;
    expected
        .as_object_mut()
        .unwrap()
        .insert("v".to_owned(), json!(PROTOCOL_VERSION));
    assert_eq!(written, expected);
    let kind = written["type"].as_str().unwrap();
    assert!(ServerEvent::TYPES.contains(&kind), "{kind} is listed");
    assert_eq!(ServerFrame::decode(&line[..line.len() - 1]).unwrap(), frame);
}

fn ids() -> (String, String) {
    ("S".to_owned(), "I".to_owned())
}

#[test]
fn usage_project_filter_distinguishes_all_unknown_and_invalid() {
    let all: UsageSummaryRequest =
        serde_json::from_value(json!({"boundariesUtcMs": [0, 86400000]})).unwrap();
    assert_eq!(all.project_path, UsageProjectFilter::All);
    let unknown: UsageSummaryRequest =
        serde_json::from_value(json!({"boundariesUtcMs": [0, 86400000], "projectPath": null}))
            .unwrap();
    assert_eq!(unknown.project_path, UsageProjectFilter::Unknown);
    let invalid: UsageSummaryRequest =
        serde_json::from_value(json!({"boundariesUtcMs": [0, 86400000], "projectPath": 7}))
            .unwrap();
    assert_eq!(invalid.project_path, UsageProjectFilter::Invalid);
}

#[test]
fn usage_costs_and_models_are_optional_additions_to_the_summary() {
    let amounts = json!({
        "inputTokens": 3, "outputTokens": 1, "cacheReadTokens": 0, "cacheWriteTokens": 0,
        "totalTokens": 4
    });
    let mut totals = json!({
        "usage": amounts, "recordCount": 1, "observedDate": amounts, "partial": amounts
    });
    let mut summary = json!({
        "totals": totals, "days": [totals], "byAgent": [], "byProject": [],
        "unknownDate": totals, "otherProjects": totals, "collectionState": "ready"
    });
    // A daemon without model statistics: the fields are absent, not zero.
    let legacy: UsageSummaryResult = serde_json::from_value(summary.clone()).unwrap();
    assert_eq!(legacy.totals.cost, None);
    assert_eq!(legacy.by_model, None);
    assert_eq!(legacy.other_models, None);
    assert_eq!(legacy.prices_as_of, None);
    assert_eq!(serde_json::to_value(&legacy).unwrap(), summary);

    totals["cost"] = json!({"microUsd": 1500, "pricedTokens": 4});
    summary["totals"] = totals.clone();
    summary["byModel"] = json!([
        {"model": "claude-opus-5-6", "totals": totals}, {"model": null, "totals": totals}
    ]);
    summary["otherModels"] = totals;
    summary["pricesAsOf"] = json!("2026-12-27");
    let current: UsageSummaryResult = serde_json::from_value(summary.clone()).unwrap();
    assert_eq!(
        current.totals.cost,
        Some(UsageCost {
            micro_usd: 1500,
            priced_tokens: 4
        })
    );
    assert_eq!(current.by_model.as_ref().unwrap()[1].model, None);
    assert_eq!(serde_json::to_value(&current).unwrap(), summary);
}

#[test]
fn desktop_registered_advertises_camel_case_capability_and_reads_legacy_shape() {
    let current = serde_json::to_value(DesktopRegistered {
        desktops: 1,
        usage_stats_version: Some(USAGE_STATS_VERSION),
        git_history_version: Some(GIT_HISTORY_VERSION),
        terminal_theme_version: Some(TERMINAL_THEME_VERSION),
    })
    .unwrap();
    assert_eq!(
        current,
        json!({"desktops": 1, "usageStatsVersion": 1, "gitHistoryVersion": 1, "terminalThemeVersion": 1})
    );
    let legacy: DesktopRegistered = serde_json::from_value(json!({"desktops": 1})).unwrap();
    assert_eq!(legacy.usage_stats_version, None);
    assert_eq!(legacy.git_history_version, None);
    assert_eq!(legacy.terminal_theme_version, None);
    let usage_only: DesktopRegistered =
        serde_json::from_value(json!({"desktops": 2, "usageStatsVersion": 1})).unwrap();
    assert_eq!(usage_only.usage_stats_version, Some(1));
    assert_eq!(usage_only.git_history_version, None);
    assert_eq!(usage_only.terminal_theme_version, None);
}

fn session_info() -> SessionInfo {
    SessionInfo {
        session_id: "S".to_owned(),
        instance_id: "I".to_owned(),
        pid: 1234,
        command: "/bin/zsh".to_owned(),
        args: vec!["-l".to_owned()],
        cwd: "/home/me/proj".to_owned(),
        cols: 120,
        rows: 40,
        alive: true,
        exit_code: None,
        error: None,
        foreground: Some(Foreground {
            pid: 1240,
            name: "claude".to_owned(),
            cwd: "/home/me/proj".to_owned(),
            provider: Some(Provider::Claude),
            profile: None,
        }),
        shell_takeover: Some(ShellTakeover::Tmux),
        usage: Some(TokenUsage {
            provider: Provider::Claude,
            agent_session_id: "a".to_owned(),
            agent_run_id: "r".to_owned(),
            input_tokens: 1,
            output_tokens: 2,
            cache_read_tokens: 3,
            cache_write_tokens: 4,
            total_tokens: 10,
            scope: Some(UsageScope::Observed),
            rate_limits: Some(RateLimits {
                observed_at: "2026-01-01T00:00:00Z".to_owned(),
                source: Some(RateLimitSource::Shared),
                windows: vec![RateWindow {
                    window_minutes: 300,
                    period: None,
                    used_percent: 12.5,
                    resets_at: 2_000_000_000,
                }],
            }),
            context: None,
        }),
        usage_error: None,
        agent: Some(AgentView {
            provider: Provider::Claude,
            agent_session_id: "a".to_owned(),
            agent_run_id: "r".to_owned(),
            activity: Activity::Permission,
            reason: Some("Bash".to_owned()),
            turn_id: None,
            pending_tools: vec!["Bash".to_owned()],
            model: None,
            reasoning_effort: None,
        }),
        hooks: HookHealth {
            configured: true,
            verified: false,
            source: None,
            config_error: None,
            last_success_at: None,
            error: None,
        },
        history: HistoryView {
            records: vec![InputRecord {
                event_id: "e".to_owned(),
                provider: Provider::Claude,
                agent_session_id: "a".to_owned(),
                seq: 1,
                at: "2026-01-01T00:00:00Z".to_owned(),
                prompt: "hi".to_owned(),
                tarmac_session_id: None,
            }],
            read_seq: 1,
            unread: 0,
            captured_since: None,
            error: None,
            display_note: None,
        },
        origin: Some("my-bot".to_owned()),
        title: Some("build".to_owned()),
        restore: Some(SessionRestore {
            cwd: "/home/me/proj".to_owned(),
            provider: Some(Provider::Claude),
            agent_session_id: Some("a".to_owned()),
            profile: None,
            ambiguous: false,
            restorable: true,
            cwd_exists: Some(true),
        }),
    }
}

#[test]
fn every_request_round_trips_with_v3_field_names() {
    let (s, i) = ids();
    let options = CreateOptions {
        command: "/bin/zsh".to_owned(),
        args: vec!["-l".to_owned()],
        cwd: "/home/me".to_owned(),
        cols: 80,
        rows: 24,
        env: Some([("A".to_owned(), "1".to_owned())].into()),
        provider: Some(Provider::Codex),
        origin: Some("my-bot".to_owned()),
    };
    let envelope = HookEnvelope {
        event_id: "e".to_owned(),
        session_id: s.clone(),
        instance_id: i.clone(),
        provider: Provider::Kimi,
        agent_pid: Some(10),
        hook_pid: None,
        hook_started_at: Some(1_700_000_000_000),
        payload: json!({"hook_event_name": "Stop", "nested": {"x": [1, 2]}})
            .as_object()
            .unwrap()
            .clone(),
    };
    let cases = [
        (
            Request::Auth {
                token: "t".to_owned(),
            },
            json!({"type": "auth", "token": "t"}),
        ),
        (Request::List, json!({"type": "list"})),
        (
            Request::DesktopRegister {
                app_id: Some("app".to_owned()),
                theme: Some(TerminalTheme::Light),
            },
            json!({"type": "desktop-register", "appId": "app", "theme": "light"}),
        ),
        (
            Request::DesktopRegister {
                app_id: None,
                theme: None,
            },
            json!({"type": "desktop-register"}),
        ),
        (
            Request::SetTheme {
                theme: TerminalTheme::Dark,
            },
            json!({"type": "set-theme", "theme": "dark"}),
        ),
        (
            Request::DesktopExit {
                confirmed: Some(true),
            },
            json!({"type": "desktop-exit", "confirmed": true}),
        ),
        (
            Request::Create { options },
            json!({"type": "create", "options": {"command": "/bin/zsh", "args": ["-l"], "cwd": "/home/me",
                "cols": 80, "rows": 24, "env": {"A": "1"}, "provider": "codex", "origin": "my-bot"}}),
        ),
        (
            Request::Attach {
                session_id: s.clone(),
                instance_id: i.clone(),
                if_free: Some(true),
            },
            json!({"type": "attach", "sessionId": "S", "instanceId": "I", "ifFree": true}),
        ),
        (
            Request::Detach {
                session_id: s.clone(),
                instance_id: i.clone(),
            },
            json!({"type": "detach", "sessionId": "S", "instanceId": "I"}),
        ),
        (
            Request::Ack {
                session_id: s.clone(),
                instance_id: i.clone(),
                seq: 42,
            },
            json!({"type": "ack", "sessionId": "S", "instanceId": "I", "seq": 42}),
        ),
        (
            Request::Input {
                session_id: s.clone(),
                instance_id: i.clone(),
                data: "ls\r".to_owned(),
                binary: None,
            },
            json!({"type": "input", "sessionId": "S", "instanceId": "I", "data": "ls\r"}),
        ),
        (
            Request::Input {
                session_id: s.clone(),
                instance_id: i.clone(),
                data: "AAE=".to_owned(),
                binary: Some(true),
            },
            json!({"type": "input", "sessionId": "S", "instanceId": "I", "data": "AAE=", "binary": true}),
        ),
        (
            Request::Resize {
                session_id: s.clone(),
                instance_id: i.clone(),
                cols: 100,
                rows: 30,
            },
            json!({"type": "resize", "sessionId": "S", "instanceId": "I", "cols": 100, "rows": 30}),
        ),
        (
            Request::Close {
                session_id: s.clone(),
                instance_id: i.clone(),
            },
            json!({"type": "close", "sessionId": "S", "instanceId": "I"}),
        ),
        (
            Request::Read {
                session_id: s.clone(),
                instance_id: i.clone(),
                seq: 3,
            },
            json!({"type": "read", "sessionId": "S", "instanceId": "I", "seq": 3}),
        ),
        (
            Request::Hook { event: envelope },
            json!({"type": "hook", "event": {"eventId": "e", "sessionId": "S", "instanceId": "I", "provider": "kimi",
                "agentPid": 10, "hookStartedAt": 1_700_000_000_000u64,
                "payload": {"hook_event_name": "Stop", "nested": {"x": [1, 2]}}}}),
        ),
        (Request::Shutdown, json!({"type": "shutdown"})),
        (Request::RemoteList, json!({"type": "remote-list"})),
        (
            Request::RemoteScreen {
                session_id: s.clone(),
                instance_id: i.clone(),
                lines: 30,
                join: true,
            },
            json!({"type": "remote-screen", "sessionId": "S", "instanceId": "I", "lines": 30, "join": true}),
        ),
        (
            Request::RemoteText {
                session_id: s.clone(),
                instance_id: i.clone(),
                expect_pid: 1240,
                text: "hi".to_owned(),
            },
            json!({"type": "remote-text", "sessionId": "S", "instanceId": "I", "expectPid": 1240, "text": "hi"}),
        ),
        (
            Request::RemoteKey {
                session_id: s.clone(),
                instance_id: i.clone(),
                expect_pid: 1240,
                keys: RemoteKey::ALL.to_vec(),
            },
            json!({"type": "remote-key", "sessionId": "S", "instanceId": "I", "expectPid": 1240,
                "keys": ["Enter", "Up", "Down", "Escape"]}),
        ),
        (
            Request::RemoteClose {
                session_id: s.clone(),
                instance_id: i.clone(),
                expect_pid: 1240,
            },
            json!({"type": "remote-close", "sessionId": "S", "instanceId": "I", "expectPid": 1240}),
        ),
        (
            Request::RemoteCreate {
                cwd: "/home/me".to_owned(),
                command: "claude".to_owned(),
                args: vec![],
                origin: Some("my-bot".to_owned()),
            },
            json!({"type": "remote-create", "cwd": "/home/me", "command": "claude", "args": [], "origin": "my-bot"}),
        ),
        (
            Request::Workspace {
                paths: vec!["/home/me".to_owned()],
            },
            json!({"type": "workspace", "paths": ["/home/me"]}),
        ),
        (Request::System, json!({"type": "system"})),
        (
            Request::UsageProjects { after: None },
            json!({"type": "usage-projects", "after": null}),
        ),
        (
            Request::UsageSummary {
                request: UsageSummaryRequest {
                    boundaries_utc_ms: vec![0, 86_400_000],
                    project_path: UsageProjectFilter::All,
                    provider: Some(Provider::Claude),
                },
            },
            json!({"type": "usage-summary", "request": {"boundariesUtcMs": [0, 86400000], "provider": "claude"}}),
        ),
        (
            Request::UsageDay {
                request: UsageDayRequest {
                    start_utc_ms: 0,
                    end_utc_ms: 86_400_000,
                    project_path: UsageProjectFilter::All,
                    provider: None,
                    after: None,
                },
            },
            json!({"type": "usage-day", "request": {"startUtcMs": 0, "endUtcMs": 86400000, "provider": null, "after": null}}),
        ),
        (
            Request::UsageSummary {
                request: UsageSummaryRequest {
                    boundaries_utc_ms: vec![0, 86_400_000],
                    project_path: UsageProjectFilter::Unknown,
                    provider: None,
                },
            },
            json!({"type": "usage-summary", "request": {"boundariesUtcMs": [0, 86400000], "projectPath": null, "provider": null}}),
        ),
        (
            Request::Upload {
                session_id: s,
                instance_id: i,
                upload_id: "0123456789abcdef0123456789abcdef".to_owned(),
                kind: UploadKind::Webp,
                part: 0,
                parts: 2,
                data: vec![0, 1, 2, 255],
            },
            json!({"type": "upload", "sessionId": "S", "instanceId": "I", "uploadId": "0123456789abcdef0123456789abcdef",
                "kind": "webp", "part": 0, "parts": 2, "data": "AAEC/w=="}),
        ),
    ];
    let mut seen: Vec<String> = Vec::new();
    for (request, expected) in cases {
        let kind = expected["type"].as_str().unwrap().to_owned();
        request_roundtrip(request, expected);
        if !seen.contains(&kind) {
            seen.push(kind);
        }
    }
    // Section 14 file requests are covered by `every_file_request_round_trips_...`.
    let mut listed: Vec<&str> = Request::TYPES
        .into_iter()
        .filter(|kind| !is_file_request(kind))
        .collect();
    listed.sort_unstable();
    seen.sort_unstable();
    assert_eq!(seen, listed, "every listed request type is covered");
}

fn is_file_request(kind: &str) -> bool {
    kind.starts_with("fs-") || kind.starts_with("git-")
}

#[test]
fn every_event_round_trips_with_v4_shapes() {
    let (s, i) = ids();
    event_roundtrip(
        ServerEvent::Snapshot {
            session_id: s.clone(),
            instance_id: i.clone(),
            seq: 9,
            cols: 80,
            rows: 24,
            format: 1,
            data: b"snap".to_vec(),
        },
        json!({"type": "snapshot", "sessionId": "S", "instanceId": "I", "seq": 9, "cols": 80, "rows": 24,
            "format": 1, "data": "c25hcA=="}),
    );
    event_roundtrip(
        ServerEvent::Output {
            session_id: s.clone(),
            instance_id: i.clone(),
            first: 10,
            chunks: vec![b"a".to_vec(), "é".as_bytes().to_vec(), vec![]],
        },
        json!({"type": "output", "sessionId": "S", "instanceId": "I", "first": 10, "chunks": ["YQ==", "w6k=", ""]}),
    );
    event_roundtrip(
        ServerEvent::Resize {
            session_id: s.clone(),
            instance_id: i.clone(),
            seq: 13,
            cols: 100,
            rows: 30,
        },
        json!({"type": "resize", "sessionId": "S", "instanceId": "I", "seq": 13, "cols": 100, "rows": 30}),
    );
    event_roundtrip(
        ServerEvent::Resync {
            session_id: s,
            instance_id: i,
            reason: "lagging".to_owned(),
        },
        json!({"type": "resync", "sessionId": "S", "instanceId": "I", "reason": "lagging"}),
    );
    event_roundtrip(
        ServerEvent::Info {
            session: Box::new(session_info()),
        },
        json!({"type": "info", "session": {
        "sessionId": "S", "instanceId": "I", "pid": 1234, "command": "/bin/zsh", "args": ["-l"],
        "cwd": "/home/me/proj", "cols": 120, "rows": 40, "alive": true,
        "foreground": {"pid": 1240, "name": "claude", "cwd": "/home/me/proj", "provider": "claude"},
        "shellTakeover": "tmux",
        "usage": {"provider": "claude", "agentSessionId": "a", "agentRunId": "r", "inputTokens": 1,
            "outputTokens": 2, "cacheReadTokens": 3, "cacheWriteTokens": 4, "totalTokens": 10, "scope": "observed",
            "rateLimits": {"observedAt": "2026-01-01T00:00:00Z", "source": "shared",
                "windows": [{"windowMinutes": 300, "usedPercent": 12.5, "resetsAt": 2_000_000_000}]}},
        "agent": {"provider": "claude", "agentSessionId": "a", "agentRunId": "r", "activity": "permission",
            "reason": "Bash", "pendingTools": ["Bash"]},
        "hooks": {"configured": true, "verified": false},
        "history": {"records": [{"eventId": "e", "provider": "claude", "agentSessionId": "a", "seq": 1,
            "at": "2026-01-01T00:00:00Z", "prompt": "hi"}], "readSeq": 1, "unread": 0},
        "origin": "my-bot", "title": "build",
        "restore": {
            "cwd": "/home/me/proj",
            "provider": "claude",
            "agentSessionId": "a",
            "restorable": true,
            "cwdExists": true
        }}}),
    );
}

#[test]
fn results_round_trip_and_omit_absent_fields() {
    let cases = [
        (
            ResultFrame::success("1", json!({"desktops": 1})),
            json!({"v":5, "type": "result", "id": "1", "ok": true, "value": {"desktops": 1}}),
        ),
        (
            ResultFrame::failure("2", SESSION_BUSY),
            json!({"v":5, "type": "result", "id": "2", "ok": false, "error": SESSION_BUSY}),
        ),
        (
            ResultFrame::version_mismatch("3"),
            json!({"v":5, "type": "result", "id": "3", "ok": false, "error": "protocol version mismatch", "protocol": 5}),
        ),
    ];
    for (result, expected) in cases {
        let line = encode_frame(&ServerFrame::Result(result.clone())).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&line).unwrap(), expected);
        assert_eq!(
            ServerFrame::decode(&line[..line.len() - 1]).unwrap(),
            ServerFrame::Result(result)
        );
    }
}

#[test]
fn v4_drops_replay_and_part_fields() {
    let mut info = serde_json::to_value(session_info()).unwrap();
    assert!(info.get("replay").is_none());
    // A v3 registry entry still has `replay`; reading ignores it like any unknown field.
    info["replay"] = json!({"exact": true});
    info["somethingNew"] = json!(1);
    assert_eq!(
        serde_json::from_value::<SessionInfo>(info).unwrap(),
        session_info()
    );
    let ack = br#"{"v":5,"id":"1","type":"ack","sessionId":"S","instanceId":"I","seq":5,"part":0}"#;
    let RequestFrame { request, .. } = RequestFrame::decode(ack).unwrap();
    assert_eq!(
        request,
        Request::Ack {
            session_id: "S".to_owned(),
            instance_id: "I".to_owned(),
            seq: 5
        }
    );
    let line = encode_frame(&RequestFrame {
        id: "1".to_owned(),
        request,
    })
    .unwrap();
    assert!(!String::from_utf8(line).unwrap().contains("part"));
}

#[test]
fn optional_fields_are_omitted_and_nullable_ones_written_as_null() {
    let mut info = session_info();
    info.agent = None;
    info.foreground = None;
    info.origin = None;
    info.title = None;
    let value = serde_json::to_value(&info).unwrap();
    assert_eq!(value["agent"], Value::Null);
    for absent in [
        "foreground",
        "origin",
        "title",
        "exitCode",
        "error",
        "usageError",
    ] {
        assert!(value.get(absent).is_none(), "{absent} is omitted");
    }
    let sample = SystemSample {
        at: 1,
        utc_offset: None,
        cores: 8,
        cpu_idle: 5,
        cpu_total: 10,
        mem_total: 100,
        mem_available: 50,
        net: None,
    };
    assert_eq!(
        serde_json::to_value(&sample).unwrap(),
        json!({"at": 1, "cores": 8, "cpuIdle": 5, "cpuTotal": 10, "memTotal": 100, "memAvailable": 50, "net": null})
    );
    let with_net = SystemSample {
        utc_offset: Some(480),
        net: Some(NetCounters { rx: 1, tx: 2 }),
        ..sample
    };
    let value = serde_json::to_value(&with_net).unwrap();
    assert_eq!(value["utcOffset"], json!(480));
    assert_eq!(value["net"], json!({"rx": 1, "tx": 2}));
    assert_eq!(
        serde_json::from_value::<SystemSample>(value).unwrap(),
        with_net
    );
}

#[test]
fn result_values_keep_their_v3_shapes() {
    assert_eq!(
        serde_json::to_value(DesktopExitResult::ConfirmationRequired).unwrap(),
        json!("confirmation-required")
    );
    assert_eq!(
        serde_json::to_value(DesktopExitResult::Detached).unwrap(),
        json!("detached")
    );
    assert_eq!(
        serde_json::to_value(DesktopExitResult::Shutdown).unwrap(),
        json!("shutdown")
    );
    assert_eq!(
        serde_json::to_value(DesktopRegistered {
            desktops: 2,
            usage_stats_version: None,
            git_history_version: None,
            terminal_theme_version: None,
        })
        .unwrap(),
        json!({"desktops": 2})
    );
    let mut facts = DirectoryFacts {
        path: "/home/me".to_owned(),
        exists: true,
        branch: "main".to_owned(),
        worktree_of: None,
    };
    assert_eq!(
        serde_json::to_value(&facts).unwrap(),
        json!({"path": "/home/me", "exists": true, "branch": "main"})
    );
    let decoded: Vec<DirectoryFacts> =
        result_as(json!([{"path": "/home/me", "exists": true, "branch": "main"}])).unwrap();
    assert_eq!(decoded, vec![facts.clone()]);
    facts.worktree_of = Some("/home/me/ws".to_owned());
    assert_eq!(
        serde_json::to_value(&facts).unwrap(),
        json!({"path": "/home/me", "exists": true, "branch": "main", "worktreeOf": "/home/me/ws"})
    );
    assert!(matches!(
        result_as::<DesktopRegistered>(json!("x")),
        Err(ClientError::Result(_))
    ));
}

#[test]
fn remote_keys_and_upload_kinds_use_v3_names() {
    let names: Vec<&str> = RemoteKey::ALL.iter().map(|key| key.as_str()).collect();
    assert_eq!(names, ["Enter", "Up", "Down", "Escape"]);
    for key in RemoteKey::ALL {
        assert_eq!(RemoteKey::parse(key.as_str()), Some(key));
        assert_eq!(serde_json::to_value(key).unwrap(), json!(key.as_str()));
    }
    assert_eq!(RemoteKey::parse("enter"), None);
    assert_eq!(RemoteKey::parse("Tab"), None);
    let kinds = [
        UploadKind::Png,
        UploadKind::Jpg,
        UploadKind::Gif,
        UploadKind::Webp,
    ];
    assert_eq!(
        serde_json::to_value(kinds).unwrap(),
        json!(["png", "jpg", "gif", "webp"])
    );
}

#[test]
fn invalid_base64_is_a_field_error() {
    let line = br#"{"v":5,"type":"output","sessionId":"S","instanceId":"I","first":1,"chunks":["not base64!"]}"#;
    assert!(matches!(
        ServerFrame::decode(line),
        Err(DecodeError::Field { .. })
    ));
}

#[test]
fn every_file_request_round_trips_with_section_14_shapes() {
    let root = "/home/me/weather-station".to_owned();
    let cases = [
        (
            Request::FsProject { root: root.clone() },
            json!({"type": "fs-project", "root": root}),
        ),
        (
            Request::FsList {
                root: root.clone(),
                path: String::new(),
            },
            json!({"type": "fs-list", "root": root, "path": ""}),
        ),
        (
            Request::FsStat {
                root: root.clone(),
                path: "src/main.rs".to_owned(),
            },
            json!({"type": "fs-stat", "root": root, "path": "src/main.rs"}),
        ),
        (
            Request::FsRead {
                root: root.clone(),
                path: "README.md".to_owned(),
                offset: 1_048_576,
                length: FS_READ_CHUNK_BYTES,
            },
            json!({"type": "fs-read", "root": root, "path": "README.md", "offset": 1_048_576, "length": 1_048_576}),
        ),
        (
            Request::FsWrite {
                root: root.clone(),
                path: "a.txt".to_owned(),
                data: b"hi".to_vec(),
                base_version: None,
            },
            json!({"type": "fs-write", "root": root, "path": "a.txt", "data": "aGk=", "baseVersion": null}),
        ),
        (
            Request::FsWrite {
                root: root.clone(),
                path: "a.txt".to_owned(),
                data: Vec::new(),
                base_version: Some("ab".repeat(32)),
            },
            json!({"type": "fs-write", "root": root, "path": "a.txt", "data": "", "baseVersion": "ab".repeat(32)}),
        ),
        (
            Request::FsCreate {
                root: root.clone(),
                path: "docs".to_owned(),
                kind: CreateKind::Dir,
            },
            json!({"type": "fs-create", "root": root, "path": "docs", "kind": "dir"}),
        ),
        (
            Request::FsRename {
                root: root.clone(),
                from: "a".to_owned(),
                to: "b".to_owned(),
            },
            json!({"type": "fs-rename", "root": root, "from": "a", "to": "b"}),
        ),
        (
            Request::FsDelete {
                root: root.clone(),
                path: "a".to_owned(),
                mode: DeleteMode::Permanent,
            },
            json!({"type": "fs-delete", "root": root, "path": "a", "mode": "permanent"}),
        ),
        (
            Request::FsWatch {
                root: root.clone(),
                paths: vec![String::new(), "src".to_owned()],
                coalesce_ms: FS_COALESCE_REMOTE_MS,
            },
            json!({"type": "fs-watch", "root": root, "paths": ["", "src"], "coalesceMs": 2000}),
        ),
        (
            Request::GitStatus { root: root.clone() },
            json!({"type": "git-status", "root": root}),
        ),
        (
            Request::GitDiff {
                root: root.clone(),
                path: "src/a.rs".to_owned(),
            },
            json!({"type": "git-diff", "root": root, "path": "src/a.rs"}),
        ),
        (
            Request::GitLog {
                root: root.clone(),
                all_branches: true,
                limit: Some(50),
                after: Some("a1b2c3d".to_owned()),
            },
            json!({"type": "git-log", "root": root, "allBranches": true, "limit": 50, "after": "a1b2c3d"}),
        ),
        (
            Request::GitLog {
                root: root.clone(),
                all_branches: false,
                limit: None,
                after: None,
            },
            json!({"type": "git-log", "root": root, "allBranches": false}),
        ),
        (
            Request::GitShow {
                root: root.clone(),
                hash: "0123456789abcdef".to_owned(),
            },
            json!({"type": "git-show", "root": root, "hash": "0123456789abcdef"}),
        ),
        (
            Request::FsSearch {
                root: root.clone(),
                search_id: "s1".to_owned(),
                query: "retr(y|ies)".to_owned(),
                regex: true,
                case_sensitive: false,
            },
            json!({"type": "fs-search", "root": root, "searchId": "s1", "query": "retr(y|ies)", "regex": true, "caseSensitive": false}),
        ),
        (
            Request::FsSearchCancel {
                search_id: "s1".to_owned(),
            },
            json!({"type": "fs-search-cancel", "searchId": "s1"}),
        ),
        (
            Request::FsIndex { root: root.clone() },
            json!({"type": "fs-index", "root": root}),
        ),
    ];
    let mut seen: Vec<String> = Vec::new();
    for (request, expected) in cases {
        let kind = expected["type"].as_str().unwrap().to_owned();
        request_roundtrip(request, expected);
        if !seen.contains(&kind) {
            seen.push(kind);
        }
    }
    let mut listed: Vec<&str> = Request::TYPES
        .into_iter()
        .filter(|kind| is_file_request(kind))
        .collect();
    listed.sort_unstable();
    seen.sort_unstable();
    assert_eq!(seen, listed, "every file request type is covered");
}

#[test]
fn file_events_round_trip_with_section_14_shapes() {
    event_roundtrip(
        ServerEvent::FsChanged {
            root: "/r".to_owned(),
            paths: vec!["src".to_owned()],
            git: true,
        },
        json!({"type": "fs-changed", "root": "/r", "paths": ["src"], "git": true}),
    );
    event_roundtrip(
        ServerEvent::FsSearchHits {
            search_id: "s1".to_owned(),
            hits: vec![SearchHit {
                path: "src/a.rs".to_owned(),
                line: 3,
                col: 5,
                len: 4,
                text: "let x = 1;".to_owned(),
            }],
        },
        json!({"type": "fs-search-hits", "searchId": "s1", "hits": [{"path": "src/a.rs", "line": 3, "col": 5, "len": 4, "text": "let x = 1;"}]}),
    );
    event_roundtrip(
        ServerEvent::FsSearchDone {
            search_id: "s1".to_owned(),
            total: 1000,
            truncated: true,
            error: None,
        },
        json!({"type": "fs-search-done", "searchId": "s1", "total": 1000, "truncated": true}),
    );
}

#[test]
fn file_results_keep_section_14_shapes() {
    let chunk = FileChunk {
        data: b"\xef\xbb\xbfhi".to_vec(),
        size: 5,
        mtime: 1_764_000_000_000,
        version: "0".repeat(64),
        binary: false,
        bom: true,
    };
    let value = serde_json::to_value(&chunk).unwrap();
    assert_eq!(
        value,
        json!({"data": "77u/aGk=", "size": 5, "mtime": 1_764_000_000_000i64, "version": "0".repeat(64), "binary": false, "bom": true})
    );
    assert_eq!(result_as::<FileChunk>(value).unwrap(), chunk);
    let project = json!({"root": "/r", "readOnly": true, "trash": false, "git": true});
    assert_eq!(
        result_as::<ProjectInfo>(project).unwrap(),
        ProjectInfo {
            root: "/r".to_owned(),
            read_only: true,
            trash: false,
            git: true
        }
    );
    let status = json!({"available": true, "branch": "main", "files": [{"path": "a", "status": "U"}, {"path": "b", "status": "D"}], "truncated": false});
    let status: GitStatusResult = result_as(status).unwrap();
    assert_eq!(status.files[0].status, GitFileStatus::U);
    assert_eq!(status.files[1].status, GitFileStatus::D);
    let listing = json!({"entries": [{"name": "target", "kind": "dir", "size": 0, "mtime": 0, "ignored": true, "outside": false}], "truncated": false});
    let listing: DirListing = result_as(listing).unwrap();
    assert_eq!(listing.entries[0].kind, EntryKind::Dir);
    assert!(listing.entries[0].ignored);
}

#[test]
fn context_usage_model_and_reasoning_effort_round_trip_and_stay_optional() {
    let mut info = session_info();
    info.usage.as_mut().unwrap().context = Some(ContextUsage {
        used_tokens: 128_000,
        limit_tokens: Some(200_000),
        used_percent: Some(64.0),
    });
    let agent = info.agent.as_mut().unwrap();
    agent.model = Some("claude-opus-4".to_owned());
    agent.reasoning_effort = Some(ReasoningEffort::XHigh);

    let encoded = serde_json::to_value(&info).unwrap();
    assert_eq!(
        encoded["usage"]["context"],
        json!({"usedTokens": 128_000, "limitTokens": 200_000, "usedPercent": 64.0})
    );
    assert_eq!(encoded["agent"]["model"], json!("claude-opus-4"));
    assert_eq!(encoded["agent"]["reasoningEffort"], json!("xhigh"));
    assert_eq!(
        serde_json::from_value::<SessionInfo>(encoded).unwrap(),
        info
    );

    // Without limit or percent, optional context fields are omitted.
    let minimal_ctx = ContextUsage {
        used_tokens: 440,
        limit_tokens: None,
        used_percent: None,
    };
    assert_eq!(
        serde_json::to_value(&minimal_ctx).unwrap(),
        json!({"usedTokens": 440})
    );
    assert_eq!(
        serde_json::from_value::<ContextUsage>(json!({"usedTokens": 440})).unwrap(),
        minimal_ctx
    );

    // Every reasoning effort variant uses the spec lowercase wire strings.
    let efforts = [
        (ReasoningEffort::Low, "low", "L", 1),
        (ReasoningEffort::Medium, "medium", "M", 2),
        (ReasoningEffort::High, "high", "H", 3),
        (ReasoningEffort::XHigh, "xhigh", "XH", 4),
    ];
    for (effort, wire, short, level) in efforts {
        assert_eq!(effort.as_str(), wire);
        assert_eq!(effort.short_label(), short);
        assert_eq!(effort.level(), level);
        assert_eq!(serde_json::to_value(effort).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<ReasoningEffort>(json!(wire)).unwrap(),
            effort
        );
    }
}

#[test]
fn git_log_and_git_show_results_round_trip() {
    let log = GitLogResult {
        available: true,
        branch: Some("main".to_owned()),
        commits: vec![GitCommitSummary {
            hash: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            parents: vec!["fedcba9876543210fedcba9876543210fedcba98".to_owned()],
            refs: vec![
                GitCommitRef {
                    name: "HEAD -> main".to_owned(),
                    kind: GitRefKind::Head,
                },
                GitCommitRef {
                    name: "origin/main".to_owned(),
                    kind: GitRefKind::Remote,
                },
                GitCommitRef {
                    name: "v0.4.1".to_owned(),
                    kind: GitRefKind::Tag,
                },
            ],
            author: "Jane Doe".to_owned(),
            timestamp_sec: 1_764_000_000,
            subject: "feat: initial commit".to_owned(),
            on_current: true,
        }],
        next_after: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
        truncated: true,
    };
    let encoded_log = serde_json::to_value(&log).unwrap();
    assert_eq!(
        encoded_log,
        json!({
            "available": true,
            "branch": "main",
            "commits": [{
                "hash": "0123456789abcdef0123456789abcdef01234567",
                "parents": ["fedcba9876543210fedcba9876543210fedcba98"],
                "refs": [
                    {"name": "HEAD -> main", "kind": "head"},
                    {"name": "origin/main", "kind": "remote"},
                    {"name": "v0.4.1", "kind": "tag"}
                ],
                "author": "Jane Doe",
                "timestampSec": 1_764_000_000,
                "subject": "feat: initial commit",
                "onCurrent": true
            }],
            "nextAfter": "0123456789abcdef0123456789abcdef01234567",
            "truncated": true
        })
    );
    assert_eq!(result_as::<GitLogResult>(encoded_log).unwrap(), log);

    let show = GitShowResult {
        hash: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        parents: vec![],
        author: "Jane Doe".to_owned(),
        timestamp_sec: 1_764_000_000,
        subject: "feat: add file".to_owned(),
        body: Some("Detailed commit body".to_owned()),
        files: vec![GitShowFile {
            path: "src/lib.rs".to_owned(),
            status: GitCommitFileStatus::A,
            added: 12,
            removed: 0,
            diff: "@@ -0,0 +1,12 @@\n+fn main() {}\n".to_owned(),
            binary: false,
            truncated: false,
        }],
        truncated: false,
    };
    let encoded_show = serde_json::to_value(&show).unwrap();
    assert_eq!(encoded_show["files"][0]["status"], json!("A"));
    assert_eq!(result_as::<GitShowResult>(encoded_show).unwrap(), show);
}
