//! Blackbox tests for post-restart session restore metadata and anti-misresume safeguards
//! (docs/app-rust-spec.md section 13).

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use tarmac_core::{Daemon, DaemonOptions, SyncMode};
use tarmac_proto::{CreateOptions, HookEnvelope, Provider, Request, SessionInfo};

fn make_hook(
    event_id: &str,
    session_id: &str,
    instance_id: &str,
    provider: Provider,
    agent_session_id: &str,
) -> HookEnvelope {
    let mut payload = serde_json::Map::new();
    payload.insert(
        "hook_event_name".to_owned(),
        Value::String("UserPromptSubmit".to_owned()),
    );
    payload.insert(
        "session_id".to_owned(),
        Value::String(agent_session_id.to_owned()),
    );
    payload.insert("prompt".to_owned(), Value::String("hello".to_owned()));
    HookEnvelope {
        event_id: event_id.to_owned(),
        session_id: session_id.to_owned(),
        instance_id: instance_id.to_owned(),
        provider,
        agent_pid: None,
        hook_pid: None,
        hook_started_at: None,
        payload,
    }
}

fn create_sleep_options(cwd: &std::path::Path) -> CreateOptions {
    let script = if cfg!(windows) {
        "Start-Sleep -Seconds 60"
    } else {
        "sleep 60"
    };
    let (command, args) = if cfg!(windows) {
        (
            "powershell.exe".to_owned(),
            vec![
                "-NoProfile".to_owned(),
                "-Command".to_owned(),
                script.to_owned(),
            ],
        )
    } else {
        (
            "/bin/sh".to_owned(),
            vec!["-c".to_owned(), script.to_owned()],
        )
    };
    CreateOptions {
        command,
        args,
        cwd: cwd.to_string_lossy().into_owned(),
        cols: 80,
        rows: 24,
        env: Some(BTreeMap::new()),
        provider: None,
        origin: None,
    }
}

