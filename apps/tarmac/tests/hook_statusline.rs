use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tarmac_core::{Daemon, DaemonOptions, SyncMode};
use tarmac_proto::{AsyncClient, CreateOptions, Request, SessionInfo};
use tarmac_sys::files::ensure_private_data_dir;
use tarmac_sys::transport::connect;
use tokio::time::sleep;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_tarmac")
}

fn run_bin(args: &[&str], env_pairs: &[(&str, &str)], stdin_bytes: &[u8]) -> (i32, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env_pairs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_bytes);
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn hook_exits_zero_prints_contract_stdout_and_records_failure_markers() {
    let temp = tempfile::tempdir().unwrap();
    let fail_dir = temp.path().join("hook-failures");
    ensure_private_data_dir(&fail_dir).unwrap();
    let dead_sock = temp.path().join("missing.sock");

    // Non-kimi prints `{}\n`, kimi stays silent; dead socket still exits 0 and writes failure marker.
    for (provider, expect_out) in [
        ("claude", "{}\n"),
        ("codex", "{}\n"),
        ("agy", "{}\n"),
        ("kimi", ""),
    ] {
        let payload = br#"{"hook_event_name":"SessionStart","session_id":"s-1"}"#;
        let (code, stdout, stderr) = run_bin(
            &["hook", provider],
            &[
                ("TARMAC_SOCKET", dead_sock.to_str().unwrap()),
                ("TARMAC_SESSION_ID", "11111111-1111-4111-8111-111111111111"),
                ("TARMAC_INSTANCE_ID", "22222222-2222-4222-8222-222222222222"),
                ("TARMAC_HOOK_FAILURE_DIR", fail_dir.to_str().unwrap()),
            ],
            payload,
        );
        assert_eq!(code, 0, "provider {provider}");
        assert_eq!(stdout, expect_out, "provider {provider}");
        assert_eq!(stderr, "", "provider {provider}");
    }

    let markers: Vec<_> = fs::read_dir(&fail_dir).unwrap().flatten().collect();
    assert_eq!(markers.len(), 4);
    let body = fs::read_to_string(markers[0].path()).unwrap();
    assert!(body.contains("unavailable"));

    // Oversized payload (> 4 MiB) still exits 0 with `{}\n` and never leaks stdin to stdout/stderr.
    let huge = vec![b'x'; 5 * 1024 * 1024];
    let (code, stdout, stderr) = run_bin(
        &["hook", "claude"],
        &[
            ("TARMAC_SOCKET", dead_sock.to_str().unwrap()),
            ("TARMAC_SESSION_ID", "11111111-1111-4111-8111-111111111111"),
            ("TARMAC_INSTANCE_ID", "22222222-2222-4222-8222-222222222222"),
            ("TARMAC_HOOK_FAILURE_DIR", fail_dir.to_str().unwrap()),
        ],
        &huge,
    );
    assert_eq!(code, 0);
    assert_eq!(stdout, "{}\n");
    assert_eq!(stderr, "");
}

