use serde_json::{Value, json};

use super::*;
use crate::hook::InvalidPayload;

fn process(command: &str, argv: Option<&[&str]>, executable: Option<&str>) -> ProcessEntry {
    ProcessEntry {
        pid: 8,
        ppid: 1,
        pgid: 8,
        tpgid: 8,
        state: 'S',
        command: command.into(),
        argv: argv.map(|argv| argv.iter().map(|arg| (*arg).to_owned()).collect()),
        executable: executable.map(str::to_owned),
        started_at: None,
    }
}

fn kimi(entry: &ProcessEntry) -> bool {
    Kimi.identify(entry).is_some()
}

fn payload(value: Value) -> Result<Payload, InvalidPayload> {
    Kimi.hook_payload(value.to_string().as_bytes(), false)
}

// v3 process.test.ts: "Kimi native, Node and legacy Python entry points and native agy are
// recognized precisely" (the agy half belongs to the agy adapter).
#[test]
fn native_node_and_legacy_python_entry_points_are_recognized_precisely() {
    for command in ["/opt/bin/kimi", "kimi-cli", "kimi-code"] {
        assert!(kimi(&process(command, None, None)), "{command}");
    }
    let main = "/opt/node_modules/@moonshot-ai/kimi-code/dist/main.mjs";
    assert!(kimi(&process("node", Some(&["node", main]), None)));
    assert!(kimi(&process(
        "MainThread",
        Some(&["/opt/bin/node", main]),
        None
    )));
    assert!(
        !kimi(&process(
            "node.exe",
            Some(&[
                "node",
                "C:\\npm\\node_modules\\@moonshot-ai\\kimi-code\\dist\\main.mjs"
            ]),
            None
        )),
        "a Windows image name is a lower-case stem, never `node.exe`"
    );
    assert!(kimi(&process(
        "node",
        Some(&[
            "node",
            "C:\\npm\\node_modules\\@moonshot-ai\\kimi-code\\dist\\main.mjs"
        ]),
        None
    )));
    for argv in [
        &["python3", "/venv/bin/kimi"][..],
        &["python3", "-u", "-m", "kimi_cli"],
        &["python3", "-m", "kimi_cli.__main__"],
        &["python3", "/venv/lib/kimi_cli/__main__.py"],
    ] {
        assert!(kimi(&process("python3.12", Some(argv), None)), "{argv:?}");
    }
    for argv in [
        &["python3", "-c", "/venv/bin/kimi"][..],
        &["python3", "other.py", "/venv/bin/kimi"],
        &["python3", "-m", "unrelated", "kimi_cli"],
    ] {
        assert!(!kimi(&process("python3", Some(argv), None)), "{argv:?}");
    }
    assert!(!kimi(&process(
        "node",
        Some(&["node", "other.js", main]),
        None
    )));
    assert!(!kimi(&process("MainThread", Some(&["bash", main]), None)));
    assert!(!kimi(&process("node", Some(&["node", "-e", main]), None)));
    assert!(!kimi(&process("python3", None, None)));
    assert!(!kimi(&process("sh", Some(&["sh", "-c", "kimi"]), None)));
}

// v3 process.test.ts: "Kimi truncated native process titles require the actual executable
// identity" (the foreground half is tarmac-sys
// `truncated_native_kimi_title_owns_the_foreground_by_its_executable`).
#[test]
fn truncated_native_titles_require_the_actual_executable() {
    let native = process(
        "kimi-cod",
        Some(&["kimi-cod"]),
        Some("/home/user/.kimi-code/bin/kimi"),
    );
    assert!(kimi(&native));
    assert!(!kimi(&process(
        "kimi-cod",
        Some(&["kimi-cod"]),
        Some("/usr/bin/node")
    )));
    assert!(!kimi(&process("kimi-cod", Some(&["kimi-cod"]), None)));
    assert!(
        !kimi(&process(
            "kimi-cod",
            None,
            Some("C:\\Users\\user\\.kimi-code\\bin\\KIMI.EXE")
        )),
        "executable names are matched exactly apart from the .exe suffix"
    );
    assert!(kimi(&process(
        "kimi-cod",
        None,
        Some("C:\\Users\\user\\.kimi-code\\bin\\kimi.EXE")
    )));
}