#[tokio::test]
async fn restart_preserves_restore_metadata_and_close_dismisses_it() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let work_dir = temp.path().join("work");
    let proj_dir = work_dir.join("proj");
    let home_dir = temp.path().join("home");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&proj_dir).unwrap();
    fs::create_dir_all(&home_dir).unwrap();

    let d1 = Daemon::new(
        &data_dir,
        DaemonOptions {
            home_dir: Some(home_dir.clone()),
            history_sync_mode: SyncMode::Immediate,
            ..DaemonOptions::default()
        },
    )
    .unwrap();
    d1.start().await.unwrap();
    let td1 = common::TestDaemon {
        _dir: tempfile::tempdir().unwrap(),
        data_dir: data_dir.clone(),
        work_dir: work_dir.clone(),
        daemon: d1.clone(),
    };
    let (client, _rx) = td1.connect().await;
    let mut env = BTreeMap::new();
    env.insert("TARMAC_TEST_PROVIDER".to_owned(), "claude".to_owned());
    let created =
        common::create_fake_agent(&client, &proj_dir, Some(env), Some(Provider::Claude)).await;
    assert!(created.restore.is_none());

    common::wait_until(Duration::from_secs(5), || {
        let client = client.clone();
        let sid = created.session_id.clone();
        async move {
            common::session_of(&client, &sid)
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
                    "ev-1",
                    &created.session_id,
                    &created.instance_id,
                    Provider::Claude,
                    "claude-conv-1",
                ),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    drop(client);
    d1.stop().await;
    drop(td1);

    let d2 = Daemon::new(
        &data_dir,
        DaemonOptions {
            home_dir: Some(home_dir.clone()),
            history_sync_mode: SyncMode::Immediate,
            ..DaemonOptions::default()
        },
    )
    .unwrap();
    d2.start().await.unwrap();
    let list = d2.list();
    let restored = list
        .iter()
        .find(|s| s.session_id == created.session_id)
        .expect("restored session present");
    assert!(!restored.alive);
    let restore = restored
        .restore
        .as_ref()
        .expect("restore metadata populated");
    assert!(restore.restorable);
    assert_eq!(restore.cwd_exists, Some(true));
    assert_eq!(restore.provider, Some(Provider::Claude));
    assert_eq!(restore.agent_session_id.as_deref(), Some("claude-conv-1"));
    assert!(!restore.ambiguous);

    // Deleting the workspace directory turns cwd_exists into false cleanly.
    fs::remove_dir_all(&proj_dir).unwrap();
    let list_missing = d2.list();
    let missing_restore = list_missing
        .iter()
        .find(|s| s.session_id == created.session_id)
        .unwrap()
        .restore
        .as_ref()
        .unwrap();
    assert_eq!(missing_restore.cwd_exists, Some(false));

    // Closing the restored dead session via Request::Close dismisses its restore record.
    let td2 = common::TestDaemon {
        _dir: tempfile::tempdir().unwrap(),
        data_dir: data_dir.clone(),
        work_dir: PathBuf::from(&work_dir),
        daemon: d2.clone(),
    };
    let (client2, _rx2) = td2.connect().await;
    client2
        .request(
            Request::Close {
                session_id: created.session_id.clone(),
                instance_id: created.instance_id.clone(),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let after_dismiss = d2
        .list()
        .into_iter()
        .find(|s| s.session_id == created.session_id)
        .unwrap();
    assert!(after_dismiss.restore.is_none());

    drop(client2);
    d2.stop().await;
}

#[tokio::test]
async fn duplicate_conversations_and_explicit_live_close_prevent_misresume() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let work_dir = temp.path().join("work");
    let home_dir = temp.path().join("home");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&home_dir).unwrap();

    // Seed registry with two crashed sessions sharing the same agentSessionId and one legacy entry.
    let reg = json!({
        "v": 3,
        "sessions": [
            {
                "session": {
                    "sessionId": "s-dup-1",
                    "instanceId": "i-dup-1",
                    "pid": 1001,
                    "command": "/bin/sh",
                    "args": [],
                    "cwd": work_dir.to_string_lossy(),
                    "cols": 80,
                    "rows": 24,
                    "alive": true,
                    "agent": {
                        "provider": "claude",
                        "agentSessionId": "shared-conv",
                        "agentRunId": "1001",
                        "activity": "waiting",
                        "pendingTools": []
                    },
                    "hooks": {"configured": true, "verified": true},
                    "history": {"records": [], "readSeq": 0, "unread": 0}
                }
            },
            {
                "session": {
                    "sessionId": "s-dup-2",
                    "instanceId": "i-dup-2",
                    "pid": 1002,
                    "command": "/bin/sh",
                    "args": [],
                    "cwd": work_dir.to_string_lossy(),
                    "cols": 80,
                    "rows": 24,
                    "alive": true,
                    "agent": {
                        "provider": "claude",
                        "agentSessionId": "shared-conv",
                        "agentRunId": "1002",
                        "activity": "waiting",
                        "pendingTools": []
                    },
                    "hooks": {"configured": true, "verified": true},
                    "history": {"records": [], "readSeq": 0, "unread": 0}
                }
            }
        ]
    });
    fs::write(data_dir.join("registry.json"), reg.to_string()).unwrap();

    let daemon = Daemon::new(
        &data_dir,
        DaemonOptions {
            home_dir: Some(home_dir),
            history_sync_mode: SyncMode::Immediate,
            ..DaemonOptions::default()
        },
    )
    .unwrap();
    daemon.start().await.unwrap();

    let list = daemon.list();
    for id in ["s-dup-1", "s-dup-2"] {
        let entry = list.iter().find(|s| s.session_id == id).unwrap();
        assert!(!entry.alive);
        let r = entry.restore.as_ref().expect("restorable after crash");
        assert!(r.restorable);
        assert!(r.ambiguous, "duplicate conversation id must mark ambiguous");
    }

    // Explicitly closing a live session clears restore so restarting does not resurrect it.
    let td = common::TestDaemon {
        _dir: tempfile::tempdir().unwrap(),
        data_dir: data_dir.clone(),
        work_dir: work_dir.clone(),
        daemon: daemon.clone(),
    };
    let (client, _rx) = td.connect().await;
    let live: SessionInfo = serde_json::from_value(
        client
            .request(
                Request::Create {
                    options: create_sleep_options(&work_dir),
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    client
        .request(
            Request::Close {
                session_id: live.session_id.clone(),
                instance_id: live.instance_id.clone(),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    common::wait_until(Duration::from_secs(5), || async {
        !common::session_of(&client, &live.session_id).await.alive
    })
    .await;

    let dead = common::session_of(&client, &live.session_id).await;
    assert!(dead.restore.is_none());

    drop(client);
    daemon.stop().await;
}
