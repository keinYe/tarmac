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
    object.insert("v".to_owned(), json!(4));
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
        .insert("v".to_owned(), json!(4));
    assert_eq!(written, expected);
    let kind = written["type"].as_str().unwrap();
    assert!(ServerEvent::TYPES.contains(&kind), "{kind} is listed");
    assert_eq!(ServerFrame::decode(&line[..line.len() - 1]).unwrap(), frame);
}

fn ids() -> (String, String) {
    ("S".to_owned(), "I".to_owned())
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
            },
            json!({"type": "desktop-register", "appId": "app"}),
        ),
        (
            Request::DesktopRegister { app_id: None },
            json!({"type": "desktop-register"}),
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
    let mut listed: Vec<&str> = Request::TYPES.to_vec();
    listed.sort_unstable();
    seen.sort_unstable();
    assert_eq!(seen, listed, "every listed request type is covered");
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
            json!({"v": 4, "type": "result", "id": "1", "ok": true, "value": {"desktops": 1}}),
        ),
        (
            ResultFrame::failure("2", SESSION_BUSY),
            json!({"v": 4, "type": "result", "id": "2", "ok": false, "error": SESSION_BUSY}),
        ),
        (
            ResultFrame::version_mismatch("3"),
            json!({"v": 4, "type": "result", "id": "3", "ok": false, "error": "protocol version mismatch", "protocol": 4}),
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
    let ack = br#"{"v":4,"id":"1","type":"ack","sessionId":"S","instanceId":"I","seq":5,"part":0}"#;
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
        serde_json::to_value(DesktopRegistered { desktops: 2 }).unwrap(),
        json!({"desktops": 2})
    );
    let facts = DirectoryFacts {
        path: "/home/me".to_owned(),
        exists: true,
        branch: "main".to_owned(),
    };
    assert_eq!(
        serde_json::to_value(&facts).unwrap(),
        json!({"path": "/home/me", "exists": true, "branch": "main"})
    );
    let decoded: Vec<DirectoryFacts> =
        result_as(json!([{"path": "/home/me", "exists": true, "branch": "main"}])).unwrap();
    assert_eq!(decoded, vec![facts]);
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
    let line = br#"{"v":4,"type":"output","sessionId":"S","instanceId":"I","first":1,"chunks":["not base64!"]}"#;
    assert!(matches!(
        ServerFrame::decode(line),
        Err(DecodeError::Field { .. })
    ));
}
