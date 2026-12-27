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
        // Stays alive until the shutdown at the end: the screen is read and the directory is
        // used as a project below, and a slow daemon must not find the session gone.
        "args": ["-c", "echo S=${TARMAC_SESSION_ID:-clean} SSH=${SSH_CONNECTION:-clean}; sleep 120"]
    });
    writeln!(stdin, "{create_req}").unwrap();
    stdin.flush().unwrap();
    let v2 = read_reply(&mut reader, "b2");
    assert_eq!(v2["ok"], true);
    let sid = v2["value"]["sessionId"].as_str().unwrap().to_owned();
    let iid = v2["value"]["instanceId"].as_str().unwrap().to_owned();

    // Wait briefly then inspect screen over bridge to verify SSH_CONNECTION was stripped from daemon.
    let deadline = Instant::now() + Duration::from_secs(15);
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
        let scr: RemoteScreen = serde_json::from_value(resp["value"].clone())
            .unwrap_or_else(|error| panic!("remote-screen reply {resp}: {error}"));
        if scr.text.contains("SSH=clean") {
            saw_clean = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_clean);

    // Project file requests (spec section 14) pass through the bridge unchanged: the session's
    // directory is a project; a write, a read back and a listing see the same file.
    let file_req = |id: &str, body: Value| {
        let mut request = body;
        let object = request.as_object_mut().unwrap();
        object.insert("v".to_owned(), json!(PROTOCOL_VERSION));
        object.insert("id".to_owned(), json!(id));
        request
    };
    let requests = [
        ("f1", json!({"type": "fs-project", "root": work_str})),
        (
            "f2",
            json!({"type": "fs-write", "root": work_str, "path": "notes.md", "data": "5L2g5aW9", "baseVersion": null}),
        ),
        (
            "f3",
            json!({"type": "fs-read", "root": work_str, "path": "notes.md", "offset": 0, "length": 1024}),
        ),
        (
            "f4",
            json!({"type": "fs-list", "root": work_str, "path": ""}),
        ),
        (
            "f5",
            json!({"type": "fs-read", "root": work_str, "path": "../escape", "offset": 0, "length": 1}),
        ),
        // Remote specifics (spec 15.4/15.5): the file list, Git outside a work tree, and the
        // permanent delete used where the host has no trash.
        ("f6", json!({"type": "fs-index", "root": work_str})),
        ("f7", json!({"type": "git-status", "root": work_str})),
        (
            "f8",
            json!({"type": "fs-delete", "root": work_str, "path": "notes.md", "mode": "permanent"}),
        ),
        (
            "f9",
            json!({"type": "fs-delete", "root": work_str, "path": "..", "mode": "permanent"}),
        ),
        ("f10", json!({"type": "desktop-register"})),
        (
            "f11",
            json!({"type": "git-log", "root": work_str, "allBranches": true}),
        ),
        (
            "f12",
            json!({"type": "git-show", "root": work_str, "hash": "--all"}),
        ),
    ];
    let mut replies = Vec::new();
    for (id, body) in requests {
        writeln!(stdin, "{}", file_req(id, body)).unwrap();
        stdin.flush().unwrap();
        replies.push(read_reply(&mut reader, id));
    }
    assert_eq!(replies[0]["ok"], true, "{}", replies[0]);
    assert_eq!(replies[0]["value"]["readOnly"], false);
    assert_eq!(replies[1]["ok"], true, "{}", replies[1]);
    assert_eq!(replies[2]["value"]["data"], "5L2g5aW9", "{}", replies[2]);
    // f3 read the written bytes back through the daemon ("你好"); f8 deletes the file later.
    let names: Vec<&str> = replies[3]["value"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(names.contains(&"notes.md"), "{}", replies[3]);
    assert_eq!(replies[4]["ok"], false);
    assert_eq!(replies[4]["error"], "bad-path");
    assert!(replies[4]["message"].as_str().is_some());
    let indexed = replies[5]["value"]["paths"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(indexed.contains(&json!("notes.md")), "{}", replies[5]);
    assert_eq!(replies[6]["value"]["available"], false, "{}", replies[6]);
    assert_eq!(replies[7]["ok"], true, "{}", replies[7]);
    assert!(!work_dir.join("notes.md").exists(), "deleted permanently");
    assert_eq!(replies[8]["ok"], false, "{}", replies[8]);
    assert!(work_dir.exists(), "the project root is never deleted");
    assert_eq!(replies[9]["ok"], true, "{}", replies[9]);
    assert_eq!(replies[9]["value"]["gitHistoryVersion"], 1);
    assert_eq!(replies[10]["ok"], true, "{}", replies[10]);
    assert_eq!(replies[10]["value"]["available"], false);
    assert_eq!(replies[11]["ok"], false, "{}", replies[11]);
    assert_eq!(replies[11]["error"], "bad-path");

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
fn bridge_exits_when_the_daemon_goes_away_while_its_input_stays_open() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let data_str = data_dir.to_string_lossy().into_owned();
    let mut child = Command::new(bin())
        .args(["bridge", "--data-dir", &data_str])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Held open to the end, as `ssh` does while the App keeps its side of the connection.
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut header = String::new();
    reader.read_line(&mut header).unwrap();
    assert!(header.contains("tarmacBridge"), "{header}");

    writeln!(
        stdin,
        r#"{{"v":{PROTOCOL_VERSION},"id":"bye","type":"shutdown"}}"#
    )
    .unwrap();
    stdin.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(stdin);
    let status = status.expect("bridge still runs after its daemon exited");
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
