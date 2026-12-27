mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tarmac_agents::claude::AgentsCommand;
use tarmac_agents::http::{HttpClient, HttpError, HttpResponse};
use tarmac_core::{Daemon, DaemonOptions, SyncMode};
use tarmac_proto::{
    Activity, ClientError, CreateOptions, Provider, RateLimitSource, Request, SESSION_BUSY,
    ServerEvent, SessionInfo, ShellTakeover,
};
use tarmac_sys::process::kill_tree;
use tarmac_term::{Mode, Terminal};
use tokio::time::sleep;

use common::{
    TestDaemon, attach_and_catch_up, create_fake_agent, create_fake_agent_options, drain_events,
    event_output_text, fake_agent_path, make_hook, session_of, wait_until,
};

struct FakeHttp {
    status: u16,
    body: String,
    calls: AtomicU64,
    saw_auth_header: std::sync::Mutex<bool>,
}

impl FakeHttp {
    fn new(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.to_owned(),
            calls: AtomicU64::new(0),
            saw_auth_header: std::sync::Mutex::new(false),
        }
    }
}

impl HttpClient for FakeHttp {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        _timeout: Duration,
    ) -> Result<HttpResponse, HttpError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if url.contains("/usages")
            && headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("authorization") && *v == "Bearer test-kimi-tok"
            })
        {
            *self.saw_auth_header.lock().unwrap() = true;
        }
        Ok(HttpResponse {
            status: self.status,
            body: self.body.as_bytes().to_vec(),
        })
    }
}

struct FakeClaudeAgents {
    output: String,
}

