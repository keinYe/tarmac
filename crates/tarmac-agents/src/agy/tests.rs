use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tarmac_proto::{Provider, RateLimits, RateWindow};
use tarmac_sys::process::{ProcessEntry, select_foreground_terminal};

use super::hooks::AGY_EVENTS;
use super::quota::{iso_time, parse_time};
use super::transcript::transcript_for;
use super::*;
use crate::config::{Action, ConfigError, Inspection, MARKER, Operation, Plan};
use crate::test_support::temp_dir;
use crate::{AgentEnv, Classifier, UsageContext, hook::InvalidPayload};

const COMMAND: &str = "tarmac hook agy";
const MARKED: &str = "tarmac hook agy # tarmac-app";
const TRANSCRIPT: &str = include_str!("fixtures/transcript_full.jsonl");
const STATUS_LINE: &str = include_str!("fixtures/statusline.json");
const PRE_INVOCATION: &str = include_str!("fixtures/pre_invocation.json");
const PRE_TOOL_USE: &str = include_str!("fixtures/pre_tool_use.json");

fn process(pid: u32, ppid: u32, pgid: i32, tpgid: i32, command: &str) -> ProcessEntry {
    ProcessEntry {
        pid,
        ppid,
        pgid,
        tpgid,
        state: 'S',
        command: command.into(),
        argv: None,
        executable: None,
        started_at: None,
    }
}

fn named(command: &str, argv: &[&str]) -> ProcessEntry {
    let mut entry = process(1, 0, 1, 1, command);
    if !argv.is_empty() {
        entry.argv = Some(argv.iter().map(|arg| arg.to_string()).collect());
    }
    entry
}

fn object(value: Value) -> Payload {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn read_json(file: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
}

fn write_json(file: &Path, value: &Value) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, value.to_string()).unwrap();
}

fn plan(directory: &Path, operation: Operation) -> Result<Plan, ConfigError> {
    let command = (operation == Operation::Install).then_some(COMMAND);
    AgyHooks.plan(directory, operation, command)
}

fn install_and_apply(directory: &Path, backups: &Path) {
    let plan = plan(directory, Operation::Install).unwrap();
    AgyHooks.apply(&plan, backups).unwrap();
}

fn count(plan: &Plan, action: Action) -> usize {
    plan.changes
        .iter()
        .filter(|change| change.action == action)
        .count()
}

// --- Recognition (v3 process.test.ts, hook.test.ts) ---

#[test]
fn native_agy_is_recognized_precisely() {
    for command in ["/opt/bin/agy", "agy"] {
        assert_eq!(
            Agy.identify(&named(command, &[])),
            Some(Identity {
                provider: Provider::Agy,
                profile: None
            }),
            "{command}"
        );
    }
    for entry in [
        named("sh", &["sh", "-c", "agy"]),
        named("agy-cli", &[]),
        named("/opt/bin/agyx", &[]),
        named("node", &["node", "/opt/agy"]),
    ] {
        assert_eq!(Agy.identify(&entry), None, "{entry:?}");
    }
}

#[test]
fn antigravity_remains_the_foreground_owner_while_its_tools_launch_another_agent() {
    let processes = [
        process(10, 1, 10, 20, "zsh"),
        process(20, 10, 20, 20, "agy"),
        process(30, 20, 20, 20, "bash"),
        process(40, 30, 20, 20, "codex"),
    ];
    let owner = select_foreground_terminal(10, &processes, &Classifier);
    assert_eq!(owner, Some(20));
    let owner = processes.iter().find(|entry| Some(entry.pid) == owner);
    assert_eq!(
        crate::identify(owner.unwrap()).map(|who| who.provider),
        Some(Provider::Agy)
    );
}

#[test]
fn hook_ancestors_are_native_agy_names_only() {
    for command in [
        "agy",
        "/usr/local/bin/agy",
        "agy-cli",
        "AGY",
        "C:\\bin\\agy",
    ] {
        assert!(Agy.is_hook_ancestor(&named(command, &[])), "{command}");
    }
    for command in ["sh", "zsh", "node", "agy-foo", "claude", "codex"] {
        assert!(!Agy.is_hook_ancestor(&named(command, &[])), "{command}");
    }
}

// --- Hook payloads (v3 hook.test.ts) ---

#[test]
fn protojson_camel_case_payload_and_tool_call_are_normalized_and_step_idx_is_not_a_turn() {
    assert_eq!(
        hook::plain_payload(PRE_INVOCATION.as_bytes(), false),
        Err(InvalidPayload),
        "without the agy rules camelCase identity is not enough"
    );
    let first = Agy.hook_payload(PRE_INVOCATION.as_bytes(), false).unwrap();
    assert_eq!(first["session_id"], "agy-conv-1");
    assert_eq!(first["hook_event_name"], "PreInvocation");
    assert_eq!(first["prompt"], "fix bug in agy");
    assert_eq!(
        first["transcript_path"],
        "/brain/agy-conv-1/.system_generated/logs/transcript_full.jsonl"
    );
    let second = Agy.hook_payload(PRE_TOOL_USE.as_bytes(), false).unwrap();
    assert_eq!(second.get("turn_id"), None);
    assert_eq!(second["tool_use_id"], "call-99");
    assert_eq!(second["tool_name"], "run_command");
}

