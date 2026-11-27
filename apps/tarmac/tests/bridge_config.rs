use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tarmac_proto::{PROTOCOL_VERSION, RemoteScreen};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_tarmac")
}

fn read_reply(reader: &mut BufReader<std::process::ChildStdout>, id: &str) -> Value {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF waiting for reply {id}");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id").and_then(Value::as_str) == Some(id) {
            return v;
        }
    }
}

#[test]
fn bridge_starts_detached_daemon_strips_env_and_proxies_protocol_v4() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let work_dir = temp.path().join("work");
    fs::create_dir_all(&work_dir).unwrap();
    let data_str = data_dir.to_string_lossy().into_owned();
    let work_str = work_dir.to_string_lossy().into_owned();

    // First bridge invocation starts detached daemon with TARMAC_*/SSH_* stripped.
    let mut child = Command::new(bin())
        .args(["bridge", "--data-dir", &data_str])
        .env("TARMAC_SESSION_ID", "should-be-stripped")
        .env("SSH_AUTH_SOCK", "/tmp/should-not-leak")
        .env("SSH_CONNECTION", "1.2.3.4 1 5.6.7.8 22")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let mut header_line = String::new();
    reader.read_line(&mut header_line).unwrap();
    let header: Value = serde_json::from_str(&header_line).unwrap();
    assert_eq!(header["tarmacBridge"], 1);
    assert_eq!(header["protocol"], PROTOCOL_VERSION);
    assert_eq!(header["daemon"], "started");
    assert!(header["shell"]["command"].as_str().is_some());

    // Proxy real `remote-list` and `remote-create` printing env inside the spawned daemon.
    // The daemon binds its socket before `ready` flips true, so retry past `daemon initializing`.
    let v1 = {
        let init_deadline = Instant::now() + Duration::from_secs(5);
        let mut req_idx = 0u32;
        loop {
            req_idx += 1;
            let id = format!("b1-{req_idx}");
            writeln!(
                stdin,
                r#"{{"v":{PROTOCOL_VERSION},"id":"{id}","type":"remote-list"}}"#
            )
            .unwrap();
            stdin.flush().unwrap();
            let v = read_reply(&mut reader, &id);
            if v["ok"] == true {
                break v;
            }
            assert_eq!(
                v["error"], "daemon initializing",
                "unexpected list error: {v}"
            );
            assert!(Instant::now() < init_deadline, "daemon stayed initializing");
            std::thread::sleep(Duration::from_millis(15));
        }
    };
    assert_eq!(v1["ok"], true);
    assert_eq!(v1["value"], json!([]));

    let create_req = json!({
        "v": PROTOCOL_VERSION,
        "id": "b2",
        "type": "remote-create",
        "cwd": work_str,
        "command": "/bin/sh",
        "args": ["-c", "echo S=${TARMAC_SESSION_ID:-clean} SSH=${SSH_CONNECTION:-clean}; sleep 2"]
    });
    writeln!(stdin, "{create_req}").unwrap();
    stdin.flush().unwrap();
    let v2 = read_reply(&mut reader, "b2");
    assert_eq!(v2["ok"], true);
    let sid = v2["value"]["sessionId"].as_str().unwrap().to_owned();
    let iid = v2["value"]["instanceId"].as_str().unwrap().to_owned();

    // Wait briefly then inspect screen over bridge to verify SSH_CONNECTION was stripped from daemon.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_clean = false;
    let mut seq = 3u32;
    while Instant::now() < deadline {
        seq += 1;
        let id = format!("s{seq}");
        let scr_req = json!({
            "v": PROTOCOL_VERSION,
            "id": id,
            "type": "remote-screen",
            "sessionId": sid,
            "instanceId": iid,
            "lines": 10,
            "join": true
        });
        writeln!(stdin, "{scr_req}").unwrap();
        stdin.flush().unwrap();
        let resp = read_reply(&mut reader, &id);
        let scr: RemoteScreen = serde_json::from_value(resp["value"].clone()).unwrap();
        if scr.text.contains("SSH=clean") {
            saw_clean = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_clean);

    // Shutdown detached daemon cleanly so no stray process remains after test.
    writeln!(
        stdin,
        r#"{{"v":{PROTOCOL_VERSION},"id":"bye","type":"shutdown"}}"#
    )
    .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn config_and_shell_rc_plan_install_uninstall_roundtrip() {
    let temp = tempfile::tempdir().unwrap();
    let claude_dir = temp.path().join("claude");
    let backup_dir = temp.path().join("backups");
    let home = temp.path().join("home");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::create_dir_all(&backup_dir).unwrap();
    fs::create_dir_all(&home).unwrap();

    // Kimi snippet.
    let snip = Command::new(bin())
        .args([
            "config",
            "snippet",
            "--provider",
            "kimi",
            "--command",
            "/opt/tarmac/tarmac hook kimi",
        ])
        .output()
        .unwrap();
    assert_eq!(snip.status.code(), Some(0));
    let snip_text = String::from_utf8(snip.stdout).unwrap();
    assert!(snip_text.contains(" # tarmac-app"));

    // Claude settings.json plan -> install -> plan uninstall -> uninstall.
    let settings = claude_dir.join("settings.json");
    fs::write(
        &settings,
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user-hook"}]}]}}"#,
    )
    .unwrap();

    let plan_out = Command::new(bin())
        .args([
            "config",
            "plan",
            "--provider",
            "claude",
            "--dir",
            claude_dir.to_str().unwrap(),
            "--command",
            "/opt/tarmac/tarmac hook claude",
        ])
        .output()
        .unwrap();
    assert_eq!(plan_out.status.code(), Some(0));
    let plan_file = temp.path().join("install-plan.json");
    fs::write(&plan_file, &plan_out.stdout).unwrap();

    let inst = Command::new(bin())
        .args([
            "config",
            "install",
            "--plan",
            plan_file.to_str().unwrap(),
            "--backup-dir",
            backup_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(inst.status.code(), Some(0));
    let inst_json: Value = serde_json::from_slice(&inst.stdout).unwrap();
    assert_eq!(inst_json["changed"], true);
    let installed_text = fs::read_to_string(&settings).unwrap();
    assert!(installed_text.contains(" # tarmac-app"));
    assert!(installed_text.contains("user-hook"));

    let uplan_out = Command::new(bin())
        .args([
            "config",
            "plan",
            "--provider",
            "claude",
            "--dir",
            claude_dir.to_str().unwrap(),
            "--operation",
            "uninstall",
        ])
        .output()
        .unwrap();
    assert_eq!(uplan_out.status.code(), Some(0));
    let uplan_file = temp.path().join("uninstall-plan.json");
    fs::write(&uplan_file, &uplan_out.stdout).unwrap();

    let uninst = Command::new(bin())
        .args([
            "config",
            "uninstall",
            "--plan",
            uplan_file.to_str().unwrap(),
            "--backup-dir",
            backup_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(uninst.status.code(), Some(0));
    let after_text = fs::read_to_string(&settings).unwrap();
    assert!(!after_text.contains(" # tarmac-app"));
    assert!(after_text.contains("user-hook"));

    // shell-rc plan -> install -> uninstall with isolated HOME.
    let bashrc = home.join(".bashrc");
    let orig_rc = "export FOO=1\n[[ -z \"$TMUX\" ]] && exec tmux\n";
    fs::write(&bashrc, orig_rc).unwrap();
    let rc_plan_out = Command::new(bin())
        .args(["shell-rc", "plan", "--shell", "/bin/bash"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(rc_plan_out.status.code(), Some(0));
    let rc_plan_file = temp.path().join("rc-install.json");
    fs::write(&rc_plan_file, &rc_plan_out.stdout).unwrap();

    let rc_inst = Command::new(bin())
        .args([
            "shell-rc",
            "install",
            "--plan",
            rc_plan_file.to_str().unwrap(),
            "--backup-dir",
            backup_dir.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(rc_inst.status.code(), Some(0));
    assert!(
        fs::read_to_string(&bashrc)
            .unwrap()
            .contains("TARMAC_SESSION_ID")
    );

    let rc_uplan_out = Command::new(bin())
        .args([
            "shell-rc",
            "plan",
            "--operation",
            "uninstall",
            "--shell",
            "/bin/bash",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(rc_uplan_out.status.code(), Some(0));
    let rc_uplan_file = temp.path().join("rc-uninstall.json");
    fs::write(&rc_uplan_file, &rc_uplan_out.stdout).unwrap();

    let rc_uninst = Command::new(bin())
        .args([
            "shell-rc",
            "uninstall",
            "--plan",
            rc_uplan_file.to_str().unwrap(),
            "--backup-dir",
            backup_dir.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(rc_uninst.status.code(), Some(0));
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), orig_rc);
}
