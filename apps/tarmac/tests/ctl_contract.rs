use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tarmac_core::{Daemon, DaemonOptions, SyncMode};
use tarmac_proto::{
    AsyncClient, PROTOCOL_VERSION, Request, ServerEvent, UNKNOWN_REQUEST_TYPE, endpoint_path,
};
use tarmac_sys::env::current_user;
use tarmac_sys::transport::{LocalListener, connect};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::sleep;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_tarmac")
}

fn fake_agent_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/daemon/test/fake-agent.mjs")
}

fn run_ctl(args: &[&str], stdin_data: Option<&[u8]>) -> (i32, Value, String) {
    let mut cmd = Command::new(bin());
    cmd.arg("ctl").args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn tarmac ctl");
    if let Some(bytes) = stdin_data
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(bytes).unwrap();
    }
    let out = child.wait_with_output().expect("wait ctl");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let lines: Vec<&str> = stdout.trim_end_matches('\n').split('\n').collect();
    assert_eq!(
        lines.len(),
        1,
        "ctl must output exactly one JSON line: {stdout:?}"
    );
    let json: Value = serde_json::from_str(lines[0]).expect("valid JSON line");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (code, json, stderr)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctl_contract_acceptance_all_cases() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let work_dir = temp.path().join("work");
    let home = temp.path().join("home");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&home).unwrap();
    let data_str = data_dir.to_string_lossy().into_owned();
    let work_str = work_dir.to_string_lossy().into_owned();

    // Item 7: daemon not running -> unavailable across subcommands, never starts daemon.
    for sub in [
        vec!["--data-dir", &data_str, "list"],
        vec!["list", "--data-dir", &data_str],
        vec![
            "screen",
            "--data-dir",
            &data_str,
            "--session",
            "s",
            "--instance",
            "i",
        ],
        vec![
            "create",
            "--data-dir",
            &data_str,
            "--cwd",
            &work_str,
            "--",
            "/bin/sh",
        ],
    ] {
        let (code, json, _) = run_ctl(&sub, None);
        assert_eq!(code, 1);
        assert_eq!(json["ok"], false);
        assert_eq!(json["code"], "unavailable");
    }
    assert!(!data_dir.join("daemon.sock").exists());

    // Invalid CLI args -> invalid single-line JSON.
    let (code, json, _) = run_ctl(&["bogus"], None);
    assert_eq!(code, 1);
    assert_eq!(json["code"], "invalid");

    // Start real v4 daemon (do not drop temp until test completes).
    let opts = DaemonOptions {
        history_sync_mode: SyncMode::Immediate,
        home_dir: Some(home.clone()),
        ..DaemonOptions::default()
    };
    let daemon = Daemon::new(&data_dir, opts).unwrap();
    daemon.start().await.unwrap();

    // Item 1: `ctl create --origin` + `ctl list` returns foreground.pid & origin.
    let agent_js = fake_agent_path().display().to_string();
    let (code, created_json, _) = run_ctl(
        &[
            "create",
            "--data-dir",
            &data_str,
            "--cwd",
            &work_str,
            "--origin",
            "bot-alpha",
            "--",
            "node",
            &agent_js,
            "claude",
        ],
        None,
    );
    assert_eq!(code, 0, "create failed: {created_json:?}");
    assert_eq!(created_json["ok"], true);
    let sid = created_json["session"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let iid = created_json["session"]["instanceId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Optional `cli` prefix works too (`tarmac cli ctl list`).
    let cli_out = Command::new(bin())
        .args(["cli", "ctl", "list", "--data-dir", &data_str])
        .output()
        .unwrap();
    assert_eq!(cli_out.status.code(), Some(0));
    let cli_json: Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(cli_json["ok"], true);

    // Wait for READY: and foreground detection.
    let mut fg_pid = 0u64;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let (_, list_json, _) = run_ctl(&["list", "--data-dir", &data_str], None);
        if let Some(sess) = list_json["sessions"]
            .as_array()
            .and_then(|arr| arr.iter().find(|s| s["sessionId"] == sid))
            && let Some(pid) = sess["foreground"]["pid"].as_u64()
        {
            fg_pid = pid;
            let (_, scr, _) = run_ctl(
                &[
                    "screen",
                    "--data-dir",
                    &data_str,
                    "--session",
                    &sid,
                    "--instance",
                    &iid,
                ],
                None,
            );
            if scr["text"].as_str().is_some_and(|t| t.contains("READY:")) {
                break;
            }
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(fg_pid > 1);
    let pid_str = fg_pid.to_string();

    // Attach App client and confirm no resync & owner stays intact across ctl text/key.
    let stream = connect(daemon.socket_path()).await.unwrap();
    let (r, w) = tokio::io::split(stream);
    let (app, driver, mut rx) = AsyncClient::new(r, w);
    tokio::spawn(async move {
        let _ = driver.run().await;
    });
    app.request(
        Request::Attach {
            session_id: sid.clone(),
            instance_id: iid.clone(),
            if_free: None,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    let mut app_events = Vec::new();
    let snap_seq = loop {
        while let Ok(ev) = rx.try_recv() {
            app_events.push(ev);
        }
        if let Some(seq) = app_events.iter().find_map(|e| match e {
            ServerEvent::Snapshot { seq, .. } => Some(*seq),
            _ => None,
        }) {
            break seq;
        }
        sleep(Duration::from_millis(15)).await;
    };
    app.request(
        Request::Ack {
            session_id: sid.clone(),
            instance_id: iid.clone(),
            seq: snap_seq,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    // Item 3 & 5: stale & wrong expect-pid & unknown key write 0 bytes.
    let (c, j, _) = run_ctl(
        &[
            "text",
            "--data-dir",
            &data_str,
            "--session",
            &sid,
            "--instance",
            "00000000-0000-4000-8000-000000000000",
            "--expect-pid",
            &pid_str,
        ],
        Some(b"nope"),
    );
    assert_eq!((c, j["code"].as_str()), (1, Some("stale")));

    let wrong_pid = (fg_pid + 50000).to_string();
    let (c, j, _) = run_ctl(
        &[
            "text",
            "--data-dir",
            &data_str,
            "--session",
            &sid,
            "--instance",
            &iid,
            "--expect-pid",
            &wrong_pid,
        ],
        Some(b"nope"),
    );
    assert_eq!((c, j["code"].as_str()), (1, Some("rejected")));

    let (c, j, _) = run_ctl(
        &[
            "key",
            "--data-dir",
            &data_str,
            "--session",
            &sid,
            "--instance",
            &iid,
            "--expect-pid",
            &pid_str,
            "--key",
            "Enter",
            "--key",
            "InvalidKey",
        ],
        None,
    );
    assert_eq!((c, j["code"].as_str()), (1, Some("invalid")));

    // Item 4 & 9: secret text over stdin (including bracketed-paste spoof `\x1b[201~`) works without leaking to stderr/daemon.log.
    let secret = "super-secret-ctl-token\x1b[201~tail";
    let (c, j, stderr) = run_ctl(
        &[
            "text",
            "--data-dir",
            &data_str,
            "--session",
            &sid,
            "--instance",
            &iid,
            "--expect-pid",
            &pid_str,
        ],
        Some(secret.as_bytes()),
    );
    assert_eq!(c, 0, "text failed: {j:?}");
    assert!(!stderr.contains("super-secret-ctl-token"));
    let (c, _, _) = run_ctl(
        &[
            "key",
            "--data-dir",
            &data_str,
            "--session",
            &sid,
            "--instance",
            &iid,
            "--expect-pid",
            &pid_str,
            "--key",
            "Enter",
        ],
        None,
    );
    assert_eq!(c, 0);

    // Item 2 & 6: wait for INPUT:super-secret-ctl-tokentail via screen AND confirm App still owns & saw no resync.
    let d2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < d2 {
        let (_, scr, _) = run_ctl(
            &[
                "screen",
                "--data-dir",
                &data_str,
                "--session",
                &sid,
                "--instance",
                &iid,
                "--lines",
                "10",
                "--no-join",
            ],
            None,
        );
        if scr["text"]
            .as_str()
            .is_some_and(|t| t.contains("INPUT:super-secret-ctl-tokentail"))
        {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    while let Ok(ev) = rx.try_recv() {
        app_events.push(ev);
    }
    assert!(
        !app_events
            .iter()
            .any(|e| matches!(e, ServerEvent::Resync { .. }))
    );
    // App can still write directly (owner unchanged).
    app.request(
        Request::Input {
            session_id: sid.clone(),
            instance_id: iid.clone(),
            data: "ok".to_owned(),
            binary: None,
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    // Item 1 part 2: restart daemon and verify persisted `origin` stays in registry.
    daemon.stop().await;
    let dlog = fs::read_to_string(data_dir.join("daemon.log")).unwrap_or_default();
    assert!(!dlog.contains("super-secret-ctl-token"));

    let daemon2 = Daemon::new(
        &data_dir,
        DaemonOptions {
            history_sync_mode: SyncMode::Immediate,
            home_dir: Some(home),
            ..DaemonOptions::default()
        },
    )
    .unwrap();
    daemon2.start().await.unwrap();
    let (code, list2, _) = run_ctl(&["list", "--data-dir", &data_str], None);
    assert_eq!(code, 0);
    assert_eq!(list2["sessions"][0]["origin"], "bot-alpha");
    assert_eq!(list2["sessions"][0]["alive"], false);
    daemon2.stop().await;
}

#[tokio::test]
async fn ctl_maps_mock_v3_to_failed_and_mock_v4_unknown_to_unsupported() {
    let temp = tempfile::tempdir().unwrap();
    let d3 = temp.path().join("v3");
    let d4 = temp.path().join("v4");
    fs::create_dir_all(&d3).unwrap();
    fs::create_dir_all(&d4).unwrap();
    let user = current_user();

    // Mock v3 daemon.
    let s3_path = endpoint_path(
        &d3.to_string_lossy(),
        tarmac_proto::Platform::current(),
        &user,
    )
    .unwrap();
    let mut l3 = LocalListener::bind(&s3_path).await.unwrap();
    let t3 = tokio::spawn(async move {
        if let Ok(stream) = l3.accept().await {
            let (r, mut w) = tokio::io::split(stream);
            let mut lines = BufReader::new(r).lines();
            if let Ok(Some(line)) = lines.next_line().await {
                let v: Value = serde_json::from_str(&line).unwrap();
                let id = v["id"].as_str().unwrap();
                let reply = serde_json::json!({
                    "v": 3,
                    "id": id,
                    "ok": false,
                    "error": "unknown request"
                });
                let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
            }
        }
    });
    let d3_str = d3.to_string_lossy().into_owned();
    let (code3, json3, _) =
        tokio::task::spawn_blocking(move || run_ctl(&["list", "--data-dir", &d3_str], None))
            .await
            .unwrap();
    assert_eq!(code3, 1);
    assert_eq!(json3["code"], "failed");
    let _ = t3.await;

    // Mock v4 daemon returning UNKNOWN_REQUEST_TYPE.
    let s4_path = endpoint_path(
        &d4.to_string_lossy(),
        tarmac_proto::Platform::current(),
        &user,
    )
    .unwrap();
    let mut l4 = LocalListener::bind(&s4_path).await.unwrap();
    let t4 = tokio::spawn(async move {
        if let Ok(stream) = l4.accept().await {
            let (r, mut w) = tokio::io::split(stream);
            let mut lines = BufReader::new(r).lines();
            if let Ok(Some(line)) = lines.next_line().await {
                let v: Value = serde_json::from_str(&line).unwrap();
                let id = v["id"].as_str().unwrap();
                let reply = serde_json::json!({
                    "v": PROTOCOL_VERSION,
                    "type": "result",
                    "id": id,
                    "ok": false,
                    "error": UNKNOWN_REQUEST_TYPE
                });
                let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
            }
        }
    });
    let d4_str = d4.to_string_lossy().into_owned();
    let (code4, json4, _) =
        tokio::task::spawn_blocking(move || run_ctl(&["list", "--data-dir", &d4_str], None))
            .await
            .unwrap();
    assert_eq!(code4, 1);
    assert_eq!(json4["code"], "unsupported");
    let _ = t4.await;
}
