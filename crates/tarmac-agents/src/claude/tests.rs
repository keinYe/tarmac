use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};
use tarmac_proto::{HOOK_BYTES, Provider, RateLimitSource, RateLimits, RateWindow};
use tarmac_sys::process::{ProcessEntry, ProcessTable};

use super::record::{
    TranscriptReader, bucket, cached_limits, format_time, parse_time, quota_cache, snapshot_limits,
};
use super::*;
use crate::config::{ConfigError, Inspection, MARKER, Operation};
use crate::test_support::temp_dir;
use crate::usage::{UsageError, UsageReader};
use crate::{AgentEnv, UsageContext, hook};

const FIRST: &str = "00000000-0000-4000-8000-000000000001";
const SECOND: &str = "00000000-0000-4000-8000-000000000002";
const COMMAND: &str = "'/opt/tarmac/tarmac' hook claude";

// ---------------------------------------------------------------------------------------------
// Recognition

fn process(command: &str, argv: Option<&[&str]>) -> ProcessEntry {
    ProcessEntry {
        pid: 20,
        ppid: 10,
        pgid: 20,
        tpgid: 20,
        state: 'S',
        command: command.into(),
        argv: argv.map(|argv| argv.iter().map(|arg| (*arg).to_owned()).collect()),
        executable: None,
        started_at: None,
    }
}

fn is_claude(command: &str, argv: Option<&[&str]>) -> bool {
    Claude.identify(&process(command, argv)).is_some()
}

#[test]
fn native_binary_and_exact_npm_entry_scripts_are_claude_not_arbitrary_arguments() {
    let cli = "/opt/node_modules/@anthropic-ai/claude-code/cli.js";
    assert_eq!(
        Claude.identify(&process("/opt/bin/claude", None)),
        Some(Identity {
            provider: Provider::Claude,
            profile: None
        })
    );
    assert!(is_claude("claude", Some(&["claude", "--resume"])));
    assert!(is_claude("node", Some(&["node", cli])));
    assert!(is_claude(
        "node",
        Some(&[
            "node",
            "--require",
            "/preload.js",
            "--no-warnings",
            cli,
            "-p"
        ])
    ));
    assert!(is_claude("nodejs22", Some(&["nodejs22", "--", cli])));
    assert!(is_claude(
        "node",
        Some(&[
            "node",
            "/opt/node_modules/@anthropic-ai/claude-code/index.js"
        ])
    ));
    assert!(is_claude(
        "node",
        Some(&[
            r"C:\Program Files\nodejs\node.exe",
            r"C:\npm\node_modules\@anthropic-ai\claude-code\cli.js"
        ])
    ));
    assert!(is_claude("MainThread", Some(&["/opt/node", cli])));
    assert!(!is_claude("MainThread", Some(&["/opt/python", cli])));
    for argv in [
        &["node", "-e", "require(\"@anthropic-ai/claude-code\")"][..],
        &["node", "unrelated.js", cli],
        &["node", "--eval=claude"],
        &["node", "--print", cli],
        &["node", "--require", cli],
        &[
            "node",
            "/opt/node_modules/@anthropic-ai/claude-code/cli.jsx",
        ],
        &[
            "node",
            "/opt/node_modules/evil@anthropic-ai/claude-code/cli.js",
        ],
        &["node", "/opt/node_modules/@openai/codex/bin/codex.js"],
        &["node"],
    ] {
        assert!(!is_claude("node", Some(argv)), "{argv:?}");
    }
    assert!(
        !is_claude("node", None),
        "Node without argv is not evidence"
    );
    assert!(!is_claude("bash", Some(&["bash", "-c", "claude"])));
    assert!(!is_claude("/opt/bin/codex", None));
    assert!(!is_claude("Claude", None), "process names match exactly");
    assert!(!is_claude("claude-code", None));
    assert!(!is_claude("python3", Some(&["python3", cli])));
}

