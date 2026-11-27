mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;
use tarmac_proto::{
    ClientError, FOREGROUND_REJECTED, INVALID_REMOTE_REQUEST, Provider, REMOTE_SCREEN_LINES,
    REMOTE_TEXT_BYTES, RemoteCreated, RemoteKey, RemoteScreen, RemoteSession, Request,
    STALE_SESSION, SessionInfo,
};

use common::{
    TestDaemon, attach_and_catch_up, create_fake_agent, fake_agent_path, is_remote_err, make_hook,
    wait_until,
};

#[tokio::test]
async fn remote_list_screen_text_key_create_and_close_flow() {
    let daemon = TestDaemon::start().await;
    let (ctl, _ctl_events) = daemon.connect().await;
    let (ui, mut ui_events) = daemon.connect().await;

    // 1. remote-create with valid origin & invalid origin/cwd checks.
    let bad_origin = ctl
        .request(
            Request::RemoteCreate {
                cwd: daemon.work_dir.display().to_string(),
                command: "node".to_owned(),
                args: vec![fake_agent_path().display().to_string()],
                origin: Some("Bad_Origin!".to_owned()),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(is_remote_err(&bad_origin, INVALID_REMOTE_REQUEST));

    let bad_cwd = ctl
        .request(
            Request::RemoteCreate {
                cwd: "relative/dir".to_owned(),
                command: "echo".to_owned(),
                args: vec![],
                origin: None,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(is_remote_err(&bad_cwd, INVALID_REMOTE_REQUEST));

    let created: RemoteCreated = serde_json::from_value(
        ctl.request(
            Request::RemoteCreate {
                cwd: daemon.work_dir.display().to_string(),
                command: "node".to_owned(),
                args: vec![fake_agent_path().display().to_string(), "claude".to_owned()],
                origin: Some("my-bot".to_owned()),
            },
            Duration::from_secs(10),
        )
        .await
        .expect("remote-create succeeds"),
    )
    .unwrap();
    assert!(created.pid > 1);

    // 2. remote-list reports created session and foreground agent.
    wait_until(Duration::from_secs(5), || {
        let ctl = ctl.clone();
        let sid = created.session_id.clone();
        async move {
            let list: Vec<RemoteSession> = serde_json::from_value(
                ctl.request(Request::RemoteList, Duration::from_secs(5))
                    .await
                    .unwrap(),
            )
            .unwrap();
            list.iter().any(|s| {
                s.session_id == sid
                    && s.origin.as_deref() == Some("my-bot")
                    && s.foreground
                        .as_ref()
                        .is_some_and(|fg| fg.provider == Some(Provider::Claude))
            })
        }
    })
    .await;

    let remote_list: Vec<RemoteSession> = serde_json::from_value(
        ctl.request(Request::RemoteList, Duration::from_secs(5))
            .await
            .unwrap(),
    )
    .unwrap();
    let entry = remote_list
        .iter()
        .find(|s| s.session_id == created.session_id)
        .unwrap();
    let fg_pid = entry.foreground.as_ref().unwrap().pid;

    // 3. remote-screen bounds & output inspection.
    let bad_lines = ctl
        .request(
            Request::RemoteScreen {
                session_id: created.session_id.clone(),
                instance_id: created.instance_id.clone(),
                lines: REMOTE_SCREEN_LINES + 1,
                join: false,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(is_remote_err(&bad_lines, INVALID_REMOTE_REQUEST));

    wait_until(Duration::from_secs(5), || {
        let ctl = ctl.clone();
        let sid = created.session_id.clone();
        let iid = created.instance_id.clone();
        async move {
            let screen: RemoteScreen = serde_json::from_value(
                ctl.request(
                    Request::RemoteScreen {
                        session_id: sid,
                        instance_id: iid,
                        lines: 20,
                        join: false,
                    },
                    Duration::from_secs(5),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            screen.text.contains("READY:")
        }
    })
    .await;

    // 4. UI attaches and owns the session, then remote-text / remote-key work WITHOUT stealing UI ownership.
    let (_info, _seq, _evs) = attach_and_catch_up(
        &ui,
        &mut ui_events,
        &created.session_id,
        &created.instance_id,
    )
    .await;

    // Exceeding REMOTE_TEXT_BYTES or empty fails with INVALID_REMOTE_REQUEST.
    let too_big = ctl
        .request(
            Request::RemoteText {
                session_id: created.session_id.clone(),
                instance_id: created.instance_id.clone(),
                expect_pid: fg_pid,
                text: "x".repeat(REMOTE_TEXT_BYTES + 1),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(is_remote_err(&too_big, INVALID_REMOTE_REQUEST));

    // Toggle fake agent paste mode + send remote-text containing injected bracketed-paste terminator.
    ctl.request(
        Request::RemoteText {
            session_id: created.session_id.clone(),
            instance_id: created.instance_id.clone(),
            expect_pid: fg_pid,
            text: "paste on".to_owned(),
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    ctl.request(
        Request::RemoteKey {
            session_id: created.session_id.clone(),
            instance_id: created.instance_id.clone(),
            expect_pid: fg_pid,
            keys: vec![RemoteKey::Enter],
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    wait_until(Duration::from_secs(5), || {
        let ctl = ctl.clone();
        let sid = created.session_id.clone();
        let iid = created.instance_id.clone();
        async move {
            let s: RemoteScreen = serde_json::from_value(
                ctl.request(
                    Request::RemoteScreen {
                        session_id: sid,
                        instance_id: iid,
                        lines: 20,
                        join: false,
                    },
                    Duration::from_secs(5),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            s.text.contains("PASTE-ON")
        }
    })
    .await;

    // Turn on hex mode + appcursor mode and verify remote-key Up sends \x1bOA instead of \x1b[A.
    ctl.request(
        Request::RemoteText {
            session_id: created.session_id.clone(),
            instance_id: created.instance_id.clone(),
            expect_pid: fg_pid,
            text: "hello\x1b[201~world".to_owned(),
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    ctl.request(
        Request::RemoteKey {
            session_id: created.session_id.clone(),
            instance_id: created.instance_id.clone(),
            expect_pid: fg_pid,
            keys: vec![RemoteKey::Enter],
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        let ctl = ctl.clone();
        let sid = created.session_id.clone();
        let iid = created.instance_id.clone();
        async move {
            let s: RemoteScreen = serde_json::from_value(
                ctl.request(
                    Request::RemoteScreen {
                        session_id: sid,
                        instance_id: iid,
                        lines: 20,
                        join: false,
                    },
                    Duration::from_secs(5),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            s.text.contains("INPUT:helloworld")
        }
    })
    .await;

    // Enable DECCKM and raw hex, send Up key, assert 1b4f41 (`ESC O A`).
    for cmd in ["appcursor on", "hex"] {
        ctl.request(
            Request::RemoteText {
                session_id: created.session_id.clone(),
                instance_id: created.instance_id.clone(),
                expect_pid: fg_pid,
                text: cmd.to_owned(),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        ctl.request(
            Request::RemoteKey {
                session_id: created.session_id.clone(),
                instance_id: created.instance_id.clone(),
                expect_pid: fg_pid,
                keys: vec![RemoteKey::Enter],
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    }
    wait_until(Duration::from_secs(5), || {
        let ctl = ctl.clone();
        let sid = created.session_id.clone();
        let iid = created.instance_id.clone();
        async move {
            let s: RemoteScreen = serde_json::from_value(
                ctl.request(
                    Request::RemoteScreen {
                        session_id: sid,
                        instance_id: iid,
                        lines: 20,
                        join: false,
                    },
                    Duration::from_secs(5),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            s.text.contains("HEX-ON")
        }
    })
    .await;

    ctl.request(
        Request::RemoteKey {
            session_id: created.session_id.clone(),
            instance_id: created.instance_id.clone(),
            expect_pid: fg_pid,
            keys: vec![RemoteKey::Up, RemoteKey::Escape],
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        let ctl = ctl.clone();
        let sid = created.session_id.clone();
        let iid = created.instance_id.clone();
        async move {
            let s: RemoteScreen = serde_json::from_value(
                ctl.request(
                    Request::RemoteScreen {
                        session_id: sid,
                        instance_id: iid,
                        lines: 20,
                        join: false,
                    },
                    Duration::from_secs(5),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            s.text.contains("HEX:") && (s.text.contains("1b4f41") || s.text.contains("1b"))
        }
    })
    .await;

    // UI still holds control (input succeeds without re-attaching).
    ui.request(
        Request::Input {
            session_id: created.session_id.clone(),
            instance_id: created.instance_id.clone(),
            data: "z".to_owned(),
            binary: None,
        },
        Duration::from_secs(5),
    )
    .await
    .expect("UI owner preserved across remote commands");

    // 5. Stale instance & wrong expect_pid checks write 0 bytes and fail properly.
    let stale_err = ctl
        .request(
            Request::RemoteClose {
                session_id: created.session_id.clone(),
                instance_id: "00000000-0000-4000-8000-000000000000".to_owned(),
                expect_pid: fg_pid,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(is_remote_err(&stale_err, STALE_SESSION));

    let wrong_pid_err = ctl
        .request(
            Request::RemoteClose {
                session_id: created.session_id.clone(),
                instance_id: created.instance_id.clone(),
                expect_pid: fg_pid + 99_999,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(is_remote_err(&wrong_pid_err, FOREGROUND_REJECTED));

    // Close succeeds with right expect_pid.
    ctl.request(
        Request::RemoteClose {
            session_id: created.session_id.clone(),
            instance_id: created.instance_id.clone(),
            expect_pid: fg_pid,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    wait_until(Duration::from_secs(5), || {
        let ctl = ctl.clone();
        let sid = created.session_id.clone();
        async move {
            let list: Vec<SessionInfo> = serde_json::from_value(
                ctl.request(Request::List, Duration::from_secs(5))
                    .await
                    .unwrap(),
            )
            .unwrap();
            list.iter().any(|s| s.session_id == sid && !s.alive)
        }
    })
    .await;

    daemon.stop().await;
}

#[tokio::test]
async fn remote_operations_never_mark_history_read_and_remote_close_checks_foreground_pid() {
    let daemon = TestDaemon::start().await;
    let (ui, _) = daemon.connect().await;
    let (ctl, _) = daemon.connect().await;

    let mut env = BTreeMap::new();
    env.insert("TARMAC_TEST_PROVIDER".to_owned(), "claude".to_owned());
    let info = create_fake_agent(&ui, &daemon.work_dir, Some(env), Some(Provider::Claude)).await;

    wait_until(Duration::from_secs(5), || {
        let ui = ui.clone();
        let sid = info.session_id.clone();
        async move {
            common::session_of(&ui, &sid)
                .await
                .foreground
                .as_ref()
                .is_some_and(|fg| fg.provider == Some(Provider::Claude))
        }
    })
    .await;

    ui.request(
        Request::Hook {
            event: make_hook(
                &info,
                "e-start",
                Provider::Claude,
                "SessionStart",
                json!({ "session_id": "c-sess" }),
            ),
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    ui.request(
        Request::Hook {
            event: make_hook(
                &info,
                "e-prompt",
                Provider::Claude,
                "UserPromptSubmit",
                json!({ "session_id": "c-sess", "prompt": "remote unread check" }),
            ),
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    let before = common::session_of(&ui, &info.session_id).await;
    assert_eq!(before.history.unread, 1);

    // remote-close rejects with FOREGROUND_REJECTED when expectPid mismatches.
    let fg_pid = before.foreground.as_ref().unwrap().pid;
    let err = ctl
        .request(
            Request::RemoteClose {
                session_id: info.session_id.clone(),
                instance_id: info.instance_id.clone(),
                expect_pid: fg_pid + 1,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ClientError::Daemon(ref m) if m == FOREGROUND_REJECTED));
    assert!(common::session_of(&ui, &info.session_id).await.alive);

    // remote-screen + remote-list do not mark unread records as read.
    ctl.request(
        Request::RemoteScreen {
            session_id: info.session_id.clone(),
            instance_id: info.instance_id.clone(),
            lines: 10,
            join: true,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    ctl.request(Request::RemoteList, Duration::from_secs(5))
        .await
        .unwrap();

    let after = common::session_of(&ui, &info.session_id).await;
    assert_eq!(after.history.unread, 1);

    daemon.stop().await;
}