/// The agy statusLine the hooks card writes: `--forward` is optional, and cmd.exe passes the
/// ` # tarmac-app` marker on as arguments.
#[test]
fn statusline_forward_is_optional_and_a_trailing_marker_is_ignored() {
    let run = |args: &[&str]| {
        let mut cmd = Command::new(bin());
        cmd.args(args)
            .env_remove("TARMAC_SOCKET")
            .env_remove("TARMAC_SESSION_ID")
            .env_remove("TARMAC_INSTANCE_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"session_id":"s"}"#)
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    assert_eq!(run(&["statusline", "agy"]), (0, String::new()));
    assert_eq!(
        run(&["statusline", "agy", "#", "tarmac-app"]),
        (0, String::new())
    );
    let (code, out) = run(&[
        "statusline",
        "agy",
        "--forward",
        "echo ok",
        "#",
        "tarmac-app",
    ]);
    assert_eq!((code, out.trim_end()), (0, "ok"));
    assert_eq!(run(&["statusline", "agy", "--forward"]).0, 1);
    assert_eq!(run(&["statusline", "agy", "--forward", " "]).0, 1);
    assert_eq!(run(&["statusline", "agy", "tarmac-app"]).0, 1);
}

#[tokio::test]
async fn hook_and_statusline_deliver_telemetry_and_preserve_forward_exit() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let work_dir = temp.path().join("work");
    let home = temp.path().join("home");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&home).unwrap();

    let daemon = Daemon::new(
        &data_dir,
        DaemonOptions {
            history_sync_mode: SyncMode::Immediate,
            home_dir: Some(home.clone()),
            ..DaemonOptions::default()
        },
    )
    .unwrap();
    daemon.start().await.unwrap();

    let stream = connect(daemon.socket_path()).await.unwrap();
    let (r, w) = tokio::io::split(stream);
    let (client, driver, _) = AsyncClient::new(r, w);
    tokio::spawn(async move {
        let _ = driver.run().await;
    });

    let projects_dir = home.join(".claude/projects/demo");
    fs::create_dir_all(&projects_dir).unwrap();
    let transcript = projects_dir.join("11111111-1111-4111-8111-111111111111.jsonl");
    fs::write(
        &transcript,
        r#"{"type":"assistant","sessionId":"11111111-1111-4111-8111-111111111111","message":{"id":"m1","usage":{"input_tokens":5,"output_tokens":7}}}"#,
    )
    .unwrap();

    // Run a tiny node child acting as `claude` process that stays alive while calling `tarmac hook claude` & `statusline`.
    let runner = work_dir.join("run-claude.mjs");
    let hook_cmd_bin = bin().replace('\\', "\\\\");
    let tr_str = transcript.display().to_string().replace('\\', "\\\\");
    fs::write(
        &runner,
        format!(
            r#"
import {{ execFileSync }} from 'node:child_process';
process.title = 'claude';
execFileSync('{hook_cmd_bin}', ['hook', 'claude'], {{
  input: JSON.stringify({{
    hook_event_name: 'SessionStart',
    session_id: '11111111-1111-4111-8111-111111111111',
    transcript_path: '{tr_str}'
  }})
}});
execFileSync('{hook_cmd_bin}', ['cli', 'hook', 'claude'], {{
  input: JSON.stringify({{
    hook_event_name: 'UserPromptSubmit',
    session_id: '11111111-1111-4111-8111-111111111111',
    prompt: 'hello from real hook binary'
  }})
}});
setTimeout(() => process.exit(0), 4000);
"#
        ),
    )
    .unwrap();

    let created: SessionInfo = serde_json::from_value(
        client
            .request(
                Request::Create {
                    options: CreateOptions {
                        command: "node".to_owned(),
                        args: vec![runner.display().to_string()],
                        cwd: work_dir.display().to_string(),
                        cols: 80,
                        rows: 24,
                        env: None,
                        provider: Some(tarmac_proto::Provider::Claude),
                        origin: None,
                    },
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let list: Vec<SessionInfo> = serde_json::from_value(
            client
                .request(Request::List, Duration::from_secs(5))
                .await
                .unwrap(),
        )
        .unwrap();
        if let Some(s) = list.iter().find(|s| s.session_id == created.session_id)
            && s.hooks.verified
            && s.history
                .records
                .first()
                .is_some_and(|r| r.prompt == "hello from real hook binary")
        {
            break;
        }
        assert!(Instant::now() < deadline, "hook telemetry did not arrive");
        sleep(Duration::from_millis(25)).await;
    }

    // Statusline forward test: preserves forwarded stdout & exit code (e.g. 7), strips ELECTRON_RUN_AS_NODE.
    let (code, out, _) = run_bin(
        &[
            "statusline",
            "claude",
            "--forward",
            "printf 'STATUS:%s' \"${ELECTRON_RUN_AS_NODE:-clean}\"; exit 7",
        ],
        &[("ELECTRON_RUN_AS_NODE", "1")],
        br#"{"session_id":"11111111-1111-4111-8111-111111111111"}"#,
    );
    assert_eq!(code, 7);
    assert_eq!(out, "STATUS:clean");

    daemon.stop().await;
}