#[test]
fn hook_ancestry_matches_only_a_claude_ancestor_not_the_hook_shell_or_siblings() {
    let table = |agent: &str| {
        let entry = |pid, ppid, command: &str| ProcessEntry {
            ppid,
            pid,
            ..process(command, None)
        };
        ProcessTable::new(vec![
            entry(11, 10, "tarmac"),
            entry(10, 8, "sh"),
            entry(8, 2, agent),
            entry(7, 2, "claude"),
            entry(2, 1, "zsh"),
        ])
    };
    let ancestor = |table: &ProcessTable| {
        table
            .ancestors(11)
            .into_iter()
            .find(|entry| Claude.is_hook_ancestor(entry))
            .map(|entry| entry.pid)
    };
    assert_eq!(
        ancestor(&table("/usr/bin/codex")),
        None,
        "a sibling Claude is not the agent"
    );
    assert_eq!(ancestor(&table("claude")), Some(8));
    assert_eq!(ancestor(&table("/usr/local/bin/Claude-CLI")), Some(8));
    for command in ["node", "claude-code", "MainThread"] {
        assert!(
            !Claude.is_hook_ancestor(&process(command, None)),
            "{command}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Hook input and capabilities

#[test]
fn hook_payloads_are_validated_and_passed_on_unchanged_including_unknown_events() {
    let payload = json!({"session_id": "agent-session", "hook_event_name": "UserPromptSubmit",
        "prompt": "never altered", "tool_input": {"command": "ls"}});
    let bytes = serde_json::to_vec(&payload).unwrap();
    assert_eq!(
        Value::Object(Claude.hook_payload(&bytes, false).unwrap()),
        payload
    );
    let future = br#"{"session_id":"s","hook_event_name":"FutureEvent"}"#;
    assert_eq!(
        Claude.hook_payload(future, false).unwrap()["hook_event_name"],
        "FutureEvent"
    );
    for bad in [
        &b"[]"[..],
        b"{}",
        b"null",
        b"{",
        br#"{"session_id":"a","hook_event_name":1}"#,
        br#"{"session_id":"","hook_event_name":"Stop"}"#,
    ] {
        assert_eq!(
            Claude.hook_payload(bad, false),
            Err(hook::InvalidPayload),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
    let big = format!(
        r#"{{"session_id":"s","hook_event_name":"Stop","x":"{}"}}"#,
        "a".repeat(HOOK_BYTES)
    );
    assert_eq!(
        Claude.hook_payload(big.as_bytes(), false),
        Err(hook::InvalidPayload)
    );
    let status = br#"{"session_id":"s","transcript_path":"/session.jsonl","rate_limits":{}}"#;
    let status = Claude.hook_payload(status, true).unwrap();
    assert_eq!(status["hook_event_name"], "StatusLine");
    assert_eq!(status["transcript_path"], "/session.jsonl");
}

#[test]
fn claude_capabilities_match_v3() {
    let agent = crate::agent(Provider::Claude);
    assert_eq!(agent.provider(), Provider::Claude);
    assert!(agent.forwards_status_line());
    assert!(agent.reports_permission());
    assert!(agent.hooks().is_some());
    assert!(!agent.approval_on_screen(&["Do you want to proceed?", "1. Yes"]));
    assert_eq!(
        agent.resume_command(FIRST, None),
        Some(vec![
            "claude".to_owned(),
            "--resume".to_owned(),
            FIRST.to_owned()
        ])
    );
}

// ---------------------------------------------------------------------------------------------
// Installation

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn plan_is_read_only_and_install_then_uninstall_preserves_other_settings_and_hooks() {
    let dir = temp_dir();
    let (config, backups) = (dir.path().join("claude"), dir.path().join("backups"));
    fs::create_dir(&config).unwrap();
    let target = config.join("settings.json");
    let original = json!({"model": "keep", "secret": "never-print", "hooks": {
        "Stop": [{"matcher": "custom", "hooks": [{"type": "command", "command": "keep-original"}]}],
        "FutureEvent": [{"hooks": []}],
    }});
    fs::write(&target, original.to_string()).unwrap();
    let hooks = Claude.hooks().unwrap();
    let plan = hooks
        .plan(&config, Operation::Install, Some(COMMAND))
        .unwrap();
    assert_eq!(read_json(&target), original, "planning writes nothing");
    assert!(
        !serde_json::to_string(&plan)
            .unwrap()
            .contains("never-print")
    );
    assert!(!plan.requires_agent_trust);
    assert_eq!(plan.target, target);
    let marked = format!("{COMMAND}{MARKER}");
    let added: Vec<&str> = plan
        .changes
        .iter()
        .map(|change| change.event.as_str())
        .collect();
    assert_eq!(added, EVENTS);
    assert!(plan.changes.iter().all(|change| change.command == marked));

    assert!(hooks.apply(&plan, &backups).unwrap().changed);
    let installed = read_json(&target);
    assert_eq!(installed["hooks"]["Stop"][0], original["hooks"]["Stop"][0]);
    assert_eq!(
        installed["hooks"]["FutureEvent"],
        original["hooks"]["FutureEvent"]
    );
    for event in EVENTS {
        let groups = installed["hooks"][event].as_array().unwrap();
        assert_eq!(
            groups.last().unwrap(),
            &json!({"hooks": [{"type": "command", "command": marked, "timeout": 1}]})
        );
    }
    let again = hooks
        .plan(&config, Operation::Install, Some(COMMAND))
        .unwrap();
    hooks.apply(&again, &backups).unwrap();
    assert_eq!(
        read_json(&target),
        installed,
        "reinstalling replaces, never duplicates"
    );
    let uninstall = hooks.plan(&config, Operation::Uninstall, None).unwrap();
    hooks.apply(&uninstall, &backups).unwrap();
    assert_eq!(read_json(&target), original);
    let nothing = hooks.plan(&config, Operation::Uninstall, None).unwrap();
    assert!(!hooks.apply(&nothing, &backups).unwrap().changed);
}

#[test]
fn a_stale_or_tampered_plan_refuses_to_overwrite_the_configuration() {
    let dir = temp_dir();
    let config = dir.path().join("claude");
    let backups = dir.path().join("backups");
    let hooks = Claude.hooks().unwrap();
    let plan = hooks
        .plan(&config, Operation::Install, Some(COMMAND))
        .unwrap();
    assert_eq!(plan.before_hash, None);
    fs::create_dir(&config).unwrap();
    fs::write(&plan.target, r#"{"concurrent":true}"#).unwrap();
    assert!(matches!(
        hooks.apply(&plan, &backups),
        Err(ConfigError::Changed)
    ));
    assert_eq!(
        fs::read_to_string(&plan.target).unwrap(),
        r#"{"concurrent":true}"#
    );
    let mut fresh = hooks
        .plan(&config, Operation::Install, Some(COMMAND))
        .unwrap();
    fresh.changes.clear();
    assert!(matches!(
        hooks.apply(&fresh, &backups),
        Err(ConfigError::PlanMismatch)
    ));
}

#[test]
fn an_explicit_absolute_directory_valid_json_shape_and_single_line_command_are_required() {
    let hooks = Claude.hooks().unwrap();
    assert!(matches!(
        hooks.plan(Path::new("."), Operation::Install, Some(COMMAND)),
        Err(ConfigError::RelativeDirectory)
    ));
    let dir = temp_dir();
    for text in ["[]", "{", r#"{"hooks":[]}"#, r#"{"hooks":{"Stop":{}}}"#] {
        fs::write(dir.path().join("settings.json"), text).unwrap();
        assert!(
            hooks
                .plan(dir.path(), Operation::Install, Some(COMMAND))
                .is_err(),
            "{text}"
        );
    }
    for command in ["", "node cli\nsecret", "node\0cli"] {
        assert!(matches!(
            hooks.plan(&dir.path().join("new"), Operation::Install, Some(command)),
            Err(ConfigError::CommandRequired)
        ));
    }
}

#[test]
fn the_directory_is_claude_config_dir_against_the_working_directory_or_home_dot_claude() {
    let hooks = Claude.hooks().unwrap();
    let env = AgentEnv::new("/home/me", "/home/me/project");
    assert_eq!(hooks.directory(&env), PathBuf::from("/home/me/.claude"));
    let empty = env.clone().with_var("CLAUDE_CONFIG_DIR", "");
    assert_eq!(hooks.directory(&empty), PathBuf::from("/home/me/.claude"));
    let absolute = env.clone().with_var("CLAUDE_CONFIG_DIR", "/srv/alt");
    assert_eq!(hooks.directory(&absolute), PathBuf::from("/srv/alt"));
    let relative = env.with_var("CLAUDE_CONFIG_DIR", "./conf/../alt");
    assert_eq!(
        hooks.directory(&relative),
        PathBuf::from("/home/me/project/alt")
    );
}

// ---------------------------------------------------------------------------------------------
// Inspection

struct Fixture {
    dir: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
    env: AgentEnv,
}

impl Fixture {
    fn new() -> Self {
        let dir = temp_dir();
        let (home, cwd) = (dir.path().join("home"), dir.path().join("project"));
        fs::create_dir(&home).unwrap();
        fs::create_dir(&cwd).unwrap();
        let env = AgentEnv::new(&home, &cwd);
        Self {
            dir,
            home,
            cwd,
            env,
        }
    }

    fn user(&self) -> PathBuf {
        self.home.join(".claude/settings.json")
    }

    fn put(&self, file: &Path, value: &Value) -> PathBuf {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, value.to_string()).unwrap();
        file.to_owned()
    }

    fn inspect(&self, args: &[&str]) -> Inspection {
        self.inspect_in(&self.env, args)
    }

    fn inspect_in(&self, env: &AgentEnv, args: &[&str]) -> Inspection {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        Claude.hooks().unwrap().inspect(env, &args)
    }
}

fn owned() -> Value {
    json!({"hooks": {"SessionStart": [{"hooks": [
        {"type": "command", "command": format!("node /app/cli.cjs hook claude{MARKER}")}
    ]}]}})
}

#[test]
fn missing_configuration_reports_false_with_the_exact_json_inspection_scope() {
    let f = Fixture::new();
    let result = f.inspect(&[]);
    assert!(!result.configured);
    assert_eq!(result.error, None);
    let source = result.source.unwrap();
    assert!(source.contains("not inspected"), "{source}");
    assert!(source.contains(&f.user().display().to_string()));
    assert!(source.ends_with(&format!(
        "checked: {}, {}, {}",
        f.user().display(),
        f.cwd.join(".claude/settings.json").display(),
        f.cwd.join(".claude/settings.local.json").display()
    )));
}

#[test]
fn a_claude_user_hook_is_identified_without_changing_any_configuration_bytes() {
    let f = Fixture::new();
    let mut settings = owned();
    settings["token"] = json!("do-not-report");
    let file = f.put(&f.user(), &settings);
    let before = fs::read(&file).unwrap();
    let result = f.inspect(&[]);
    assert!(result.configured);
    assert_eq!(fs::read(&file).unwrap(), before);
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains("do-not-report")
    );
}

#[test]
fn claude_config_dir_overrides_the_default_home_path() {
    let f = Fixture::new();
    let override_dir = f.dir.path().join("claude");
    let file = f.put(&override_dir.join("settings.json"), &owned());
    let env = f
        .env
        .clone()
        .with_var("CLAUDE_CONFIG_DIR", &override_dir.display().to_string());
    let result = f.inspect_in(&env, &[]);
    assert!(result.configured);
    let source = result.source.unwrap();
    assert!(source.contains(&file.display().to_string()));
    assert!(!source.contains(&f.home.join(".claude").display().to_string()));
}

#[test]
fn ordinary_hooks_marker_substrings_and_disabled_or_non_command_handlers_are_not_owned() {
    let f = Fixture::new();
    let marked = format!("node cli.cjs{MARKER}");
    f.put(
        &f.user(),
        &json!({"hooks": {"Stop": [
            {"hooks": [
                {"type": "command", "command": "tarmac-helper --event Stop"},
                {"type": "command", "command": format!("echo{MARKER} is just text")},
                {"type": "prompt", "command": marked},
                {"type": "command", "command": marked, "enabled": false},
                {"type": "command", "command": marked, "disabled": true},
            ]},
            {"disabled": true, "hooks": [{"type": "command", "command": marked}]},
            {"enabled": false, "hooks": [{"type": "command", "command": marked}]},
        ]}}),
    );
    assert!(!f.inspect(&[]).configured);
}

#[test]
fn an_explicit_settings_file_merges_hooks_with_lower_layers_instead_of_erasing_them() {
    let f = Fixture::new();
    f.put(&f.user(), &owned());
    let extra = f.put(
        &f.cwd.join("extra.json"),
        &json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "another-hook"}]}]},
            "model": "anything"}),
    );
    let result = f.inspect(&["--settings", "./extra.json"]);
    assert!(result.configured);
    assert!(
        result
            .source
            .unwrap()
            .contains(&extra.display().to_string())
    );
    f.put(&f.user(), &json!({}));
    f.put(&extra, &owned());
    assert!(f.inspect(&["--settings=./extra.json"]).configured);
}