#[test]
fn status_line_snapshots_are_delivered_even_with_an_empty_session_id() {
    let input = json!({
        "session_id": "",
        "conversation_id": "",
        "model": {"id": "Gemini 4 Neon (High)"},
        "quota": {"gemini-5h": {"remaining_fraction": 0.8, "reset_time": "2026-11-24T17:00:00Z"}},
    })
    .to_string();
    let payload = Agy.hook_payload(input.as_bytes(), true).unwrap();
    assert_eq!(payload["hook_event_name"], "StatusLine");
    assert_eq!(payload["session_id"], "");
    assert_eq!(
        Agy.hook_payload(br#"{"conversation_id":"c"}"#, true)
            .unwrap()["session_id"],
        "c"
    );
    assert_eq!(
        Agy.hook_payload(br#"{"model":{}}"#, true),
        Err(InvalidPayload),
        "a statusLine still needs a session_id string"
    );
}

#[test]
fn identity_fallbacks_follow_the_v3_precedence() {
    // A present (truthy) snake_case field wins over the camelCase one.
    let payload = Agy
        .hook_payload(
            br#"{"hook_event_name":"Stop","hookEventName":"PreInvocation","session_id":"s","conversationId":"c"}"#,
            false,
        )
        .unwrap();
    assert_eq!(payload["hook_event_name"], "Stop");
    assert_eq!(payload["session_id"], "s");
    // An empty one is replaced by conversationId; conversation_id fills only a missing one.
    let payload = Agy
        .hook_payload(
            br#"{"hookEventName":"Stop","session_id":"","conversationId":"c"}"#,
            false,
        )
        .unwrap();
    assert_eq!(payload["session_id"], "c");
    let payload = Agy
        .hook_payload(
            br#"{"hookEventName":"Stop","conversation_id":"snake"}"#,
            false,
        )
        .unwrap();
    assert_eq!(payload["session_id"], "snake");
    for bad in [
        &br#"{"hookEventName":"Stop","session_id":"","conversation_id":"c"}"#[..],
        br#"{"hookEventName":"Stop","session_id":null,"conversation_id":"c"}"#,
        br#"{"hookEventName":"Stop","conversationId":""}"#,
        br#"{"hookEventName":1,"conversationId":"c"}"#,
        br#"{"conversationId":"c"}"#,
        b"[]",
        b"{",
        b"null",
    ] {
        assert_eq!(
            Agy.hook_payload(bad, false),
            Err(InvalidPayload),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn normalization_keeps_existing_common_fields_and_ignores_malformed_tool_calls() {
    let payload = Agy
        .hook_payload(
            br#"{"hookEventName":"PreInvocation","conversationId":"c","prompt":"kept","lastUserInput":"x","transcript_path":"/kept","transcriptPath":"/x","toolCall":{"id":"","name":5}}"#,
            false,
        )
        .unwrap();
    assert_eq!(payload["prompt"], "kept");
    assert_eq!(payload["transcript_path"], "/kept");
    assert_eq!(payload.get("tool_use_id"), None);
    assert_eq!(payload.get("tool_name"), None);
    let payload = Agy
        .hook_payload(
            br#"{"hookEventName":"PostToolUse","conversationId":"c","prompt":"","lastUserInput":"typed","tool_use_id":"old","toolCall":["id"]}"#,
            false,
        )
        .unwrap();
    assert_eq!(payload["prompt"], "typed", "an empty prompt is replaced");
    assert_eq!(payload["tool_use_id"], "old");
    let payload = Agy
        .hook_payload(
            br#"{"hookEventName":"PostToolUse","conversationId":"c","tool_use_id":"old","toolCall":{"id":"new"}}"#,
            false,
        )
        .unwrap();
    assert_eq!(payload["tool_use_id"], "new", "toolCall.id wins");
}

// --- Agent capabilities ---

#[test]
fn capabilities_forward_status_line_and_never_report_permission() {
    assert_eq!(Agy.provider(), Provider::Agy);
    assert!(Agy.forwards_status_line());
    assert!(!Agy.reports_permission());
    assert!(Agy.hooks().is_some());
    assert!(!Agy.approval_on_screen(&["Allow this command? (y/n)"]));
    assert_eq!(Agy.resume_command("agy-conv-1", None), None);
    assert!(!Agy.unwraps_to(&named("agy", &[]), &named("node", &[])));
}

// --- Hook installation (v3 agy-config.test.ts, desktop hooks.test.ts) ---

#[test]
fn plan_is_read_only_and_install_preserves_other_user_hooks() {
    let dir = temp_dir();
    let backups = dir.path().join("backups");
    let target = dir.path().join("hooks.json");
    let original = json!({
        "lint-checker": {
            "PostToolUse": [
                {"matcher": "run_command", "hooks": [{"type": "command", "command": "./lint.sh"}]}
            ]
        }
    });
    write_json(&target, &original);

    let install = plan(dir.path(), Operation::Install).unwrap();
    assert_eq!(read_json(&target), original);
    assert_eq!(install.provider, Provider::Agy);
    assert_eq!(install.target, target);
    assert_eq!(install.changes.len(), AGY_EVENTS.len());
    assert!(
        install
            .changes
            .iter()
            .all(|change| change.action == Action::Add)
    );
    assert!(!install.requires_agent_trust);

    let applied = AgyHooks.apply(&install, &backups).unwrap();
    assert!(applied.changed);
    let backup = applied.backup.expect("existing file is backed up");
    assert_eq!(read_json(&backup), original);
    let installed = read_json(&target);
    assert_eq!(installed["lint-checker"], original["lint-checker"]);
    assert_eq!(installed["tarmac"]["PreInvocation"][0]["command"], MARKED);
    assert_eq!(
        installed["tarmac"]["PostToolUse"][0],
        json!({"matcher": "*", "hooks": [{"type": "command", "command": MARKED, "timeout": 1}]})
    );
    assert_eq!(installed["tarmac"].get("PreToolUse"), None);
    assert_eq!(
        installed["tarmac"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        AGY_EVENTS
    );

    // Re-planning finds the current hooks: removes match adds.
    let replan = plan(dir.path(), Operation::Install).unwrap();
    assert_eq!(count(&replan, Action::Remove), AGY_EVENTS.len());
    assert_eq!(count(&replan, Action::Add), AGY_EVENTS.len());

    let uninstall = plan(dir.path(), Operation::Uninstall).unwrap();
    assert_eq!(uninstall.changes.len(), AGY_EVENTS.len());
    assert!(
        uninstall
            .changes
            .iter()
            .all(|change| change.action == Action::Remove)
    );
    AgyHooks.apply(&uninstall, &backups).unwrap();
    assert_eq!(read_json(&target), original);
}

#[test]
fn install_and_uninstall_leave_unmarked_content_including_a_user_tarmac_name_untouched() {
    let dir = temp_dir();
    let backups = dir.path().join("backups");
    let target = dir.path().join("hooks.json");
    let original = json!({
        "empty": {},
        "empty-event": {"Stop": []},
        "empty-group": {"PreToolUse": [{"matcher": "*", "hooks": []}]},
        "tarmac": {"Stop": [{"type": "command", "command": "./notify.sh"}]},
    });
    write_json(&target, &original);
    install_and_apply(dir.path(), &backups);
    let installed = read_json(&target);
    assert_eq!(installed["empty"], original["empty"]);
    assert_eq!(installed["empty-event"], original["empty-event"]);
    assert_eq!(installed["empty-group"], original["empty-group"]);
    let stop: Vec<&Value> = installed["tarmac"]["Stop"]
        .as_array()
        .unwrap()
        .iter()
        .map(|handler| &handler["command"])
        .collect();
    assert_eq!(stop, [&json!("./notify.sh"), &json!(MARKED)]);
    assert_eq!(
        installed["tarmac"]["PostToolUse"][0]["hooks"][0]["command"],
        MARKED
    );
    assert_eq!(installed["tarmac"].get("PreToolUse"), None);

    let uninstall = plan(dir.path(), Operation::Uninstall).unwrap();
    AgyHooks.apply(&uninstall, &backups).unwrap();
    assert_eq!(read_json(&target), original);
    let text = fs::read_to_string(&target).unwrap();
    let keys: Vec<String> = serde_json::from_str::<Payload>(&text)
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, ["empty", "empty-event", "empty-group", "tarmac"]);
}

#[test]
fn reinstall_removes_legacy_marked_pre_tool_use_while_preserving_user_pre_tool_use() {
    let dir = temp_dir();
    let backups = dir.path().join("backups");
    let target = dir.path().join("hooks.json");
    let original = json!({
        "tarmac": {
            "PreToolUse": [
                {"matcher": "*", "hooks": [{"type": "command", "command": MARKED, "timeout": 1}]}
            ]
        },
        "safety-gate": {
            "PreToolUse": [
                {"matcher": "run_command", "hooks": [{"type": "command", "command": "./check.sh"}]}
            ]
        }
    });
    write_json(&target, &original);
    let install = plan(dir.path(), Operation::Install).unwrap();
    let pre_tool = |action| {
        install
            .changes
            .iter()
            .filter(|change| change.action == action && change.event == "PreToolUse")
            .count()
    };
    assert_eq!(pre_tool(Action::Remove), 1);
    assert_eq!(pre_tool(Action::Add), 0);
    AgyHooks.apply(&install, &backups).unwrap();
    let installed = read_json(&target);
    assert_eq!(installed["tarmac"].get("PreToolUse"), None);
    assert_eq!(installed["safety-gate"], original["safety-gate"]);
    // The emptied `tarmac` name was dropped and written again after the user's names.
    let keys: Vec<&String> = installed.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["safety-gate", "tarmac"]);
}

#[test]
fn plan_refuses_stale_configuration_hash_or_invalid_commands() {
    let dir = temp_dir();
    for bad in ["", "  ", "cmd\nnewline", "cmd\0null", "cmd\rreturn"] {
        assert!(
            matches!(
                AgyHooks.plan(dir.path(), Operation::Install, Some(bad)),
                Err(ConfigError::CommandRequired)
            ),
            "{bad:?}"
        );
    }
    assert!(matches!(
        AgyHooks.plan(dir.path(), Operation::Install, None),
        Err(ConfigError::CommandRequired)
    ));
    let install = plan(dir.path(), Operation::Install).unwrap();
    fs::write(&install.target, r#"{"tampered": true}"#).unwrap();
    assert!(matches!(
        AgyHooks.apply(&install, &dir.path().join("backups")),
        Err(ConfigError::Changed)
    ));
    assert_eq!(
        fs::read_to_string(&install.target).unwrap(),
        r#"{"tampered": true}"#
    );
}

#[test]
fn missing_file_installs_five_events_without_backup_and_then_reads_as_current() {
    let home = temp_dir();
    let env = AgentEnv::new(home.path(), home.path());
    let directory = AgyHooks.directory(&env);
    assert_eq!(directory, home.path().join(".gemini/config"));
    let target = directory.join("hooks.json");
    let install = plan(&directory, Operation::Install).unwrap();
    assert_eq!(install.target, target);
    assert_eq!(install.before_hash, None);
    assert_eq!(count(&install, Action::Add), 5);
    assert_eq!(count(&install, Action::Remove), 0);
    let applied = AgyHooks
        .apply(&install, &home.path().join("backups"))
        .unwrap();
    assert!(applied.changed);
    assert_eq!(applied.backup, None);
    assert!(fs::read_to_string(&target).unwrap().ends_with("}\n"));
    // Current: an install plan only re-adds exactly what it removes.
    let replan = plan(&directory, Operation::Install).unwrap();
    let mut removes: Vec<(String, String)> = Vec::new();
    let mut adds: Vec<(String, String)> = Vec::new();
    for change in &replan.changes {
        let pair = (change.event.clone(), change.command.clone());
        match change.action {
            Action::Remove => removes.push(pair),
            Action::Add => adds.push(pair),
        }
    }
    removes.sort();
    adds.sort();
    assert_eq!(removes.len(), 5);
    assert_eq!(removes, adds);
}

#[test]
fn apply_rejects_foreign_plans_and_unchanged_plans_write_nothing() {
    let dir = temp_dir();
    let backups = dir.path().join("backups");
    assert!(matches!(
        AgyHooks.plan(Path::new("relative"), Operation::Install, Some(COMMAND)),
        Err(ConfigError::RelativeDirectory)
    ));
    let install = plan(dir.path(), Operation::Install).unwrap();
    let mut foreign = install.clone();
    foreign.provider = Provider::Claude;
    assert!(matches!(
        AgyHooks.apply(&foreign, &backups),
        Err(ConfigError::InvalidPlan)
    ));
    let mut retargeted = install.clone();
    retargeted.target = dir.path().join("other.json");
    assert!(matches!(
        AgyHooks.apply(&retargeted, &backups),
        Err(ConfigError::InvalidPlan)
    ));
    let mut edited = install.clone();
    edited.changes.pop();
    assert!(matches!(
        AgyHooks.apply(&edited, &backups),
        Err(ConfigError::PlanMismatch)
    ));
    let uninstall = plan(dir.path(), Operation::Uninstall).unwrap();
    assert!(uninstall.changes.is_empty());
    let applied = AgyHooks.apply(&uninstall, &backups).unwrap();
    assert!(!applied.changed);
    assert!(
        !install.target.exists(),
        "nothing to remove creates no file"
    );
}

#[test]
fn invalid_configuration_shapes_are_refused_without_writing() {
    let dir = temp_dir();
    let target = dir.path().join("hooks.json");
    for (text, message) in [
        ("[]", "configuration must be a JSON object"),
        ("{", "configuration must be a JSON object"),
        (
            r#"{"tarmac": []}"#,
            r#"hook name "tarmac" must be an object"#,
        ),
        (
            r#"{"tarmac": {"Stop": {}}}"#,
            "tarmac.Stop must be an array",
        ),
        (
            r#"{"tarmac": {"Stop": null}}"#,
            "tarmac.Stop must be an array",
        ),
    ] {
        fs::write(&target, text).unwrap();
        match AgyHooks.plan(dir.path(), Operation::Install, Some(COMMAND)) {
            Err(ConfigError::Invalid(error)) => assert_eq!(error, message, "{text}"),
            other => panic!("{text}: {other:?}"),
        }
        assert_eq!(fs::read_to_string(&target).unwrap(), text);
    }
    // Shapes Antigravity does not define are skipped, not rewritten, on uninstall.
    let odd = json!({"x": 1, "y": {"Stop": "text", "PostToolUse": [1, {"hooks": "no"}]}});
    write_json(&target, &odd);
    assert!(
        plan(dir.path(), Operation::Uninstall)
            .unwrap()
            .changes
            .is_empty()
    );
    fs::remove_file(&target).unwrap();
    fs::create_dir(&target).unwrap();
    assert!(matches!(
        plan(dir.path(), Operation::Install),
        Err(ConfigError::NotRegularFile)
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_configuration_is_not_followed() {
    let dir = temp_dir();
    let real = dir.path().join("real.json");
    fs::write(&real, "{}").unwrap();
    std::os::unix::fs::symlink(&real, dir.path().join("hooks.json")).unwrap();
    assert!(matches!(
        plan(dir.path(), Operation::Install),
        Err(ConfigError::NotRegularFile)
    ));
}

#[test]
fn marked_handlers_are_removed_from_every_hook_name_and_event_shape() {
    let dir = temp_dir();
    let backups = dir.path().join("backups");
    let target = dir.path().join("hooks.json");
    let other = format!("/old/cli hook agy{MARKER}");
    write_json(
        &target,
        &json!({
            "mine": {
                "Stop": [{"type": "command", "command": "./a.sh"}, {"command": other}],
                "PostToolUse": [
                    {"matcher": "*", "hooks": [{"type": "command", "command": other}, {"type": "command", "command": "./b.sh"}]},
                    {"matcher": "x", "hooks": [{"type": "command", "command": other}]}
                ]
            },
            "only-marked": {"SessionStart": [{"type": "command", "command": other}]}
        }),
    );
    let uninstall = plan(dir.path(), Operation::Uninstall).unwrap();
    assert_eq!(uninstall.changes.len(), 4);
    assert!(
        uninstall
            .changes
            .iter()
            .all(|change| change.command == other)
    );
    AgyHooks.apply(&uninstall, &backups).unwrap();
    assert_eq!(
        read_json(&target),
        json!({
            "mine": {
                "Stop": [{"type": "command", "command": "./a.sh"}],
                "PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "./b.sh"}]}]
            }
        })
    );
}

// --- Hook inspection (v3 inspect.ts agy branch) ---

fn inspect_env() -> (tempfile::TempDir, AgentEnv, PathBuf, PathBuf) {
    let dir = temp_dir();
    let home = dir.path().join("home");
    let cwd = dir.path().join("project");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    let user = home.join(".gemini/config/hooks.json");
    let workspace = cwd.join(".agents/hooks.json");
    (dir, AgentEnv::new(home, cwd), user, workspace)
}

fn owned_hooks() -> Value {
    json!({"tarmac": {"Stop": [{"type": "command", "command": MARKED, "timeout": 1}]}})
}

#[test]
fn inspection_reports_both_sources_and_finds_a_marked_handler_in_either() {
    let (_dir, env, user, workspace) = inspect_env();
    let source = format!(
        "user/workspace JSON hooks only; plugin and sidecar layers are not inspected; checked: {}, {}",
        user.display(),
        workspace.display()
    );
    let missing = AgyHooks.inspect(&env, &[]);
    assert_eq!(
        missing,
        Inspection {
            configured: false,
            source: Some(source.clone()),
            error: None
        }
    );

    write_json(&user, &owned_hooks());
    let before = fs::read(&user).unwrap();
    assert!(AgyHooks.inspect(&env, &[]).configured);
    assert_eq!(fs::read(&user).unwrap(), before, "inspection never writes");

    fs::remove_file(&user).unwrap();
    write_json(
        &workspace,
        &json!({"gate": {"PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": MARKED}]}]}}),
    );
    let found = AgyHooks.inspect(&env, &[]);
    assert!(found.configured);
    assert_eq!(found.source, Some(source));
}

#[test]
fn inspection_ignores_disabled_unmarked_and_non_command_handlers() {
    let (_dir, env, user, _) = inspect_env();
    for value in [
        json!({"tarmac": {"enabled": false, "Stop": [{"type": "command", "command": MARKED}]}}),
        json!({"tarmac": {"Stop": [{"type": "command", "command": MARKED, "disabled": true}]}}),
        json!({"tarmac": {"Stop": [{"type": "command", "command": MARKED, "enabled": false}]}}),
        json!({"tarmac": {"Stop": [{"type": "script", "command": MARKED}]}}),
        json!({"tarmac": {"Stop": [{"type": "command", "command": "./notify.sh"}]}}),
        json!({"tarmac": {"Stop": [{"type": "command", "command": "a # tarmac-app b"}]}}),
        json!({"tarmac": {"PostToolUse": [{"hooks": [{"type": "command", "command": MARKED, "disabled": true}]}]}}),
        json!({"tarmac": {"enabled": [{"type": "command", "command": MARKED}]}}),
        json!({"tarmac": "text", "x": [{"type": "command", "command": MARKED}]}),
    ] {
        write_json(&user, &value);
        let result = AgyHooks.inspect(&env, &[]);
        assert!(!result.configured, "{value}");
        assert_eq!(result.error, None, "{value}");
    }
}

#[test]
fn malformed_or_oversized_settings_fail_visibly_without_echoing_contents() {
    let (_dir, env, user, _) = inspect_env();
    let label = user.display().to_string();
    for (text, error) in [
        (
            r#"{"token":"confidential","#.to_owned(),
            format!("Invalid JSON in {label}"),
        ),
        (
            "[]".to_owned(),
            format!("Settings must be a JSON object: {label}"),
        ),
        (
            " ".repeat(2 * 1024 * 1024 + 1),
            format!("Settings exceed 2 MiB: {label}"),
        ),
    ] {
        fs::create_dir_all(user.parent().unwrap()).unwrap();
        fs::write(&user, &text).unwrap();
        let result = AgyHooks.inspect(&env, &[]);
        assert!(!result.configured);
        assert_eq!(result.error.as_deref(), Some(error.as_str()));
        assert!(!format!("{result:?}").contains("confidential"));
    }
    fs::remove_file(&user).unwrap();
    fs::create_dir(&user).unwrap();
    assert_eq!(
        AgyHooks.inspect(&env, &[]).error,
        Some(format!("Not a regular settings file: {label}"))
    );
    let relative = AgentEnv::new("home", "/project");
    let result = AgyHooks.inspect(&relative, &[]);
    assert_eq!(
        result.error.as_deref(),
        Some("homeDir and cwd must be absolute")
    );
    assert!(result.source.unwrap().ends_with("checked: none"));
}

#[cfg(unix)]
#[test]
fn unreadable_settings_report_an_error_rather_than_missing_hooks() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, env, user, _) = inspect_env();
    write_json(&user, &owned_hooks());
    fs::set_permissions(&user, fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads the file regardless of its mode.
    if fs::read(&user).is_err() {
        let result = AgyHooks.inspect(&env, &[]);
        assert!(!result.configured);
        assert!(result.error.unwrap().ends_with("(EACCES)"));
    }
    fs::set_permissions(&user, fs::Permissions::from_mode(0o600)).unwrap();
}

// --- Quota and account (v3 agy-usage.test.ts) ---

const OBSERVED: &str = "2026-11-24T13:37:00.000Z";
const OBSERVED_MS: u64 = 1_795_527_420_000;

fn window(minutes: u32, period: Option<&str>, used: f64, resets_at: i64) -> RateWindow {
    RateWindow {
        window_minutes: minutes,
        period: period.map(str::to_owned),
        used_percent: used,
        resets_at,
    }
}

#[test]
fn snapshot_limits_pick_the_pool_of_the_active_model_and_compute_used_percent() {
    let snapshot = object(serde_json::from_str(STATUS_LINE).unwrap());
    assert_eq!(
        Agy.status_line_limits(&snapshot, OBSERVED_MS),
        Some(RateLimits {
            observed_at: OBSERVED.into(),
            source: None,
            windows: vec![
                window(300, None, 16.0, 1_795_539_584),
                window(10080, None, 4.0, 1_796_126_384),
            ],
        })
    );
    let mut third_party = snapshot.clone();
    third_party.insert("model".into(), json!({"display_name": "Claude Sonnet"}));
    assert_eq!(
        Agy.status_line_limits(&third_party, OBSERVED_MS),
        Some(RateLimits {
            observed_at: OBSERVED.into(),
            source: None,
            windows: vec![
                window(300, Some("3P 5h"), 0.0, 1_795_545_423),
                window(10080, Some("3P 7d"), 25.0, 1_796_132_223),
            ],
        })
    );
}

#[test]
fn snapshot_limits_fall_back_to_reset_in_seconds_and_ignore_disabled_or_invalid_buckets() {
    let observed_ms = 1_795_525_200_000; // 2026-11-24T13:00:00.000Z
    let payload = object(json!({
        "quota": {
            "gemini-5h": {"remaining_fraction": 0.5, "reset_in_seconds": 3600},
            "gemini-weekly": {"remaining_fraction": 0.2, "reset_time": "2026-12-01T00:00:00Z", "disabled": true},
            "bad-fraction": {"remaining_fraction": 1.5, "reset_in_seconds": 60},
            "no-reset": {"remaining_fraction": 0.5},
        }
    }));
    assert_eq!(
        Agy.status_line_limits(&payload, observed_ms),
        Some(RateLimits {
            observed_at: "2026-11-24T13:00:00.000Z".into(),
            source: None,
            windows: vec![window(300, None, 50.0, 1_795_525_200 + 3600)],
        })
    );
    assert_eq!(
        Agy.status_line_limits(&object(json!({"quota": {}})), observed_ms),
        None
    );
    // v3 rejected an unparseable observation time; a millisecond clock can only be out of range.
    let bucket = object(
        json!({"quota": {"gemini-5h": {"remaining_fraction": 0.5, "reset_in_seconds": 60}}}),
    );
    assert_eq!(Agy.status_line_limits(&bucket, u64::MAX), None);
    assert_eq!(Agy.status_line_limits(&bucket, 300_000_000_000_000), None);
}

#[test]
fn snapshot_limits_fall_back_to_the_other_pool_then_to_every_bucket() {
    let reset = json!({"remaining_fraction": 0.5, "reset_in_seconds": 60});
    let resets_at = 1_795_527_420 + 60;
    let gemini_only = object(json!({
        "model": {"id": "claude-sonnet"},
        "quota": {"gemini-weekly": reset, "gemini-daily": reset},
    }));
    assert_eq!(
        Agy.status_line_limits(&gemini_only, OBSERVED_MS)
            .unwrap()
            .windows,
        [
            window(10080, None, 50.0, resets_at),
            window(0, Some("gemini-daily"), 50.0, resets_at),
        ]
    );
    let other = object(json!({
        "quota": {"pro_5h": reset, "weekly": reset, "monthly": reset, "3p-custom": reset},
    }));
    assert_eq!(
        Agy.status_line_limits(&other, OBSERVED_MS).unwrap().windows,
        [window(0, Some("3p-custom"), 50.0, resets_at)],
        "the 3p pool is the fallback for a Gemini model"
    );
    let unknown = object(json!({"quota": {"pro_5h": reset, "weekly": reset, "monthly": reset}}));
    assert_eq!(
        Agy.status_line_limits(&unknown, OBSERVED_MS)
            .unwrap()
            .windows,
        [
            window(300, Some("pro_5h"), 50.0, resets_at),
            window(10080, None, 50.0, resets_at),
            window(0, Some("monthly"), 50.0, resets_at),
        ]
    );
    for bad in [
        json!({"quota": "full"}),
        json!({"quota": {"gemini-5h": {"remaining_fraction": "0.5", "reset_in_seconds": 60}}}),
        json!({"quota": {"gemini-5h": {"remaining_fraction": -0.1, "reset_in_seconds": 60}}}),
        json!({"quota": {"gemini-5h": {"remaining_fraction": 0.5, "reset_in_seconds": -5}}}),
        json!({"quota": {"gemini-5h": {"remaining_fraction": 0.5, "reset_time": "soon"}}}),
        json!({"quota": {"gemini-5h": [0.5]}}),
        json!({"quota": {"": reset}}),
        json!({}),
    ] {
        assert_eq!(
            Agy.status_line_limits(&object(bad.clone()), OBSERVED_MS),
            None,
            "{bad}"
        );
    }
}

#[test]
fn account_is_the_normalized_email_shared_by_status_line_snapshots() {
    let home = temp_dir();
    let env = AgentEnv::new(home.path(), home.path());
    let ctx = UsageContext {
        env: &env,
        pid: 42,
        agent_run_id: "42",
        agent_session_id: Some("agy-conv-1"),
        record: None,
    };
    let snapshot = object(serde_json::from_str(STATUS_LINE).unwrap());
    assert_eq!(
        Agy.account_key(&ctx, Some(&snapshot)),
        Some("jane@example.com".into())
    );
    for payload in [json!({}), json!({"email": "  "}), json!({"email": 7})] {
        assert_eq!(
            Agy.account_key(&ctx, Some(&object(payload))),
            Some("default".into())
        );
    }
    assert_eq!(Agy.account_key(&ctx, None), None);
}

#[test]
fn time_parsing_and_formatting_match_javascript_dates() {
    assert_eq!(parse_time("2026-11-24T16:59:44Z"), Some(1_795_539_584_000));
    assert_eq!(
        parse_time("2026-11-24T16:59:44.5Z"),
        Some(1_795_539_584_500)
    );
    assert_eq!(
        parse_time("2026-11-25T00:59:44.123456+08:00"),
        Some(1_795_539_584_123)
    );
    assert_eq!(parse_time("1970-01-01T00:00:00-00:30"), Some(1_800_000));
    assert_eq!(parse_time("2024-02-29T00:00:00Z"), Some(1_709_164_800_000));
    for bad in [
        "",
        "2026-11-24",
        "2026-11-24T16:59:44",
        "2026-11-24 16:59:44Z",
        "2026-13-01T00:00:00Z",
        "2025-02-29T00:00:00Z",
        "2026-11-24T24:00:00Z",
        "2026-11-24T16:59:44.Z",
        "2026-11-24T16:59:44+0800",
        "2026-11-24T16:59:44Zx",
        "２026-11-24T16:59:44Z",
    ] {
        assert_eq!(parse_time(bad), None, "{bad}");
    }
    assert_eq!(iso_time(0).as_deref(), Some("1970-01-01T00:00:00.000Z"));
    assert_eq!(iso_time(OBSERVED_MS).as_deref(), Some(OBSERVED));
    assert_eq!(
        iso_time(1_709_164_800_001).as_deref(),
        Some("2024-02-29T00:00:00.001Z")
    );
    assert_eq!(
        iso_time(253_402_300_799_999).as_deref(),
        Some("9999-12-31T23:59:59.999Z")
    );
    assert_eq!(iso_time(253_402_300_800_000), None);
}

// --- Usage (v3 usage.test.ts, agy-usage.test.ts) ---

fn brain_file(home: &Path, session: &str) -> PathBuf {
    home.join(".gemini/antigravity-cli/brain")
        .join(session)
        .join(".system_generated/logs/transcript_full.jsonl")
}

fn reader(
    env: &AgentEnv,
    session: Option<&str>,
    record: Option<&Path>,
) -> Option<Box<dyn crate::usage::UsageReader>> {
    Agy.usage_reader(&UsageContext {
        env,
        pid: 42,
        agent_run_id: "42",
        agent_session_id: session,
        record,
    })
}

fn step(index: Value, input: u64, cache: u64, output: u64) -> String {
    let row = json!({
        "step_index": index, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
        "model": "gemini-3.8-flash-medium",
        "input_tokens": input, "cache_read_tokens": cache, "output_tokens": output,
    });
    format!("{row}\n")
}

fn append(file: &Path, text: &str) {
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(file)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

#[test]
fn planner_steps_are_summed_once_with_cache_reads_in_input_on_the_exact_conversation_path() {
    let dir = temp_dir();
    let file = dir
        .path()
        .join("s/.system_generated/logs/transcript_full.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, TRANSCRIPT).unwrap();
    let env = AgentEnv::new(dir.path(), dir.path());
    let mut usage = reader(&env, Some("s"), Some(&file)).expect("exact conversation path");
    assert_eq!(
        usage.poll().unwrap(),
        Some(tarmac_proto::TokenUsage {
            provider: Provider::Agy,
            agent_session_id: "s".into(),
            agent_run_id: "42".into(),
            input_tokens: 27693,
            output_tokens: 940,
            cache_read_tokens: 11338,
            cache_write_tokens: 0,
            total_tokens: 28633,
            scope: None,
            rate_limits: None,
            context: Some(tarmac_proto::ContextUsage {
                used_tokens: 14304,
                limit_tokens: None,
                used_percent: None,
            }),
        })
    );
    append(&file, &step(json!(4), 2966, 11338, 351));
    assert_eq!(usage.poll().unwrap().unwrap().total_tokens, 28633);

    assert!(reader(&env, Some("other"), Some(&file)).is_none());
    let wrong_name = dir.path().join("s/.system_generated/logs/transcript.jsonl");
    assert!(reader(&env, Some("s"), Some(&wrong_name)).is_none());
    let wrong_dir = dir.path().join("s/logs/transcript_full.jsonl");
    assert!(reader(&env, Some("s"), Some(&wrong_dir)).is_none());
    assert!(reader(&env, None, Some(&file)).is_none());
    assert!(reader(&env, Some(""), Some(&file)).is_none());

    append(&file, &step(json!("x"), 1, 0, 1));
    match usage.poll() {
        Err(crate::usage::UsageError::Invalid(error)) => assert!(error.contains("步骤序号")),
        other => panic!("{other:?}"),
    }
    assert!(usage.poll().is_err(), "a failed reader stays failed");
    fs::write(&file, step(json!(1), 10, 5, 2)).unwrap();
    assert_eq!(
        usage.poll().unwrap().unwrap().total_tokens,
        17,
        "a rewritten file starts over"
    );
}

#[test]
fn transcripts_without_planner_usage_report_nothing_and_zero_is_valid() {
    let dir = temp_dir();
    let file = brain_file(dir.path(), "s");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        &file,
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT"}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE"}"#,
            "\n",
            r#"{"step_index":2,"source":"USER_EXPLICIT","type":"PLANNER_RESPONSE","input_tokens":5}"#,
            "\n",
            "[1]\n\n"
        ),
    )
    .unwrap();
    let env = AgentEnv::new(dir.path(), dir.path());
    let mut usage = reader(&env, Some("s"), None).expect("exact brain transcript");
    assert_eq!(usage.poll().unwrap(), None);
    append(
        &file,
        r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","output_tokens":0,"input_tokens":null}"#,
    );
    assert_eq!(usage.poll().unwrap(), None, "an incomplete line waits");
    append(&file, "\n");
    let zero = usage.poll().unwrap().unwrap();
    assert_eq!((zero.input_tokens, zero.total_tokens), (0, 0));
}

#[test]
fn invalid_counts_and_malformed_rows_never_become_totals() {
    for row in [
        step(json!(1), 0, 0, 0).replace("\"output_tokens\":0", "\"output_tokens\":-1"),
        step(json!(1), 0, 0, 0).replace("\"input_tokens\":0", "\"input_tokens\":1.5"),
        step(json!(1), 9_007_199_254_740_991, 1, 0),
        step(json!(-1), 1, 0, 1),
        step(json!(1.5), 1, 0, 1),
        step(json!(null), 1, 0, 1),
        "{broken}\n".to_owned(),
    ] {
        let dir = temp_dir();
        let file = brain_file(dir.path(), "s");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, &row).unwrap();
        let env = AgentEnv::new(dir.path(), dir.path());
        let mut usage = reader(&env, Some("s"), None).unwrap();
        assert!(usage.poll().is_err(), "{row}");
    }
}

#[test]
fn transcript_lookup_requires_the_exact_brain_file_of_the_conversation() {
    let home = temp_dir();
    let file = brain_file(home.path(), "conv-1");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "").unwrap();
    assert_eq!(transcript_for("conv-1", home.path()), Some(file.clone()));
    assert_eq!(transcript_for("conv-2", home.path()), None);
    for bad in ["", ".", "..", "../conv-1", "a/b", "a\\b", "a\0b"] {
        assert_eq!(transcript_for(bad, home.path()), None, "{bad:?}");
    }
    fs::create_dir_all(brain_file(home.path(), "dir-1")).unwrap();
    assert_eq!(transcript_for("dir-1", home.path()), None);
    let env = AgentEnv::new(home.path(), home.path());
    assert!(reader(&env, Some("conv-1"), None).is_some());
    assert!(reader(&env, Some("conv-2"), None).is_none());
    assert!(reader(&env, None, None).is_none());
}

#[test]
fn agy_status_line_and_transcript_split_model_effort_and_context() {
    use tarmac_proto::{ContextUsage, ReasoningEffort};

    let status: Payload = serde_json::from_str(include_str!("fixtures/statusline.json")).unwrap();
    let meta = Agy.status_line_meta(&status).unwrap();
    assert_eq!(meta.model.as_deref(), Some("Gemini 4 Neon"));
    assert_eq!(meta.reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(meta.context, None);

    let dir = temp_dir();
    let file = brain_file(dir.path(), "s");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, TRANSCRIPT).unwrap();
    let env = AgentEnv::new(dir.path(), dir.path());
    let mut usage = reader(&env, Some("s"), Some(&file)).unwrap();
    let polled = usage.poll().unwrap().unwrap();
    assert_eq!(
        polled.context,
        Some(ContextUsage {
            used_tokens: 14304,
            limit_tokens: None,
            used_percent: None,
        })
    );
    let transcript_meta = usage.session_meta();
    assert_eq!(transcript_meta.model.as_deref(), Some("gemini-3.8-flash"));
    assert_eq!(
        transcript_meta.reasoning_effort,
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(transcript_meta.context, polled.context);
}