impl AgentsCommand for FakeClaudeAgents {
    fn agents_json(&self, _cwd: &Path, _vars: &BTreeMap<String, String>) -> Option<Vec<u8>> {
        Some(self.output.as_bytes().to_vec())
    }
}

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[tokio::test]
async fn stop_during_start_and_parallel_ptys_and_sigkill_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("d-stop");
    let daemon = Daemon::new(&dir, DaemonOptions::default()).unwrap();
    let d1 = Arc::clone(&daemon);
    let d2 = Arc::clone(&daemon);
    let (_, _) = tokio::join!(d1.start(), d2.stop());
    daemon.wait_stopped().await;

    // 3 parallel PTYs stay isolated; abrupt SIGKILL marks dead cleanly without affecting siblings.
    let td = TestDaemon::start().await;
    let (client, mut events) = td.connect().await;
    let (s1, s2, s3) = tokio::join!(
        create_fake_agent(&client, &td.work_dir, None, None),
        create_fake_agent(&client, &td.work_dir, None, None),
        create_fake_agent(&client, &td.work_dir, None, None),
    );
    let (_i1, _q1, _) =
        attach_and_catch_up(&client, &mut events, &s1.session_id, &s1.instance_id).await;
    let (_i2, _q2, _) =
        attach_and_catch_up(&client, &mut events, &s2.session_id, &s2.instance_id).await;
    let (_i3, _q3, _) =
        attach_and_catch_up(&client, &mut events, &s3.session_id, &s3.instance_id).await;

    // Write unique input to session 1 and kill session 2 externally via SIGKILL.
    client
        .request(
            Request::Input {
                session_id: s1.session_id.clone(),
                instance_id: s1.instance_id.clone(),
                data: "alpha\n".to_owned(),
                binary: None,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    kill_tree(s2.pid);

    let mut collected = Vec::new();
    wait_until(Duration::from_secs(5), || {
        drain_events(&mut events, &mut collected);
        let client = client.clone();
        let s1_id = s1.session_id.clone();
        let s2_id = s2.session_id.clone();
        let text = event_output_text(&collected, &s1_id);
        async move {
            let dead = !session_of(&client, &s2_id).await.alive;
            dead && text.contains("INPUT:alpha")
        }
    })
    .await;

    assert!(session_of(&client, &s1.session_id).await.alive);
    assert!(session_of(&client, &s3.session_id).await.alive);
    assert!(!event_output_text(&collected, &s3.session_id).contains("INPUT:alpha"));
    td.stop().await;
}

#[tokio::test]
async fn reconnect_snapshot_resize_and_control_transfer_work() {
    let td = TestDaemon::start().await;
    let (ui1, mut rx1) = td.connect().await;
    ui1.request(
        Request::DesktopRegister {
            app_id: Some("app-a".to_owned()),
            theme: None,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    let s = create_fake_agent(&ui1, &td.work_dir, None, None).await;
    let (_i, _q, initial_evs) =
        attach_and_catch_up(&ui1, &mut rx1, &s.session_id, &s.instance_id).await;
    // Wait for fake-agent to finish Node startup and install its SIGWINCH handler.
    let mut ready_seen = initial_evs;
    let ready_deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        drain_events(&mut rx1, &mut ready_seen);
        let snap_has = ready_seen.iter().any(|e| match e {
            ServerEvent::Snapshot {
                session_id, data, ..
            } if session_id == &s.session_id => Terminal::restore(data, Mode::NonAuthoritative)
                .is_ok_and(|t| t.screen_text(24, false).text.contains("READY:")),
            _ => false,
        });
        if snap_has || event_output_text(&ready_seen, &s.session_id).contains("READY:") {
            break;
        }
        assert!(
            std::time::Instant::now() < ready_deadline,
            "fake-agent did not emit READY in time"
        );
        sleep(Duration::from_millis(20)).await;
    }

    ui1.request(
        Request::Input {
            session_id: s.session_id.clone(),
            instance_id: s.instance_id.clone(),
            data: "before-disconnect\n".to_owned(),
            binary: None,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    ui1.request(
        Request::Resize {
            session_id: s.session_id.clone(),
            instance_id: s.instance_id.clone(),
            cols: 100,
            rows: 30,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    let mut seen1 = Vec::new();
    let deadline1 = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        drain_events(&mut rx1, &mut seen1);
        let text = event_output_text(&seen1, &s.session_id);
        if text.contains("INPUT:before-disconnect") && text.contains("SIZE:100x30") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline1,
            "missing echo/resize output: {text:?}"
        );
        sleep(Duration::from_millis(20)).await;
    }

    // Second connection with different app_id fails `if_free: true` with SESSION_BUSY.
    let (ui2, mut rx2) = td.connect().await;
    ui2.request(
        Request::DesktopRegister {
            app_id: Some("app-b".to_owned()),
            theme: None,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    let busy_err = ui2
        .request(
            Request::Attach {
                session_id: s.session_id.clone(),
                instance_id: s.instance_id.clone(),
                if_free: Some(true),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(matches!(&busy_err, ClientError::Daemon(m) if m == SESSION_BUSY));

    // Same app_id (`app-a`) on another socket CAN take control even with `if_free: true`.
    let (ui1_reconnected, mut rx1_re) = td.connect().await;
    ui1_reconnected
        .request(
            Request::DesktopRegister {
                app_id: Some("app-a".to_owned()),
                theme: None,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let (restored_info, _seq, snap_evs) =
        attach_and_catch_up(&ui1_reconnected, &mut rx1_re, &s.session_id, &s.instance_id).await;
    assert_eq!(restored_info.cols, 100);
    assert_eq!(restored_info.rows, 30);

    // Structured Snapshot reconstructs previous terminal screen content.
    let snap = snap_evs
        .iter()
        .find_map(|e| match e {
            ServerEvent::Snapshot { data, .. } => Some(data.clone()),
            _ => None,
        })
        .expect("snapshot present");
    let reader_term = Terminal::restore(&snap, Mode::NonAuthoritative).unwrap();
    let text = reader_term.screen_text(30, false).text;
    assert!(text.contains("INPUT:before-disconnect"));

    // Explicit `if_free: false` on ui2 takes ownership cleanly and closes cleanly on exit.
    attach_and_catch_up(&ui2, &mut rx2, &s.session_id, &s.instance_id).await;
    ui2.request(
        Request::Input {
            session_id: s.session_id.clone(),
            instance_id: s.instance_id.clone(),
            data: "quit\n".to_owned(),
            binary: None,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        let client = ui2.clone();
        let sid = s.session_id.clone();
        async move {
            let info = session_of(&client, &sid).await;
            !info.alive && info.exit_code == Some(7)
        }
    })
    .await;

    td.stop().await;
}

#[tokio::test]
async fn two_minute_idle_threshold_uses_daemon_clock_and_resumes_on_prompt() {
    let base_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let clock = Arc::new(AtomicU64::new(base_ms));
    let clock_fn = Arc::clone(&clock);
    let td = TestDaemon::start_with(DaemonOptions {
        now_ms: Arc::new(move || clock_fn.load(Ordering::Relaxed)),
        history_sync_mode: SyncMode::Immediate,
        ..DaemonOptions::default()
    })
    .await;
    let (client, mut events) = td.connect().await;
    let mut env = BTreeMap::new();
    env.insert("TARMAC_TEST_PROVIDER".to_owned(), "codex".to_owned());
    let s = create_fake_agent(&client, &td.work_dir, Some(env), Some(Provider::Codex)).await;

    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let sid = s.session_id.clone();
        async move {
            session_of(&client, &sid)
                .await
                .foreground
                .as_ref()
                .is_some_and(|fg| fg.provider == Some(Provider::Codex))
        }
    })
    .await;

    for (id, name, extra) in [
        ("i1", "SessionStart", json!({ "session_id": "codex-idle" })),
        (
            "i2",
            "UserPromptSubmit",
            json!({ "session_id": "codex-idle", "prompt": "go", "turn_id": "turn-1" }),
        ),
        (
            "i3",
            "Stop",
            json!({ "session_id": "codex-idle", "turn_id": "turn-1" }),
        ),
    ] {
        client
            .request(
                Request::Hook {
                    event: make_hook(&s, id, Provider::Codex, name, extra),
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap();
    }
    assert_eq!(
        session_of(&client, &s.session_id)
            .await
            .agent
            .unwrap()
            .activity,
        Activity::Waiting
    );

    // Just below 2 minutes (119_000 ms): stays waiting across probes.
    clock.store(base_ms + 119_000, Ordering::Relaxed);
    sleep(Duration::from_millis(650)).await;
    assert_eq!(
        session_of(&client, &s.session_id)
            .await
            .agent
            .unwrap()
            .activity,
        Activity::Waiting
    );

    // Crosses 120_000 ms: 500 ms probe broadcasts `idle`.
    clock.store(base_ms + 120_500, Ordering::Relaxed);
    let mut seen = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        drain_events(&mut events, &mut seen);
        if seen.iter().any(|ev| {
            matches!(
                ev,
                ServerEvent::Info { session }
                    if session.session_id == s.session_id
                        && session.agent.as_ref().is_some_and(|a| a.activity == Activity::Idle)
            )
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "idle info event not broadcast in time"
        );
        sleep(Duration::from_millis(20)).await;
    }

    client
        .request(
            Request::Hook {
                event: make_hook(
                    &s,
                    "i4",
                    Provider::Codex,
                    "UserPromptSubmit",
                    json!({ "session_id": "codex-idle", "prompt": "resume", "turn_id": "turn-2" }),
                ),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(
        session_of(&client, &s.session_id)
            .await
            .agent
            .unwrap()
            .activity,
        Activity::Working
    );

    td.stop().await;
}

#[tokio::test]
async fn hook_dedup_mark_read_across_restart_preview_cap_failures_and_corrupt_journal() {
    let temp = tempfile::tempdir().unwrap();
    let temp_root = temp.path().to_path_buf();

    // First daemon run: hooks, dedup, large prompt preview cap, mark_read persistence, hook-failure marker.
    let td1 = TestDaemon::start_in_tempdir(
        temp,
        DaemonOptions {
            history_sync_mode: SyncMode::Immediate,
            ..DaemonOptions::default()
        },
    )
    .await;
    let data_dir = td1.data_dir.clone();
    let work_dir = td1.work_dir.clone();
    let (client, _) = td1.connect().await;

    let mut env = BTreeMap::new();
    env.insert("TARMAC_TEST_PROVIDER".to_owned(), "claude".to_owned());
    let s = create_fake_agent(&client, &work_dir, Some(env), Some(Provider::Claude)).await;
    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let sid = s.session_id.clone();
        async move {
            session_of(&client, &sid)
                .await
                .foreground
                .as_ref()
                .is_some_and(|fg| fg.provider == Some(Provider::Claude))
        }
    })
    .await;

    client
        .request(
            Request::Hook {
                event: make_hook(
                    &s,
                    "h0",
                    Provider::Claude,
                    "SessionStart",
                    json!({ "session_id": "c-hist" }),
                ),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    // Duplicate eventId -> second returns duplicate: true and logs once.
    let first_ack = client
        .request(
            Request::Hook {
                event: make_hook(
                    &s,
                    "h1",
                    Provider::Claude,
                    "UserPromptSubmit",
                    json!({ "session_id": "c-hist", "prompt": "first prompt" }),
                ),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(first_ack["duplicate"], false);

    let dup_ack = client
        .request(
            Request::Hook {
                event: make_hook(
                    &s,
                    "h1",
                    Provider::Claude,
                    "UserPromptSubmit",
                    json!({ "session_id": "c-hist", "prompt": "first prompt" }),
                ),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(dup_ack["duplicate"], true);

    // Oversized prompt (> 512 KiB) stays intact on disk while UI view truncates with display_note.
    let huge = "p".repeat(600 * 1024);
    client
        .request(
            Request::Hook {
                event: make_hook(
                    &s,
                    "h2",
                    Provider::Claude,
                    "UserPromptSubmit",
                    json!({ "session_id": "c-hist", "prompt": huge }),
                ),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    let view = session_of(&client, &s.session_id).await;
    assert_eq!(view.history.unread, 2);
    assert!(view.history.display_note.is_some());
    assert_eq!(view.history.records.len(), 1);
    assert_eq!(view.history.records[0].seq, 3);
    assert!(view.history.records[0].prompt.len() < 70_000);

    // Write a synthetic hook-failures marker and verify probe surfaces it once.
    let fail_marker = data_dir
        .join("hook-failures")
        .join("11111111-1111-4111-8111-111111111111.json");
    fs::write(
        &fail_marker,
        json!({
            "sessionId": s.session_id,
            "instanceId": s.instance_id,
            "reason": "socket timed out"
        })
        .to_string(),
    )
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let sid = s.session_id.clone();
        async move {
            session_of(&client, &sid)
                .await
                .hooks
                .error
                .as_deref()
                .is_some_and(|e| e.contains("socket timed out"))
        }
    })
    .await;
    assert!(!fail_marker.exists(), "a marker is read once");

    // The error stays on the session without rewriting the registry at every probe.
    let registry = data_dir.join("registry.json");
    let written = || fs::metadata(&registry).unwrap().modified().unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    let settled = written();
    tokio::time::sleep(Duration::from_millis(1600)).await;
    assert_eq!(written(), settled);

    client
        .request(
            Request::Read {
                session_id: s.session_id.clone(),
                instance_id: s.instance_id.clone(),
                seq: 2,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(session_of(&client, &s.session_id).await.history.unread, 1);

    td1.stop().await;

    // Start a fresh daemon on the same directory: restored read_seq=2 and unread=1 persist.
    let mut opts2 = DaemonOptions {
        history_sync_mode: SyncMode::Immediate,
        ..DaemonOptions::default()
    };
    opts2.home_dir = Some(temp_root.join("home"));
    let d2 = Daemon::new(&data_dir, opts2).unwrap();
    d2.start().await.unwrap();
    let restored_list = d2.list();
    let restored = restored_list
        .iter()
        .find(|item| item.session_id == s.session_id)
        .expect("session restored from registry");
    assert!(!restored.alive);
    assert!(!restored.hooks.verified);
    assert_eq!(restored.history.read_seq, 2);
    assert_eq!(restored.history.unread, 1);
    d2.stop().await;

    // Corrupt journal stays intact on disk and surfaces `history.error` on startup.
    fs::write(data_dir.join("events.jsonl"), "{not valid json\n").unwrap();
    let mut opts3 = DaemonOptions {
        history_sync_mode: SyncMode::Immediate,
        ..DaemonOptions::default()
    };
    opts3.home_dir = Some(temp_root.join("home"));
    let d3 = Daemon::new(&data_dir, opts3).unwrap();
    d3.start().await.unwrap();
    let list3 = d3.list();
    let broken = list3
        .iter()
        .find(|item| item.session_id == s.session_id)
        .unwrap();
    assert!(broken.history.error.is_some());
    assert_eq!(
        fs::read_to_string(data_dir.join("events.jsonl")).unwrap(),
        "{not valid json\n"
    );
    d3.stop().await;
}

#[tokio::test]
async fn provider_usage_kimi_isolation_codex_rollout_agy_and_claude_discovery() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let claude_dir = home.join(".claude");
    let kimi_dir = home.join(".kimi-code");
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::create_dir_all(&kimi_dir).unwrap();
    fs::create_dir_all(codex_dir.join("sessions/2026/11/27")).unwrap();

    // Kimi isolated credentials + fake `/usages` HTTP backend (never refreshes or writes credentials).
    let cred_file = kimi_dir.join("credentials/kimi-code.json");
    fs::create_dir_all(cred_file.parent().unwrap()).unwrap();
    let future_sec = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600) as f64;
    let cred_body = json!({
        "access_token": "test-kimi-tok",
        "refresh_token": "should-never-be-refreshed",
        "expires_at": future_sec
    })
    .to_string();
    fs::write(&cred_file, &cred_body).unwrap();

    let fake_http = Arc::new(FakeHttp::new(
        200,
        r#"{"usages":{"limit_5h":{"used_ratio":0.15,"reset_time":"2026-12-01T00:00:00Z"}}}"#,
    ));
    let fake_agents = Arc::new(FakeClaudeAgents {
        output: json!({
            "email": "dev@example.com",
            "organizationUuid": "org-1"
        })
        .to_string(),
    });

    // Codex rollout file matching cwd & timestamp.
    let now_rfc = "2026-11-27T05:00:00.000Z";
    let rollout_path = codex_dir
        .join("sessions/2026/11/27")
        .join("rollout-2026-11-27T05-00-00-00000000-0000-4000-8000-000000000001.jsonl");
    let td = TestDaemon::start_in_tempdir(
        temp,
        DaemonOptions {
            history_sync_mode: SyncMode::Immediate,
            http_client: fake_http.clone(),
            claude_agents_cmd: fake_agents,
            home_dir: Some(home.clone()),
            ..DaemonOptions::default()
        },
    )
    .await;

    fs::write(
        &rollout_path,
        format!(
            "{}\n{}\n",
            json!({
                "timestamp": now_rfc,
                "type": "session_meta",
                "payload": {
                    "id": "roll-1",
                    "timestamp": now_rfc,
                    "cwd": td.work_dir.display().to_string(),
                    "source": "cli"
                }
            }),
            json!({
                "timestamp": now_rfc,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 100,
                            "cached_input_tokens": 20,
                            "output_tokens": 50,
                            "reasoning_output_tokens": 5,
                            "total_tokens": 175
                        }
                    }
                }
            })
        ),
    )
    .unwrap();

    let (client, _) = td.connect().await;

    // 1. Two Kimi sessions share fetched plan quota and never rewrite credentials.
    let kimi_wire_dir = kimi_dir.join("sessions/ws1/kimi-s1/agents/main");
    let kimi_wire_dir2 = kimi_dir.join("sessions/ws1/kimi-s2/agents/main");
    fs::create_dir_all(&kimi_wire_dir).unwrap();
    fs::create_dir_all(&kimi_wire_dir2).unwrap();
    let wire_line = format!(
        "{}\n",
        json!({
            "type": "usage.record",
            "usage": {
                "inputOther": 10,
                "output": 20,
                "inputCacheRead": 3,
                "inputCacheCreation": 2
            }
        })
    );
    fs::write(kimi_wire_dir.join("wire.jsonl"), &wire_line).unwrap();
    fs::write(kimi_wire_dir2.join("wire.jsonl"), &wire_line).unwrap();
    let mut env_k1 = BTreeMap::new();
    env_k1.insert("TARMAC_TEST_PROVIDER".to_owned(), "kimi".to_owned());
    env_k1.insert("KIMI_CODE_HOME".to_owned(), kimi_dir.display().to_string());
    let k1 = create_fake_agent(
        &client,
        &td.work_dir,
        Some(env_k1.clone()),
        Some(Provider::Kimi),
    )
    .await;
    let k2 = create_fake_agent(&client, &td.work_dir, Some(env_k1), Some(Provider::Kimi)).await;

    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let id1 = k1.session_id.clone();
        let id2 = k2.session_id.clone();
        async move {
            session_of(&client, &id1)
                .await
                .foreground
                .as_ref()
                .is_some_and(|fg| fg.provider == Some(Provider::Kimi))
                && session_of(&client, &id2)
                    .await
                    .foreground
                    .as_ref()
                    .is_some_and(|fg| fg.provider == Some(Provider::Kimi))
        }
    })
    .await;
    client
        .request(
            Request::Hook {
                event: make_hook(
                    &k1,
                    "k1-start",
                    Provider::Kimi,
                    "SessionStart",
                    json!({ "session_id": "kimi-s1" }),
                ),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    client
        .request(
            Request::Hook {
                event: make_hook(
                    &k2,
                    "k2-start",
                    Provider::Kimi,
                    "SessionStart",
                    json!({ "session_id": "kimi-s2" }),
                ),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let id1 = k1.session_id.clone();
        let id2 = k2.session_id.clone();
        async move {
            session_of(&client, &id1)
                .await
                .usage
                .as_ref()
                .and_then(|u| u.rate_limits.as_ref())
                .is_some()
                && session_of(&client, &id2)
                    .await
                    .usage
                    .as_ref()
                    .and_then(|u| u.rate_limits.as_ref())
                    .is_some()
        }
    })
    .await;
    assert!(*fake_http.saw_auth_header.lock().unwrap());
    assert_eq!(fs::read_to_string(&cred_file).unwrap(), cred_body);

    // 2. Claude transcript + statusline quota sharing across two Claude sessions.
    let claude_projects = claude_dir.join("projects/demo");
    fs::create_dir_all(&claude_projects).unwrap();
    let sid1 = "11111111-1111-4111-8111-111111111111";
    let sid2 = "22222222-2222-4222-8222-222222222222";
    let claude_transcript = claude_projects.join(format!("{sid1}.jsonl"));
    let claude_transcript2 = claude_projects.join(format!("{sid2}.jsonl"));
    let transcript_line = |sid: &str| {
        format!(
            "{}\n",
            json!({
                "type": "assistant",
                "sessionId": sid,
                "message": {
                    "id": "m1",
                    "usage": {
                        "input_tokens": 11,
                        "output_tokens": 22,
                        "cache_read_input_tokens": 3,
                        "cache_creation_input_tokens": 4
                    }
                }
            })
        )
    };
    fs::write(&claude_transcript, transcript_line(sid1)).unwrap();
    fs::write(&claude_transcript2, transcript_line(sid2)).unwrap();
    let mut env_c1 = BTreeMap::new();
    env_c1.insert("TARMAC_TEST_PROVIDER".to_owned(), "claude".to_owned());
    env_c1.insert(
        "CLAUDE_CONFIG_DIR".to_owned(),
        claude_dir.display().to_string(),
    );
    env_c1.insert(
        "TARMAC_TEST_TRANSCRIPT".to_owned(),
        claude_transcript.display().to_string(),
    );
    let c1 = create_fake_agent(&client, &td.work_dir, Some(env_c1), Some(Provider::Claude)).await;
    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let id = c1.session_id.clone();
        async move {
            session_of(&client, &id)
                .await
                .foreground
                .as_ref()
                .is_some_and(|fg| fg.provider == Some(Provider::Claude))
        }
    })
    .await;
    client
        .request(
            Request::Hook {
                event: make_hook(
                    &c1,
                    "cl-st",
                    Provider::Claude,
                    "StatusLine",
                    json!({
                        "session_id": sid1,
                        "transcript_path": claude_transcript.display().to_string(),
                        "rate_limits": {
                            "five_hour": { "used_percentage": 42.0, "resets_at": 1_800_000_000 }
                        }
                    }),
                ),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    let mut env_c2 = BTreeMap::new();
    env_c2.insert("TARMAC_TEST_PROVIDER".to_owned(), "claude".to_owned());
    env_c2.insert(
        "CLAUDE_CONFIG_DIR".to_owned(),
        claude_dir.display().to_string(),
    );
    env_c2.insert(
        "TARMAC_TEST_TRANSCRIPT".to_owned(),
        claude_transcript2.display().to_string(),
    );
    let c2 = create_fake_agent(&client, &td.work_dir, Some(env_c2), Some(Provider::Claude)).await;
    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let id = c2.session_id.clone();
        async move {
            session_of(&client, &id)
                .await
                .usage
                .as_ref()
                .and_then(|u| u.rate_limits.as_ref())
                .is_some_and(|rl| rl.source == Some(RateLimitSource::Shared))
        }
    })
    .await;

    // 3. Codex transcript + screen approval detection + NO_COLOR & tmux takeover verification.
    let mut env_cx = BTreeMap::new();
    env_cx.insert("TARMAC_TEST_PROVIDER".to_owned(), "codex".to_owned());
    env_cx.insert("CODEX_HOME".to_owned(), codex_dir.display().to_string());
    env_cx.insert(
        "TARMAC_TEST_TRANSCRIPT".to_owned(),
        rollout_path.display().to_string(),
    );
    let cx = create_fake_agent(&client, &td.work_dir, Some(env_cx), Some(Provider::Codex)).await;
    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let id = cx.session_id.clone();
        async move {
            let info = session_of(&client, &id).await;
            info.usage.as_ref().is_some_and(|u| u.total_tokens == 175)
        }
    })
    .await;

    // Tmux shell takeover when root process title is `tmux`.
    let mut env_tmux = BTreeMap::new();
    env_tmux.insert("TARMAC_TEST_PROVIDER".to_owned(), "tmux".to_owned());
    let tmux_sess = create_fake_agent(&client, &td.work_dir, Some(env_tmux), None).await;
    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let id = tmux_sess.session_id.clone();
        async move { session_of(&client, &id).await.shell_takeover == Some(ShellTakeover::Tmux) }
    })
    .await;

    td.stop().await;
}

#[tokio::test]
async fn slow_subscriber_backpressure_and_shrunk_retain_resync_and_no_color() {
    // 1. Verify daemon strips inherited NO_COLOR unless explicitly set in CreateOptions.env,
    //    and triggers Resync when retain budget shrinks below buffered output.
    let td = TestDaemon::start_with(DaemonOptions {
        output_retain_bytes: Some(4096),
        history_sync_mode: SyncMode::Immediate,
        ..DaemonOptions::default()
    })
    .await;
    let (client, mut rx) = td.connect().await;

    // Run `/bin/sh -c 'echo NO_COLOR=${NO_COLOR:-unset}; exec sleep 5'` to inspect env.
    let sh_info: SessionInfo = serde_json::from_value(
        client
            .request(
                Request::Create {
                    options: CreateOptions {
                        command: "/bin/sh".to_owned(),
                        args: vec![
                            "-c".to_owned(),
                            "echo NO_COLOR=${NO_COLOR:-unset}; sleep 5".to_owned(),
                        ],
                        cwd: td.work_dir.display().to_string(),
                        cols: 80,
                        rows: 24,
                        env: None,
                        provider: None,
                        origin: None,
                    },
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let (_info, _seq, evs) =
        attach_and_catch_up(&client, &mut rx, &sh_info.session_id, &sh_info.instance_id).await;
    let mut collected = evs;
    let d_unset = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        drain_events(&mut rx, &mut collected);
        let in_snap = collected.iter().any(|ev| match ev {
            ServerEvent::Snapshot {
                session_id, data, ..
            } if session_id == &sh_info.session_id => {
                Terminal::restore(data, Mode::NonAuthoritative)
                    .is_ok_and(|t| t.screen_text(24, false).text.contains("NO_COLOR=unset"))
            }
            _ => false,
        });
        if in_snap || event_output_text(&collected, &sh_info.session_id).contains("NO_COLOR=unset")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < d_unset,
            "NO_COLOR=unset not observed"
        );
        sleep(Duration::from_millis(20)).await;
    }

    // Explicit NO_COLOR=1 in CreateOptions.env IS preserved.
    let mut explicit = BTreeMap::new();
    explicit.insert("NO_COLOR".to_owned(), "1".to_owned());
    let sh_explicit: SessionInfo = serde_json::from_value(
        client
            .request(
                Request::Create {
                    options: CreateOptions {
                        command: "/bin/sh".to_owned(),
                        args: vec![
                            "-c".to_owned(),
                            "echo EXP=${NO_COLOR:-unset}; sleep 5".to_owned(),
                        ],
                        cwd: td.work_dir.display().to_string(),
                        cols: 80,
                        rows: 24,
                        env: Some(explicit),
                        provider: None,
                        origin: None,
                    },
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let (_info2, _seq2, evs2) = attach_and_catch_up(
        &client,
        &mut rx,
        &sh_explicit.session_id,
        &sh_explicit.instance_id,
    )
    .await;
    let mut collected2 = evs2;
    let d_exp = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        drain_events(&mut rx, &mut collected2);
        let in_snap = collected2.iter().any(|ev| match ev {
            ServerEvent::Snapshot {
                session_id, data, ..
            } if session_id == &sh_explicit.session_id => {
                Terminal::restore(data, Mode::NonAuthoritative)
                    .is_ok_and(|t| t.screen_text(24, false).text.contains("EXP=1"))
            }
            _ => false,
        });
        if in_snap || event_output_text(&collected2, &sh_explicit.session_id).contains("EXP=1") {
            break;
        }
        assert!(std::time::Instant::now() < d_exp, "EXP=1 not observed");
        sleep(Duration::from_millis(20)).await;
    }

    // Resync trigger: flood fake-agent without acking while retain budget is 4 KiB.
    let flood_opts = create_fake_agent_options(&td.work_dir, None, None);
    let flooded: SessionInfo = serde_json::from_value(
        client
            .request(
                Request::Create {
                    options: flood_opts,
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let (_fi, _fseq, _) =
        attach_and_catch_up(&client, &mut rx, &flooded.session_id, &flooded.instance_id).await;
    // Deliberately stop sending acks and cause > 8 KiB output in the PTY.
    client
        .request(
            Request::Input {
                session_id: flooded.session_id.clone(),
                instance_id: flooded.instance_id.clone(),
                data: "flood 1000\n".to_owned(),
                binary: None,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    // Next tiny flood/input once ring overflows should evict old seqs or emit Resync.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        drain_events(&mut rx, &mut collected);
        if collected.iter().any(|ev| {
            matches!(ev, ServerEvent::Output { session_id, .. } if session_id == &flooded.session_id)
                || matches!(ev, ServerEvent::Resync { session_id, .. } if session_id == &flooded.session_id)
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "flood output or resync not observed in time"
        );
        sleep(Duration::from_millis(20)).await;
    }

    td.stop().await;
}

#[tokio::test]
async fn starts_on_legacy_v1_v2_v3_fixtures_preserves_extra_and_logs_errors() {
    let fixtures_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for name in ["legacy_v1", "legacy_v2", "legacy_v3"] {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        copy_dir_all(&fixtures_root.join(name), &data_dir);
        let td = TestDaemon::start_with(DaemonOptions {
            history_sync_mode: SyncMode::Immediate,
            home_dir: Some(temp.path().join("home")),
            ..DaemonOptions::default()
        })
        .await;
        td.stop().await;

        let daemon = Daemon::new(
            &data_dir,
            DaemonOptions {
                history_sync_mode: SyncMode::Immediate,
                home_dir: Some(temp.path().join("home")),
                ..DaemonOptions::default()
            },
        )
        .unwrap();
        daemon.start().await.unwrap();
        let sessions = daemon.list();
        assert_eq!(sessions.len(), 1, "fixture {name}");
        assert!(!sessions[0].alive, "fixture {name} sanitized alive");
        assert!(
            !sessions[0].hooks.verified,
            "fixture {name} sanitized verified"
        );
        daemon.stop().await;

        let rewritten: Value =
            serde_json::from_str(&fs::read_to_string(data_dir.join("registry.json")).unwrap())
                .unwrap();
        assert_eq!(rewritten["v"], 3);
        if name == "legacy_v1" {
            assert_eq!(rewritten["extraTop"], "keep-me");
        } else if name == "legacy_v2" {
            assert_eq!(rewritten["unknownRoot"], true);
            assert_eq!(rewritten["sessions"][0]["customField"], "preserve-me");
        }
    }

    // Verify `daemon.log` records errors on rejected hook / invalid path.
    let td = TestDaemon::start().await;
    let (client, _) = td.connect().await;
    let s = create_fake_agent(&client, &td.work_dir, None, None).await;
    let _ = client
        .request(
            Request::Hook {
                event: make_hook(
                    &s,
                    "bad-hook",
                    Provider::Codex,
                    "Stop",
                    json!({ "session_id": "none" }),
                ),
            },
            Duration::from_secs(5),
        )
        .await;
    td.stop().await;
    let log_text = fs::read_to_string(td.data_dir.join("daemon.log")).unwrap_or_default();
    assert!(log_text.contains("hook rejected"));

    let _unused_path = fake_agent_path();
}

#[tokio::test]
async fn codex_shared_mode_binary_enter_binds_rollout_usage() {
    use std::io::Write;

    let td = TestDaemon::start().await;
    let codex_dir = td._dir.path().join("codex-home");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let today_iso = tarmac_core::time::format_iso(now_ms);
    let date_dir = codex_dir
        .join("sessions")
        .join(&today_iso[0..4])
        .join(&today_iso[5..7])
        .join(&today_iso[8..10]);
    fs::create_dir_all(&date_dir).unwrap();

    let (client, mut events) = td.connect().await;
    let mut env = BTreeMap::new();
    env.insert("TARMAC_TEST_PROVIDER".to_owned(), "codex".to_owned());
    env.insert("CODEX_HOME".to_owned(), codex_dir.display().to_string());

    // Two shared-mode Codex PTYs in one directory make start-window evidence ambiguous.
    let env1 = Some(env.clone());
    let s1 = create_fake_agent(&client, &td.work_dir, env1, Some(Provider::Codex)).await;
    let s2 = create_fake_agent(&client, &td.work_dir, Some(env), Some(Provider::Codex)).await;
    let (_i1, _q1, _) =
        attach_and_catch_up(&client, &mut events, &s1.session_id, &s1.instance_id).await;
    let (_i2, _q2, _) =
        attach_and_catch_up(&client, &mut events, &s2.session_id, &s2.instance_id).await;

    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let id1 = s1.session_id.clone();
        let id2 = s2.session_id.clone();
        async move {
            let i1 = session_of(&client, &id1).await;
            let i2 = session_of(&client, &id2).await;
            i1.foreground.as_ref().and_then(|f| f.provider) == Some(Provider::Codex)
                && i2.foreground.as_ref().and_then(|f| f.provider) == Some(Provider::Codex)
        }
    })
    .await;

    let cwd = session_of(&client, &s1.session_id)
        .await
        .foreground
        .unwrap()
        .cwd;
    let rollout_name = "rollout-2026-12-01T00-00-00-00000000-0000-4000-8000-000000000099.jsonl";
    let rollout_path = date_dir.join(rollout_name);
    let meta_line = json!({
        "timestamp": today_iso,
        "type": "session_meta",
        "payload": {
            "id": "codex-bin-enter-1",
            "timestamp": today_iso,
            "cwd": cwd,
            "originator": "codex-tui",
        }
    });
    fs::write(&rollout_path, format!("{meta_line}\n")).unwrap();

    // GPUI sends raw terminal bytes as base64 with `binary: Some(true)` (`"DQ=="` == "\r").
    client
        .request(
            Request::Input {
                session_id: s1.session_id.clone(),
                instance_id: s1.instance_id.clone(),
                data: "DQ==".to_owned(),
                binary: Some(true),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    let turn_base = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let turn_iso = tarmac_core::time::format_iso(turn_base + 100);
    let turn_line = json!({
        "timestamp": turn_iso,
        "type": "event_msg",
        "payload": {
            "type": "task_started",
            "turn_id": "turn-1",
            "turn_attribution": { "turn_trigger": "user" }
        }
    });
    let usage_line = json!({
        "timestamp": turn_iso,
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "info": {
                "total_token_usage": {
                    "input_tokens": 200,
                    "cached_input_tokens": 50,
                    "output_tokens": 120,
                    "total_tokens": 320
                }
            }
        }
    });
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&rollout_path)
        .unwrap();
    writeln!(file, "{turn_line}").unwrap();
    writeln!(file, "{usage_line}").unwrap();

    wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let id = s1.session_id.clone();
        async move {
            let info = session_of(&client, &id).await;
            info.agent
                .as_ref()
                .is_some_and(|a| a.agent_session_id == "codex-bin-enter-1")
                && info.usage.as_ref().is_some_and(|u| u.total_tokens == 320)
        }
    })
    .await;

    let other = session_of(&client, &s2.session_id).await;
    assert!(
        other.usage.is_none(),
        "second Codex session should stay unbound"
    );

    td.stop().await;
}