// v3 process.test.ts: "Codex profile recognition …" (`kimi -p a prompt` has no profile) and
// "Kimi and Antigravity remain the foreground owner …" (the identity half; ownership is tarmac-sys
// `kimi_and_antigravity_remain_the_owner_while_their_tools_launch_another_agent`).
#[test]
fn kimi_has_no_profile_and_the_registry_finds_it() {
    let entry = process("kimi", Some(&["kimi", "-p", "a prompt"]), None);
    assert_eq!(
        crate::identify(&entry),
        Some(Identity {
            provider: Provider::Kimi,
            profile: None
        })
    );
    assert_eq!(crate::agent(Provider::Kimi).provider(), Provider::Kimi);
    assert!(Kimi.reports_permission());
    assert!(!Kimi.forwards_status_line());
    assert!(!Kimi.approval_on_screen(&["Allow?"]));
    assert_eq!(Kimi.resume_command("s", None), None);
    assert!(Kimi.hooks().is_some());
}

// v3 hook.test.ts: "Kimi hook ancestry uses the executable when its process title is truncated"
// and the ancestor half of "Kimi hooks never print JSON into model context and recognize native
// ancestors" (stdout silence is the CLI's, 转 app CLI; the codex half belongs to the codex adapter).
#[test]
fn hook_ancestry_uses_names_and_the_executable() {
    for command in ["kimi", "kimi-cli", "kimi-code", "/opt/bin/Kimi-Code"] {
        assert!(
            Kimi.is_hook_ancestor(&process(command, None, None)),
            "{command}"
        );
    }
    assert!(Kimi.is_hook_ancestor(&process(
        "kimi-cod",
        None,
        Some("/home/user/.kimi-code/bin/kimi")
    )));
    assert!(!Kimi.is_hook_ancestor(&process("kimi-cod", None, Some("/usr/bin/node"))));
    assert!(!Kimi.is_hook_ancestor(&process("sh", None, None)));
    assert!(!Kimi.is_hook_ancestor(&process("codex", None, None)));
}

// v3 hook.test.ts: "Kimi 2.6 native content parts, numeric turns and tool_call_id are normalized
// on the wire" (delivery over the socket is 转 core/CLI).
#[test]
fn content_parts_numeric_turns_and_tool_call_ids_are_normalized() {
    let prompt = payload(json!({
        "session_id": "s", "hook_event_name": "UserPromptSubmit",
        "prompt": [{"type": "text", "text": "hello\n世界"}, {"type": "image", "data": "not-history"}]
    }))
    .unwrap();
    assert_eq!(prompt["prompt"], "hello\n世界 [附件]");
    let turn = payload(json!({
        "session_id": "s", "hook_event_name": "TurnStarted", "turn_id": 3, "origin_kind": "user"
    }))
    .unwrap();
    assert_eq!(turn["turn_id"], "3");
    let float_turn = payload(json!({
        "session_id": "s", "hook_event_name": "TurnStarted", "turn_id": 4.0
    }))
    .unwrap();
    assert_eq!(float_turn["turn_id"], "4");
    let tool = payload(json!({
        "session_id": "s", "hook_event_name": "PreToolUse", "tool_call_id": "call-1",
        "tool_name": "Shell"
    }))
    .unwrap();
    assert_eq!(tool["tool_use_id"], "call-1");
    let same = payload(json!({
        "session_id": "s", "hook_event_name": "PreToolUse", "tool_call_id": "call-1",
        "tool_use_id": "call-1"
    }))
    .unwrap();
    assert_eq!(same["tool_use_id"], "call-1");
}