#[test]
fn inline_claude_json_is_inspected_without_exposing_its_contents() {
    let f = Fixture::new();
    let mut settings = owned();
    settings["token"] = json!("never-include-inline-content");
    let result = f.inspect(&["--settings", &settings.to_string()]);
    assert!(result.configured);
    assert!(result.source.as_deref().unwrap().contains("inline JSON"));
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains("never-include-inline-content")
    );
    let invalid = f.inspect(&["--settings", r#"{"password":"secret","#]);
    assert!(!invalid.configured);
    assert!(invalid.error.as_deref().unwrap().contains("Invalid JSON"));
    assert!(
        !serde_json::to_string(&invalid)
            .unwrap()
            .contains("password")
    );
}

#[test]
fn disable_all_hooks_follows_json_precedence_and_cli_false_restores_lower_hooks() {
    let f = Fixture::new();
    f.put(&f.user(), &owned());
    f.put(
        &f.cwd.join(".claude/settings.json"),
        &json!({"disableAllHooks": true}),
    );
    let disabled = f.inspect(&[]);
    assert!(!disabled.configured);
    assert!(disabled.error.unwrap().contains("disableAllHooks"));
    let local = f.cwd.join(".claude/settings.local.json");
    f.put(&local, &json!({"disableAllHooks": false}));
    assert!(f.inspect(&[]).configured);
    f.put(&local, &json!({"disableAllHooks": true}));
    assert!(
        f.inspect(&["--settings", r#"{"disableAllHooks":false}"#])
            .configured
    );
    assert!(
        !f.inspect(&["--settings", r#"{"disableAllHooks":true}"#])
            .configured
    );
}

#[test]
fn setting_sources_exclude_unselected_user_hooks_but_keep_explicit_settings() {
    let f = Fixture::new();
    f.put(&f.user(), &owned());
    assert!(
        !f.inspect(&["--setting-sources", "project,local"])
            .configured
    );
    let explicit = owned().to_string();
    let only_explicit = f.inspect(&["--setting-sources=", "--settings", &explicit]);
    assert!(only_explicit.configured);
    assert!(
        only_explicit
            .source
            .unwrap()
            .ends_with("checked: --settings (inline JSON)")
    );
    let future = f.inspect(&["--setting-sources", "future"]);
    assert!(!future.configured);
    assert_eq!(
        future.error.as_deref(),
        Some("Unsupported --setting-sources value")
    );
    let missing = f.inspect(&["--settings"]);
    assert!(!missing.configured);
    assert_eq!(
        missing.error.as_deref(),
        Some("Missing value for --settings")
    );
    assert!(!f.inspect(&["--settings", "--bare"]).configured);
    assert!(
        f.inspect(&["--setting-sources", "project", "--setting-sources", "user"])
            .configured,
        "the last selection wins"
    );
}

#[test]
fn safe_and_bare_modes_do_not_claim_custom_hooks_are_available() {
    let f = Fixture::new();
    f.put(&f.user(), &owned());
    for args in [["--safe-mode"], ["--bare"]] {
        let result = f.inspect(&args);
        assert!(!result.configured);
        assert!(result.error.is_some());
    }
    assert_eq!(
        f.inspect(&["--safe-mode"]).error.as_deref(),
        Some("Custom hooks disabled by safe mode")
    );
    assert!(
        f.inspect(&["--bare"])
            .error
            .unwrap()
            .starts_with("Bare mode")
    );
    for (name, value) in [
        ("CLAUDE_CODE_SAFE_MODE", "1"),
        ("CLAUDE_CODE_SIMPLE", "true"),
        ("CLAUDE_CODE_SAFE_MODE", "TRUE"),
    ] {
        let env = f.env.clone().with_var(name, value);
        assert!(!f.inspect_in(&env, &[]).configured, "{name}={value}");
    }
    let off = f.env.clone().with_var("CLAUDE_CODE_SAFE_MODE", "0");
    assert!(f.inspect_in(&off, &[]).configured);
    assert!(f.inspect(&["--", "--safe-mode"]).configured);
}

#[test]
fn malformed_json_hooks_and_gating_keys_fail_visibly_without_echoing_contents() {
    let f = Fixture::new();
    let file = f.user();
    for value in [
        json!([]),
        json!({"hooks": []}),
        json!({"hooks": null}),
        json!({"hooks": {"Stop": {}}}),
        json!({"hooks": {"Stop": [{"hooks": [null]}]}}),
        json!({"hooks": {"Stop": [{"matcher": "x"}]}}),
        json!({"disableAllHooks": "false"}),
        json!({"allowManagedHooksOnly": true}),
    ] {
        f.put(&file, &value);
        let result = f.inspect(&[]);
        assert!(!result.configured, "{value}");
        assert!(result.error.is_some(), "{value}");
    }
    fs::write(&file, r#"{"token":"confidential","#).unwrap();
    let result = f.inspect(&[]);
    assert!(!result.configured);
    assert_eq!(
        result.error,
        Some(format!("Invalid JSON in {}", file.display()))
    );
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains("confidential")
    );
}

#[test]
fn unreadable_oversized_and_missing_explicit_settings_report_errors_not_absence() {
    let f = Fixture::new();
    let file = f.put(&f.user(), &owned());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads anything; the check only means something for an ordinary user.
        if fs::File::open(&file).is_err() {
            let result = f.inspect(&[]);
            assert!(!result.configured);
            assert!(result.error.unwrap().contains("(EACCES)"));
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fs::write(&file, " ".repeat(2 * 1024 * 1024 + 1)).unwrap();
    let result = f.inspect(&[]);
    assert!(!result.configured);
    assert!(result.error.unwrap().contains("2 MiB"));
    fs::remove_file(&file).unwrap();
    let missing = f.inspect(&["--settings", "does-not-exist.json"]);
    assert_eq!(
        missing.error,
        Some(format!(
            "Cannot read {} (ENOENT)",
            f.cwd.join("does-not-exist.json").display()
        ))
    );
    let directory = f.inspect(&["--settings", "."]);
    assert!(
        directory
            .error
            .unwrap()
            .starts_with("Not a regular settings file")
    );
}

#[test]
fn relative_roots_and_several_explicit_settings_need_runtime_verification() {
    let f = Fixture::new();
    let relative = AgentEnv::new("home", &f.cwd);
    let result = f.inspect_in(&relative, &[]);
    assert_eq!(
        result.error.as_deref(),
        Some("homeDir and cwd must be absolute")
    );
    assert!(result.source.unwrap().ends_with("checked: none"));
    let several = f.inspect(&["--settings", "{}", "--settings", "{}"]);
    assert!(several.error.unwrap().starts_with("Multiple --settings"));
}

// ---------------------------------------------------------------------------------------------
// Transcript usage

fn row(id: &str, input: i64, output: i64) -> Value {
    json!({"type": "assistant", "sessionId": "s", "message": {"id": id, "usage": {
        "input_tokens": input, "output_tokens": output,
        "cache_read_input_tokens": 40, "cache_creation_input_tokens": 20,
    }}})
}

fn with(mut value: Value, extra: Value) -> Value {
    for (key, field) in extra.as_object().unwrap() {
        value[key] = field.clone();
    }
    value
}

fn jsonl(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

fn append(file: &Path, bytes: &[u8]) {
    OpenOptions::new()
        .append(true)
        .open(file)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn reader(file: &Path, session: Option<&str>) -> TranscriptReader {
    TranscriptReader::new(file, "42", session, None).unwrap()
}

fn transcript(dir: &Path, data: &str) -> PathBuf {
    let file = dir.join("session.jsonl");
    fs::write(&file, data).unwrap();
    file
}

fn total(reader: &mut TranscriptReader) -> Option<u64> {
    reader.poll().unwrap().map(|usage| usage.total_tokens)
}

#[test]
fn unique_responses_are_summed_streamed_usage_is_replaced_and_sidechains_are_excluded() {
    let dir = temp_dir();
    let data = jsonl(&[
        row("a", 100, 10),
        row("a", 100, 15),
        row("a", 100, 15),
        row("b", 200, 5),
        with(
            row("sub", 999, 999),
            json!({"isSidechain": true, "sessionId": "sub-session"}),
        ),
    ]);
    let file = transcript(dir.path(), &data);
    let mut reader = reader(&file, Some("s"));
    let usage = reader.poll().unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&usage).unwrap(),
        json!({"provider": "claude", "agentRunId": "42", "agentSessionId": "s",
            "inputTokens": 420, "outputTokens": 20, "cacheReadTokens": 80, "cacheWriteTokens": 40,
            "totalTokens": 440, "context": {"usedTokens": 260}})
    );
    assert_eq!(
        total(&mut reader),
        Some(440),
        "unchanged reads do not add again"
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        data,
        "reading never writes"
    );
}

#[test]
fn the_sample_transcript_counts_each_main_response_once_with_its_cache_tokens() {
    let dir = temp_dir();
    let file = transcript(dir.path(), include_str!("fixtures/transcript.jsonl"));
    let usage = reader(&file, None).poll().unwrap().unwrap();
    assert_eq!(usage.agent_session_id, FIRST);
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
            usage.total_tokens
        ),
        (6013, 75, 5000, 1000, 6088)
    );
}

#[test]
fn split_utf8_and_incomplete_json_lines_wait_for_complete_records() {
    let dir = temp_dir();
    let line = jsonl(&[with(row("a", 100, 10), json!({"note": "你好"}))]).into_bytes();
    let cut = line.windows(3).position(|w| w == "你".as_bytes()).unwrap() + 1;
    let file = transcript(dir.path(), "");
    let mut reader = reader(&file, Some("s"));
    append(&file, &line[..cut]);
    assert_eq!(total(&mut reader), None);
    append(&file, &line[cut..]);
    assert_eq!(total(&mut reader), Some(170));
}

#[test]
fn rotation_and_truncation_discard_earlier_totals() {
    let dir = temp_dir();
    let file = transcript(dir.path(), &jsonl(&[row("a", 100, 10), row("b", 100, 10)]));
    let mut reader = reader(&file, Some("s"));
    assert_eq!(total(&mut reader), Some(340));
    fs::write(&file, jsonl(&[row("c", 1, 2)])).unwrap();
    assert_eq!(total(&mut reader), Some(63));
    let replacement = dir.path().join("replacement.jsonl");
    fs::write(&replacement, jsonl(&[row("d", 2, 3)])).unwrap();
    fs::rename(&replacement, &file).unwrap();
    assert_eq!(total(&mut reader), Some(65));
}

#[test]
fn a_different_conversation_is_rejected_even_when_the_file_holds_valid_usage() {
    let dir = temp_dir();
    let file = transcript(
        dir.path(),
        &jsonl(&[with(row("a", 100, 10), json!({"sessionId": "other"}))]),
    );
    let error = reader(&file, Some("s")).poll().unwrap_err();
    assert!(error.to_string().contains("不匹配"), "{error}");
    // Without an expected session the first record names it and later ones must agree.
    fs::write(
        &file,
        jsonl(&[
            row("a", 1, 1),
            with(row("b", 1, 1), json!({"sessionId": "x"})),
        ]),
    )
    .unwrap();
    assert!(reader(&file, None).poll().is_err());
}

#[test]
fn invalid_counters_missing_identity_and_malformed_records_never_become_totals() {
    let dir = temp_dir();
    for data in [
        jsonl(&[row("a", -1, 10)]),
        jsonl(&[
            json!({"type": "assistant", "sessionId": "s", "message": {"id": "a",
            "usage": {"input_tokens": 1.5, "output_tokens": 1}}}),
        ]),
        jsonl(&[row("a", (1 << 53) - 1, 10)]),
        jsonl(&[row("", 1, 10)]),
        jsonl(&[
            json!({"type": "assistant", "sessionId": "s", "message": {"id": "a",
            "usage": {"output_tokens": 1}}}),
        ]),
        jsonl(&[json!({"type": "assistant", "message": {"id": "a",
            "usage": {"input_tokens": 1, "output_tokens": 1}}})]),
        "{broken}\n".to_owned(),
    ] {
        let file = transcript(dir.path(), &data);
        assert!(
            matches!(reader(&file, Some("s")).poll(), Err(UsageError::Invalid(_))),
            "{data}"
        );
    }
    let file = transcript(dir.path(), "{broken}\n");
    let error = reader(&file, Some("s")).poll().unwrap_err();
    assert_eq!(error.to_string(), "会话记录有一行不是合法 JSON");
    let file = transcript(dir.path(), &jsonl(&[row("", 1, 1)]));
    assert_eq!(
        reader(&file, Some("s")).poll().unwrap_err().to_string(),
        "token 记录缺少消息 ID"
    );
}

#[test]
fn a_failed_reader_stays_failed_until_the_transcript_is_replaced() {
    let dir = temp_dir();
    let file = transcript(dir.path(), &jsonl(&[row("a", 100, 10)]));
    let mut reader = reader(&file, Some("s"));
    append(&file, b"{broken}\n");
    assert!(reader.poll().is_err());
    append(&file, jsonl(&[row("b", 100, 10)]).as_bytes());
    assert!(
        reader.poll().is_err(),
        "valid lines after a failure change nothing"
    );
    fs::write(&file, jsonl(&[row("c", 1, 2)])).unwrap();
    assert_eq!(total(&mut reader), Some(63));
}

#[test]
fn unknown_records_and_empty_files_do_not_fabricate_usage_and_zero_is_valid() {
    let dir = temp_dir();
    let file = transcript(dir.path(), "");
    let mut reader = reader(&file, Some("s"));
    assert_eq!(total(&mut reader), None);
    append(
        &file,
        jsonl(&[
            json!({"type": "user", "sessionId": "s"}),
            json!([1, 2]),
            json!({"type": "assistant", "sessionId": "s", "message": {"id": "x"}}),
        ])
        .as_bytes(),
    );
    append(&file, b"\n");
    assert_eq!(total(&mut reader), None);
    append(
        &file,
        jsonl(&[
            json!({"type": "assistant", "sessionId": "s", "message": {"id": "zero",
            "usage": {"input_tokens": 0, "output_tokens": 0}}}),
        ])
        .as_bytes(),
    );
    assert_eq!(total(&mut reader), Some(0));
}

#[test]
fn large_first_loads_yield_without_publishing_a_partial_total() {
    let dir = temp_dir();
    let padding = jsonl(&[json!({"type": "user", "content": "x".repeat(5 * 1024 * 1024)})]);
    let file = transcript(dir.path(), &(padding + &jsonl(&[row("a", 100, 10)])));
    let mut reader = reader(&file, Some("s"));
    assert_eq!(total(&mut reader), None);
    assert_eq!(total(&mut reader), Some(170));
}

// ---------------------------------------------------------------------------------------------
// Live session discovery (`claude agents --json`, always a fake)

#[derive(Default)]
struct FakeAgents {
    output: Mutex<Option<Vec<u8>>>,
    calls: Mutex<Vec<(PathBuf, BTreeMap<String, String>)>>,
}

impl FakeAgents {
    fn set(&self, output: &str) {
        *self.output.lock().unwrap() = Some(output.as_bytes().to_vec());
    }

    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl AgentsCommand for FakeAgents {
    fn agents_json(&self, cwd: &Path, vars: &BTreeMap<String, String>) -> Option<Vec<u8>> {
        self.calls
            .lock()
            .unwrap()
            .push((cwd.to_owned(), vars.clone()));
        self.output.lock().unwrap().clone()
    }
}

struct Live {
    dir: tempfile::TempDir,
    config: PathBuf,
    project: PathBuf,
    env: AgentEnv,
}

impl Live {
    fn new() -> Self {
        let dir = temp_dir();
        let config = dir.path().join(".claude");
        let project = config.join("projects/encoded-project");
        fs::create_dir_all(&project).unwrap();
        let env = AgentEnv::new(dir.path(), dir.path())
            .with_var("CLAUDE_CONFIG_DIR", &config.display().to_string())
            .with_var(
                "XDG_CONFIG_HOME",
                &dir.path().join(".config").display().to_string(),
            );
        Self {
            dir,
            config,
            project,
            env,
        }
    }

    fn ctx<'a>(&'a self, session: Option<&'a str>, record: Option<&'a Path>) -> UsageContext<'a> {
        UsageContext {
            env: &self.env,
            pid: 42,
            agent_run_id: "42",
            agent_session_id: session,
            record,
        }
    }

    fn rows(&self, rows: &[(&str, u32)]) -> String {
        let cwd = self.dir.path().display().to_string();
        Value::Array(
            rows.iter()
                .map(|(session, pid)| {
                    json!({"pid": pid, "sessionId": session, "cwd": cwd, "kind": "interactive"})
                })
                .collect(),
        )
        .to_string()
    }
}

#[test]
fn discovery_finds_the_exact_live_pid_and_follows_clear_and_resume() {
    let live = Live::new();
    let fake = FakeAgents::default();
    let a = live.project.join(format!("{FIRST}.jsonl"));
    let b = live.project.join(format!("{SECOND}.jsonl"));
    fs::write(&a, "").unwrap();
    fs::write(&b, "").unwrap();
    let found = |session: &str, file: &Path| {
        Some(Transcript {
            file: file.to_owned(),
            session_id: session.into(),
        })
    };
    fake.set(&live.rows(&[(FIRST, 42), (SECOND, 99)]));
    assert_eq!(discover(&live.ctx(None, None), &fake), found(FIRST, &a));
    let (cwd, vars) = fake.calls.lock().unwrap()[0].clone();
    assert_eq!(cwd, live.dir.path());
    assert_eq!(
        vars, live.env.vars,
        "the command runs in the session's own environment"
    );
    fake.set(&live.rows(&[(SECOND, 42)]));
    assert_eq!(discover(&live.ctx(None, None), &fake), found(SECOND, &b));
    for rows in [
        live.rows(&[]),
        live.rows(&[(FIRST, 99)]),
        live.rows(&[(FIRST, 42), (SECOND, 42)]),
        live.rows(&[("../outside", 42)]),
        json!([{"pid": 42, "sessionId": FIRST, "cwd": "relative"}]).to_string(),
        json!({"pid": 42, "sessionId": FIRST}).to_string(),
        "{broken}".to_owned(),
    ] {
        fake.set(&rows);
        assert_eq!(discover(&live.ctx(None, None), &fake), None, "{rows}");
    }
    *fake.output.lock().unwrap() = None;
    assert_eq!(
        discover(&live.ctx(None, None), &fake),
        None,
        "a failed command finds nothing"
    );
}

#[test]
fn discovery_prefers_the_working_directory_bucket_and_refuses_ambiguous_buckets() {
    let live = Live::new();
    let fake = FakeAgents::default();
    fake.set(&live.rows(&[(FIRST, 42)]));
    let name = format!("{FIRST}.jsonl");
    let other = live.config.join("projects/other");
    fs::create_dir_all(&other).unwrap();
    fs::write(live.project.join(&name), "").unwrap();
    fs::write(other.join(&name), "").unwrap();
    assert_eq!(
        discover(&live.ctx(None, None), &fake),
        None,
        "two buckets hold the session"
    );
    let own = live
        .config
        .join("projects")
        .join(bucket(&live.dir.path().display().to_string()));
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join(&name), "").unwrap();
    assert_eq!(
        discover(&live.ctx(None, None), &fake).map(|found| found.file),
        Some(own.join(&name))
    );
    assert_eq!(bucket("/home/me/项目 😀.x"), "-home-me-------x");
}

#[test]
fn the_usage_reader_prefers_the_hook_record_and_otherwise_needs_the_named_live_session() {
    let live = Live::new();
    let fake = FakeAgents::default();
    let discovered = live.project.join(format!("{FIRST}.jsonl"));
    fs::write(
        &discovered,
        jsonl(&[with(row("a", 100, 10), json!({"sessionId": FIRST}))]),
    )
    .unwrap();
    let hooked = live.dir.path().join("hooked.jsonl");
    fs::write(
        &hooked,
        jsonl(&[with(row("h", 1, 1), json!({"sessionId": SECOND}))]),
    )
    .unwrap();
    fake.set(&live.rows(&[(FIRST, 42)]));

    let mut reader = Claude
        .usage_reader_with(&live.ctx(Some(SECOND), Some(&hooked)), &fake)
        .unwrap();
    assert_eq!(reader.poll().unwrap().unwrap().total_tokens, 62);
    assert_eq!(fake.calls(), 0, "a hook transcript never runs the command");

    let mut reader = Claude
        .usage_reader_with(&live.ctx(None, None), &fake)
        .unwrap();
    let usage = reader.poll().unwrap().unwrap();
    assert_eq!(
        (usage.agent_session_id.as_str(), usage.total_tokens),
        (FIRST, 170)
    );
    assert!(
        Claude
            .usage_reader_with(&live.ctx(Some(FIRST), None), &fake)
            .is_some()
    );
    assert!(
        Claude
            .usage_reader_with(&live.ctx(Some(SECOND), None), &fake)
            .is_none(),
        "another conversation's live session is never read"
    );
    let relative = Path::new("relative.jsonl");
    assert!(
        Claude
            .usage_reader_with(&live.ctx(None, Some(relative)), &fake)
            .is_none()
    );
}

// ---------------------------------------------------------------------------------------------
// Quota and accounts

fn window(window_minutes: u32, used_percent: f64, resets_at: i64) -> RateWindow {
    RateWindow {
        window_minutes,
        period: None,
        used_percent,
        resets_at,
    }
}

#[test]
fn the_quota_cache_requires_the_exact_session_and_transcript_and_zero_percent_stays_visible() {
    let live = Live::new();
    let cache = quota_cache(&live.env).unwrap();
    assert_eq!(
        cache,
        live.dir.path().join(".config/token-tracker/tt-status.json")
    );
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let file = live.project.join(format!("{FIRST}.jsonl"));
    let data = json!({"session_id": FIRST, "transcript_path": file, "_received_at": "2026-11-15T07:21:00Z",
        "rate_limits": {"five_hour": {"used_percentage": 0, "resets_at": 2000000000},
            "seven_day": {"used_percentage": 15, "resets_at": 2000500000}}});
    fs::write(&cache, data.to_string()).unwrap();
    assert_eq!(
        cached_limits(&cache, FIRST, &file),
        Some(RateLimits {
            observed_at: "2026-11-15T07:21:00.000Z".into(),
            source: None,
            windows: vec![
                window(300, 0.0, 2000000000),
                window(10080, 15.0, 2000500000)
            ],
        })
    );
    assert_eq!(cached_limits(&cache, SECOND, &file), None);
    let other = PathBuf::from(format!("{}.other", file.display()));
    assert_eq!(cached_limits(&cache, FIRST, &other), None);
    for broken in [
        with(data.clone(), json!({"_received_at": "invalid"})),
        with(
            data.clone(),
            json!({"rate_limits": {"five_hour": {"used_percentage": -1, "resets_at": 2000000000}}}),
        ),
        with(data.clone(), json!({"transcript_path": "relative.jsonl"})),
    ] {
        fs::write(&cache, broken.to_string()).unwrap();
        assert_eq!(cached_limits(&cache, FIRST, &file), None, "{broken}");
    }
    fs::write(&cache, "{broken}").unwrap();
    assert_eq!(cached_limits(&cache, FIRST, &file), None);

    // The reader attaches the cache to the totals it reports, and only for its own session.
    fs::write(&cache, data.to_string()).unwrap();
    fs::write(
        &file,
        jsonl(&[with(row("a", 100, 10), json!({"sessionId": FIRST}))]),
    )
    .unwrap();
    let mut reader = Claude
        .usage_reader_with(&live.ctx(Some(FIRST), Some(&file)), &FakeAgents::default())
        .unwrap();
    let limits = reader.poll().unwrap().unwrap().rate_limits.unwrap();
    assert_eq!(limits.windows[0].used_percent, 0.0);
}

#[test]
fn the_quota_cache_sits_under_an_absolute_xdg_config_home_or_home_dot_config() {
    let env = AgentEnv::new("/home/me", "/home/me/project");
    assert_eq!(
        quota_cache(&env),
        Some(PathBuf::from(
            "/home/me/.config/token-tracker/tt-status.json"
        ))
    );
    let relative = env.clone().with_var("XDG_CONFIG_HOME", "config");
    assert_eq!(quota_cache(&relative), None);
}

#[test]
fn status_line_limits_come_from_the_payload_with_the_delivery_time() {
    let payload: Value = serde_json::from_str(include_str!("fixtures/statusline.json")).unwrap();
    let payload = payload.as_object().unwrap().clone();
    let at = parse_time("2026-11-20T08:00:00.250Z").unwrap();
    let limits = Claude.status_line_limits(&payload, at as u64).unwrap();
    assert_eq!(
        limits,
        RateLimits {
            observed_at: "2026-11-20T08:00:00.250Z".into(),
            source: None,
            windows: vec![
                window(300, 12.5, 2000000000),
                window(10080, 40.0, 2000500000)
            ],
        }
    );
    let mut partial = payload.clone();
    partial["rate_limits"]["seven_day"]["resets_at"] = json!(1.5);
    let windows = Claude.status_line_limits(&partial, 0).unwrap().windows;
    assert_eq!(windows, vec![window(300, 12.5, 2000000000)]);
    for (key, value) in [
        ("session_id", json!("")),
        ("session_id", json!(7)),
        ("transcript_path", json!("relative.jsonl")),
        ("rate_limits", json!({})),
        (
            "rate_limits",
            json!({"five_hour": {"used_percentage": 101, "resets_at": 1}}),
        ),
        (
            "rate_limits",
            json!({"five_hour": {"used_percentage": 1, "resets_at": 0}}),
        ),
        (
            "rate_limits",
            json!({"five_hour": {"used_percentage": 1, "resets_at": 8_640_000_000_001_i64}}),
        ),
    ] {
        let mut broken = payload.clone();
        broken[key] = value.clone();
        assert_eq!(
            Claude.status_line_limits(&broken, 0),
            None,
            "{key}: {value}"
        );
    }
    assert_eq!(
        snapshot_limits(&payload, FIRST, Path::new("/home/me/.claude/projects/x/../-home-me-project/00000000-0000-4000-8000-000000000001.jsonl"), Some(0))
            .map(|limits| limits.observed_at),
        Some("1970-01-01T00:00:00.000Z".into()),
        "paths compare after normalization"
    );
}

#[test]
fn the_account_of_a_transcript_is_its_configuration_directory_for_the_main_layout_only() {
    let account = |path: String| account_of(Path::new(&path));
    assert_eq!(
        account(format!("/home/me/.claude/projects/-proj/{FIRST}.jsonl")),
        Some("/home/me/.claude".into())
    );
    assert_eq!(
        account(format!("/alt/config/projects/-proj/{SECOND}.jsonl")),
        Some("/alt/config".into())
    );
    assert_eq!(
        account(format!(
            "/home/me/.claude/projects/-proj/{FIRST}/subagents/agent-1.jsonl"
        )),
        None
    );
    assert_eq!(account(format!("/tmp/{FIRST}.jsonl")), None);
    assert_eq!(
        account("/home/me/.claude/projects/-proj/not-a-session.jsonl".into()),
        None
    );
    assert_eq!(
        account(format!("relative/projects/-proj/{FIRST}.jsonl")),
        None
    );
}

#[test]
fn the_account_key_follows_the_record_then_the_status_line_then_the_live_session() {
    let live = Live::new();
    let fake = FakeAgents::default();
    let record = PathBuf::from(format!("/home/me/.claude/projects/-p/{FIRST}.jsonl"));
    let key = |ctx: &UsageContext<'_>, status: Option<&Payload>| {
        Claude.account_key_with(ctx, status, &fake)
    };
    assert_eq!(
        key(&live.ctx(None, Some(&record)), None),
        Some("/home/me/.claude".into())
    );
    let payload: Value = serde_json::from_str(include_str!("fixtures/statusline.json")).unwrap();
    let payload = payload.as_object().unwrap().clone();
    assert_eq!(
        key(&live.ctx(None, None), Some(&payload)),
        Some("/home/me/.claude".into())
    );
    assert_eq!(fake.calls(), 0);
    assert_eq!(
        key(&live.ctx(None, None), None),
        None,
        "no live session, no account"
    );
    fs::write(live.project.join(format!("{FIRST}.jsonl")), "").unwrap();
    fake.set(&live.rows(&[(FIRST, 42)]));
    assert_eq!(
        key(&live.ctx(None, None), None),
        Some(live.config.display().to_string())
    );
}

#[test]
fn account_quota_keeps_the_newest_snapshot_per_account_drops_its_source_and_marks_sharing() {
    let at = |observed_at: &str, used: f64| RateLimits {
        observed_at: observed_at.into(),
        source: None,
        windows: vec![window(300, used, 2000000000)],
    };
    let mut quota = AccountQuota::default();
    quota.offer("/a", &at("2026-11-20T00:00:10.000Z", 40.0));
    quota.offer("/a", &at("2026-11-20T00:00:05.000Z", 10.0));
    quota.offer(
        "/b",
        &RateLimits {
            source: Some(RateLimitSource::Shared),
            ..at("2026-11-20T00:00:01.000Z", 90.0)
        },
    );
    assert_eq!(
        quota.get("/a").unwrap().windows[0].used_percent,
        40.0,
        "an older snapshot never replaces a newer one"
    );
    assert_eq!(quota.get("/b"), Some(&at("2026-11-20T00:00:01.000Z", 90.0)));
    assert_eq!(quota.get("/c"), None);
    quota.offer("/a", &at("not a time", 1.0));
    assert_eq!(quota.get("/a").unwrap().windows[0].used_percent, 40.0);

    let shared = quota.shared("/a", None).unwrap();
    assert_eq!(shared.source, Some(RateLimitSource::Shared));
    assert_eq!(shared.windows[0].used_percent, 40.0);
    let older = at("2026-11-20T00:00:09.000Z", 5.0);
    assert!(quota.shared("/a", Some(&older)).is_some());
    let same = at("2026-11-20T00:00:10.000Z", 5.0);
    assert_eq!(
        quota.shared("/a", Some(&same)),
        None,
        "only a newer snapshot is shared"
    );
    assert_eq!(quota.shared("/c", None), None);
}

#[test]
fn times_format_and_parse_like_javascript_dates() {
    assert_eq!(format_time(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(format_time(1_763_191_260_123), "2025-11-15T07:21:00.123Z");
    assert_eq!(format_time(-1), "1969-12-31T23:59:59.999Z");
    assert_eq!(format_time(951_782_400_000), "2000-02-29T00:00:00.000Z");
    for (text, expected) in [
        ("2025-11-15T07:21:00Z", Some(1_763_191_260_000)),
        ("2025-11-15T07:21:00.123Z", Some(1_763_191_260_123)),
        ("2025-11-15T07:21:00.1234567Z", Some(1_763_191_260_123)),
        ("2025-11-15T07:21:00.1Z", Some(1_763_191_260_100)),
        ("2025-11-15T07:21Z", Some(1_763_191_260_000)),
        ("2025-11-15T15:21:00+08:00", Some(1_763_191_260_000)),
        ("2025-11-15T06:21:00-01:00", Some(1_763_191_260_000)),
        ("2025-11-15", Some(1_763_164_800_000)),
        ("2000-02-29T00:00:00Z", Some(951_782_400_000)),
        ("2025-11-15T07:21:00", None),
        ("2025-02-29T00:00:00Z", None),
        ("2025-13-01T00:00:00Z", None),
        ("2025-11-15T24:00:00Z", None),
        ("2025-11-15T07:21:00.Z", None),
        ("invalid", None),
        ("", None),
    ] {
        assert_eq!(parse_time(text), expected, "{text}");
    }
    for ms in [0, 1_763_191_260_123, 4_102_444_800_000] {
        assert_eq!(parse_time(&format_time(ms)), Some(ms));
    }
}

#[test]
fn claude_status_line_and_transcript_extract_context_model_and_effort() {
    use tarmac_proto::{ContextUsage, ReasoningEffort};

    let fixture: Payload = serde_json::from_str(include_str!("fixtures/statusline.json")).unwrap();
    let meta = Claude.status_line_meta(&fixture).unwrap();
    assert_eq!(meta.model.as_deref(), Some("Example"));
    assert_eq!(meta.reasoning_effort, None);
    assert_eq!(meta.context, None);

    let full: Payload = serde_json::from_value(json!({
        "session_id": "s1",
        "model": { "id": "claude-opus-4", "display_name": "Claude Opus 4" },
        "reasoning_effort": "high",
        "context_window": {
            "context_window_size": 200_000,
            "used_percentage": 64.0,
            "current_usage": {
                "input_tokens": 80_000,
                "cache_creation_input_tokens": 8_000,
                "cache_read_input_tokens": 40_000
            }
        }
    }))
    .unwrap();
    let meta = Claude.status_line_meta(&full).unwrap();
    assert_eq!(meta.model.as_deref(), Some("Claude Opus 4"));
    assert_eq!(meta.reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(
        meta.context,
        Some(ContextUsage {
            used_tokens: 128_000,
            limit_tokens: Some(200_000),
            used_percent: Some(64.0),
        })
    );

    // Percent-only context_window computes used_tokens from window size; invalid fields yield None.
    let pct_only: Payload = serde_json::from_value(json!({
        "context_window": { "context_window_size": 200_000, "used_percentage": 25.0 }
    }))
    .unwrap();
    assert_eq!(
        Claude.status_line_meta(&pct_only).unwrap().context,
        Some(ContextUsage {
            used_tokens: 50_000,
            limit_tokens: Some(200_000),
            used_percent: Some(25.0),
        })
    );
    let empty: Payload = serde_json::from_value(json!({"session_id": "s1"})).unwrap();
    assert_eq!(Claude.status_line_meta(&empty), None);

    // Sample transcript fixture extracts latest assistant input context (3,010) and optional model.
    let dir = temp_dir();
    let file = transcript(dir.path(), include_str!("fixtures/transcript.jsonl"));
    let mut r = reader(&file, None);
    let usage = r.poll().unwrap().unwrap();
    assert_eq!(
        usage.context,
        Some(ContextUsage {
            used_tokens: 3010,
            limit_tokens: None,
            used_percent: None,
        })
    );
    assert_eq!(r.session_meta().model, None);
    let with_model = transcript(
        dir.path(),
        &jsonl(&[json!({
            "type": "assistant",
            "sessionId": "s",
            "message": {
                "id": "m1",
                "model": "claude-sonnet-4-5",
                "effort": "medium",
                "usage": {"input_tokens": 100, "cache_read_input_tokens": 500, "output_tokens": 20}
            }
        })]),
    );
    let mut r2 = reader(&with_model, Some("s"));
    let u2 = r2.poll().unwrap().unwrap();
    assert_eq!(u2.context.as_ref().map(|c| c.used_tokens), Some(600));
    assert_eq!(
        r2.session_meta().model.as_deref(),
        Some("claude-sonnet-4-5")
    );
    assert_eq!(
        r2.session_meta().reasoning_effort,
        Some(ReasoningEffort::Medium)
    );

    // An API error row (`<synthetic>`, zero usage) keeps the last real model and context.
    let with_error = transcript(
        dir.path(),
        &jsonl(&[
            json!({
                "type": "assistant",
                "sessionId": "s",
                "message": {
                    "id": "m1",
                    "model": "claude-sonnet-4-5",
                    "usage": {"input_tokens": 100, "cache_read_input_tokens": 500, "output_tokens": 20}
                }
            }),
            json!({
                "type": "assistant",
                "sessionId": "s",
                "isApiErrorMessage": true,
                "message": {
                    "id": "m2",
                    "model": "<synthetic>",
                    "usage": {"input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 0}
                }
            }),
        ]),
    );
    let mut r3 = reader(&with_error, Some("s"));
    let u3 = r3.poll().unwrap().unwrap();
    assert_eq!(u3.context.as_ref().map(|c| c.used_tokens), Some(600));
    assert_eq!(
        r3.session_meta().model.as_deref(),
        Some("claude-sonnet-4-5")
    );
}