// v3 hook.test.ts: "Kimi normalization rejects malformed text, invalid turns and conflicting tool
// identities" (the claude/codex identity halves belong to those adapters) and "hook payload
// validates shape and preserves unknown events for daemon diagnostics".
#[test]
fn malformed_parts_invalid_turns_and_conflicting_tool_ids_are_rejected() {
    let base = json!({
        "session_id": "agent-session", "hook_event_name": "UserPromptSubmit",
        "prompt": "a plain prompt"
    });
    let with = |extra: Value| {
        let mut value = base.clone();
        for (key, item) in extra.as_object().unwrap() {
            value[key] = item.clone();
        }
        payload(value)
    };
    for extra in [
        json!({"prompt": [{"type": "text", "text": 42}]}),
        json!({"prompt": [null]}),
        json!({"prompt": [{"text": "no type"}]}),
        json!({"prompt": [[]]}),
        json!({"turn_id": -1}),
        json!({"turn_id": 1.5}),
        json!({"turn_id": 9_007_199_254_740_992u64}),
        json!({"tool_call_id": "a", "tool_use_id": "b"}),
        json!({"tool_call_id": "a", "tool_use_id": null}),
    ] {
        assert_eq!(with(extra.clone()), Err(InvalidPayload), "{extra}");
    }
    let plain = payload(base.clone()).unwrap();
    assert_eq!(plain["prompt"], "a plain prompt");
    assert_eq!(
        with(json!({"tool_call_id": ""}))
            .unwrap()
            .get("tool_use_id"),
        None
    );
    assert_eq!(
        with(json!({"turn_id": "7"})).unwrap()["turn_id"],
        "7",
        "a string turn stays as sent"
    );
    let future = with(json!({"hook_event_name": "FutureEvent"})).unwrap();
    assert_eq!(future["hook_event_name"], "FutureEvent");
    for bad in [
        &b"[]"[..],
        b"{}",
        b"null",
        b"{",
        br#"{"session_id":"a","hook_event_name":1}"#,
    ] {
        assert_eq!(Kimi.hook_payload(bad, false), Err(InvalidPayload));
    }
}

// v3 inspect.ts Kimi branch (inspect.test.ts has no Kimi case).
#[test]
fn toml_hooks_are_not_inspected() {
    let dir = crate::test_support::temp_dir();
    let env = AgentEnv::new(dir.path(), dir.path());
    let inspection = KimiHooks.inspect(&env, &[]);
    assert!(!inspection.configured);
    assert_eq!(
        inspection.source.as_deref(),
        Some("Kimi TOML hooks require runtime verification; configuration is not inspected")
    );
    assert_eq!(inspection.error, None);
}

#[test]
fn the_data_directory_follows_kimi_code_home_relative_to_the_agent_cwd() {
    let env = AgentEnv::new("/home/me", "/work/project");
    assert_eq!(kimi_home(&env), Path::new("/home/me/.kimi-code"));
    assert_eq!(
        kimi_home(&env.clone().with_var("KIMI_CODE_HOME", "")),
        Path::new("/home/me/.kimi-code")
    );
    assert_eq!(
        kimi_home(&env.clone().with_var("KIMI_CODE_HOME", "../kimi/./data")),
        Path::new("/work/kimi/data")
    );
    assert_eq!(
        kimi_home(&env.clone().with_var("KIMI_CODE_HOME", "/srv/kimi")),
        Path::new("/srv/kimi")
    );
    assert_eq!(
        KimiHooks.directory(&env.clone().with_var("KIMI_CODE_HOME", "/srv/kimi")),
        Path::new("/srv/kimi")
    );
    let ctx = UsageContext {
        env: &env,
        pid: 1,
        agent_run_id: "1",
        agent_session_id: None,
        record: None,
    };
    assert_eq!(
        Kimi.account_key(&ctx, None).as_deref(),
        Some("/home/me/.kimi-code")
    );
}
