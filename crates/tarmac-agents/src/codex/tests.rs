//! Recognition, launcher unwrapping and hook ancestry (v3 `process.test.ts`, `winproc.test.ts`,
//! `hook.test.ts`), hooks plans (`config.test.ts`), inspection (`inspect.test.ts`) and on-screen
//! approval (`codex-rollout.test.ts`), Codex cases only.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tarmac_proto::Provider;
use tarmac_sys::process::{
    AgentClassifier, ProcessEntry, select_foreground_terminal, select_foreground_windows,
};

use super::*;
use crate::config::{Action, ConfigError, MARKER, Operation};
use crate::test_support::temp_dir;

fn entry(pid: u32, ppid: u32, pgid: i32, tpgid: i32, command: &str) -> ProcessEntry {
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

fn with_argv(mut process: ProcessEntry, argv: &[&str]) -> ProcessEntry {
    process.argv = Some(argv.iter().map(|arg| arg.to_string()).collect());
    process
}

fn named(command: &str, argv: &[&str]) -> ProcessEntry {
    let process = entry(1, 0, 0, 0, command);
    if argv.is_empty() {
        process
    } else {
        with_argv(process, argv)
    }
}

fn is_codex(process: &ProcessEntry) -> bool {
    Codex.identify(process).is_some()
}

fn profile_of(command: &str, argv: &[&str]) -> Option<String> {
    Codex.identify(&named(command, argv))?.profile
}

/// Foreground selection with only this adapter registered.
struct OnlyCodex;

impl AgentClassifier for OnlyCodex {
    fn is_agent(&self, process: &ProcessEntry) -> bool {
        is_codex(process)
    }

    fn unwraps_to(&self, launcher: &ProcessEntry, child: &ProcessEntry) -> bool {
        Codex.unwraps_to(launcher, child)
    }
}

fn terminal(root: u32, entries: &[ProcessEntry]) -> Option<u32> {
    select_foreground_terminal(root, entries, &OnlyCodex)
}

fn win(pid: u32, ppid: u32, command: &str) -> ProcessEntry {
    ProcessEntry {
        state: 'R',
        ..entry(pid, ppid, 0, 0, command)
    }
}

#[test]
fn classification_recognizes_native_codex_and_the_exact_node_entry_script_not_arbitrary_arguments()
{
    for (command, argv) in [
        ("/opt/bin/codex", &[][..]),
        ("codex-ds", &[]),
        ("codex-ark", &[]),
        (
            "node",
            &[
                "node",
                "--require",
                "/preload.js",
                "/opt/node_modules/@openai/codex/bin/codex.js",
                "--profile",
                "work",
            ],
        ),
        (
            "MainThread",
            &["/opt/node", "/opt/@openai/codex/bin/codex.js"],
        ),
        ("node22", &["node22", "/opt/@openai/codex/codex.js"]),
        (
            "node",
            &[
                "node",
                "C:\\npm\\node_modules\\@openai\\codex\\bin\\codex.js",
            ],
        ),
        ("node", &["node", "--", "/opt/@openai/codex/bin/codex.js"]),
    ] {
        assert!(is_codex(&named(command, argv)), "{command} {argv:?}");
    }
    for (command, argv) in [
        (
            "MainThread",
            &["/opt/python", "/opt/@openai/codex/bin/codex.js"][..],
        ),
        ("node", &["node", "-e", "require(\"@openai/codex\")"]),
        (
            "node",
            &[
                "node",
                "unrelated.js",
                "/opt/node_modules/@openai/codex/bin/codex.js",
            ],
        ),
        ("node", &["node", "--eval=codex"]),
        ("node", &["node", "/opt/my-@openai/codex/bin/codex.js"]),
        ("node", &["node"]),
        ("node", &[]),
        ("bash", &["bash", "-c", "codex"]),
        (
            "node",
            &["node", "/opt/node_modules/@anthropic-ai/claude-code/cli.js"],
        ),
        ("claude", &[]),
        ("codex-cli", &[]),
        ("kimi-cod", &["kimi-cod"]),
    ] {
        assert!(!is_codex(&named(command, argv)), "{command} {argv:?}");
    }
}

#[test]
fn the_actual_kimi_executable_outranks_a_codex_like_title() {
    let mut process = named("codex", &["codex"]);
    process.executable = Some("/home/user/.kimi-code/bin/kimi".into());
    assert!(!is_codex(&process));
    process.executable = Some("C:\\Users\\user\\.local\\bin\\Kimi-Code.EXE".into());
    assert!(is_codex(&process), "the stem check is exact, as in v3");
    process.executable = Some("C:\\tools\\kimi.exe".into());
    assert!(!is_codex(&process));
    process.executable = Some("/opt/bin/codex".into());
    assert!(is_codex(&process));
}

#[test]
fn codex_profile_recognition_follows_aliases_and_cli_flags_without_reading_configuration() {
    for argv in [
        &["codex", "-p", "deepseek"][..],
        &["codex", "--profile=deepseek"],
        &["codex", "-pdeepseek"],
    ] {
        assert_eq!(profile_of("/opt/bin/codex", argv), Some("deepseek".into()));
    }
    assert_eq!(
        profile_of(
            "codex",
            &["codex", "resume", "session-id", "--profile", "ark"]
        ),
        Some("ark".into())
    );
    assert_eq!(
        profile_of("codex", &["codex", "-p", "ark", "--profile=custom"]),
        Some("custom".into())
    );
    assert_eq!(
        profile_of(
            "node",
            &["node", "/opt/@openai/codex/bin/codex.js", "-p", "ark"]
        ),
        Some("ark".into())
    );
    assert_eq!(profile_of("codex-ds", &[]), Some("deepseek".into()));
    assert_eq!(profile_of("codex-ark", &[]), Some("ark".into()));
    assert_eq!(
        profile_of("codex-ds", &["codex-ds", "-p", "work"]),
        Some("work".into())
    );
    assert_eq!(profile_of("codex", &["codex", "--", "-p", "ignored"]), None);
    assert_eq!(profile_of("codex", &["codex", "-m", "-park"]), None);
    assert_eq!(profile_of("codex", &["codex", "--profile"]), None);
    assert_eq!(profile_of("codex", &["codex", "-p", "--full-auto"]), None);
    assert_eq!(
        profile_of("codex", &["codex", "-p", "a", "--profile="]),
        None,
        "an empty --profile= clears it"
    );
    assert_eq!(
        Codex.identify(&named("kimi", &["kimi", "-p", "a prompt"])),
        None
    );
    assert_eq!(
        Codex.identify(&named("/opt/bin/codex", &[])),
        Some(Identity {
            provider: Provider::Codex,
            profile: None
        })
    );
}

#[test]
fn direct_codex_and_node_wrappers_use_conservative_ownership() {
    assert_eq!(terminal(20, &[entry(20, 1, 20, 20, "codex")]), Some(20));
    let wrapper = with_argv(
        entry(20, 10, 20, 20, "node"),
        &["node", "/opt/@openai/codex/bin/codex.js"],
    );
    assert_eq!(
        terminal(
            10,
            &[
                entry(10, 1, 10, 20, "zsh"),
                wrapper,
                entry(21, 20, 20, 20, "codex")
            ]
        ),
        Some(21)
    );
    // Agent exit returns to the shell; a later foreground Codex replaces it; a zombie does not.
    let shell = entry(10, 1, 10, 10, "zsh");
    let background = entry(50, 10, 50, 10, "codex");
    assert_eq!(terminal(10, &[shell.clone(), background.clone()]), Some(10));
    let shell = ProcessEntry { tpgid: 60, ..shell };
    assert_eq!(
        terminal(
            10,
            &[
                shell.clone(),
                background.clone(),
                entry(60, 10, 60, 60, "codex")
            ]
        ),
        Some(60)
    );
    let zombie = ProcessEntry {
        state: 'Z',
        ..entry(60, 10, 60, 60, "codex")
    };
    assert_eq!(terminal(10, &[shell, background, zombie]), None);
}

#[test]
fn the_codex_launcher_unwraps_only_a_unique_direct_native_child_never_nested_agents_or_tools() {
    let shell = entry(10, 1, 10, 20, "zsh");
    let wrapper = with_argv(
        entry(20, 10, 20, 20, "node"),
        &["node", "/opt/@openai/codex/bin/codex.js"],
    );
    let native = entry(21, 20, 20, 20, "/opt/bin/codex");
    assert_eq!(terminal(10, &[shell.clone(), wrapper.clone()]), Some(20));
    assert_eq!(
        terminal(
            10,
            &[
                shell.clone(),
                wrapper.clone(),
                native.clone(),
                entry(22, 21, 20, 20, "codex")
            ]
        ),
        Some(21)
    );
    assert_eq!(
        terminal(
            10,
            &[
                shell.clone(),
                wrapper.clone(),
                native.clone(),
                entry(22, 20, 20, 20, "codex")
            ]
        ),
        Some(20)
    );
    assert_eq!(
        terminal(
            10,
            &[
                shell,
                wrapper.clone(),
                entry(21, 20, 20, 20, "bash"),
                entry(22, 21, 20, 20, "codex")
            ]
        ),
        Some(20)
    );
    // Only the native binary's own name and a direct child unwrap.
    assert!(Codex.unwraps_to(&wrapper, &native));
    assert!(!Codex.unwraps_to(&wrapper, &entry(21, 20, 20, 20, "codex-ds")));
    assert!(!Codex.unwraps_to(&wrapper, &entry(21, 99, 20, 20, "codex")));
    assert!(!Codex.unwraps_to(&entry(20, 10, 20, 20, "codex"), &native));
}

#[test]
fn windows_foreground_unwraps_the_npm_codex_launcher_to_its_native_child() {
    let tree = [
        win(10, 1, "pwsh"),
        with_argv(
            win(12, 10, "node"),
            &[
                "node",
                "C:\\npm\\node_modules\\@openai\\codex\\bin\\codex.js",
            ],
        ),
        win(13, 12, "codex"),
    ];
    assert_eq!(select_foreground_windows(10, &tree, &OnlyCodex), Some(13));
}

#[test]
fn hook_ancestry_matches_only_the_native_codex_process() {
    // v3 findAgentAncestor walks up from the hook's parent; the walk itself belongs to the CLI.
    let chain = [
        entry(10, 8, 0, 0, "sh"),
        entry(8, 2, 0, 0, "/usr/bin/codex"),
        entry(2, 1, 0, 0, "zsh"),
    ];
    assert_eq!(
        chain
            .iter()
            .find(|process| Codex.is_hook_ancestor(process))
            .map(|process| process.pid),
        Some(8)
    );
    assert!(Codex.is_hook_ancestor(&named("CODEX", &[])));
    assert!(Codex.is_hook_ancestor(&named("codex-cli", &[])));
    for command in ["node", "claude", "codex-ds", "sh", "kimi-cod"] {
        assert!(!Codex.is_hook_ancestor(&named(command, &[])), "{command}");
    }
    let mut kimi = named("kimi-cod", &[]);
    kimi.executable = Some("/home/user/.kimi-code/bin/kimi".into());
    assert!(!Codex.is_hook_ancestor(&kimi));
}

#[test]
fn hook_payload_validates_shape_and_is_not_normalized() {
    let payload = json!({"session_id": "agent-session", "hook_event_name": "UserPromptSubmit",
        "prompt": "a prompt", "turn_id": 7});
    let parsed = Codex
        .hook_payload(payload.to_string().as_bytes(), false)
        .unwrap();
    assert_eq!(
        Value::Object(parsed),
        payload,
        "Codex payloads pass unchanged"
    );
    let future = json!({"session_id": "a", "hook_event_name": "FutureEvent"});
    assert_eq!(
        Codex
            .hook_payload(future.to_string().as_bytes(), false)
            .unwrap()["hook_event_name"],
        "FutureEvent"
    );
    for bad in [
        "[]",
        "{}",
        "null",
        "{",
        r#"{"session_id":"a","hook_event_name":1}"#,
    ] {
        assert!(Codex.hook_payload(bad.as_bytes(), false).is_err(), "{bad}");
    }
    let status = Codex.hook_payload(br#"{"session_id":"s"}"#, true).unwrap();
    assert_eq!(status["hook_event_name"], "StatusLine");
}

#[test]
fn adapter_capabilities() {
    let agent = crate::agent(Provider::Codex);
    assert_eq!(agent.provider(), Provider::Codex);
    assert!(agent.reports_permission());
    assert!(!agent.forwards_status_line());
    assert!(agent.hooks().is_some());
    assert_eq!(
        agent.resume_command("s", None),
        Some(vec![
            "codex".to_owned(),
            "resume".to_owned(),
            "s".to_owned()
        ])
    );
    assert_eq!(
        agent.resume_command("s", Some("work")),
        Some(vec![
            "codex".to_owned(),
            "-p".to_owned(),
            "work".to_owned(),
            "resume".to_owned(),
            "s".to_owned(),
        ])
    );
    assert_eq!(agent.resume_command("-bad", None), None);
    assert_eq!(agent.resume_command("s", Some("--bad")), None);
    assert_eq!(agent.status_line_limits(&Payload::new(), 0), None);
}

fn hooks() -> &'static dyn HookConfig {
    Codex.hooks().unwrap()
}

const COMMAND: &str = "'/app/tarmac' hook codex";

#[test]
fn the_configuration_directory_is_codex_home_resolved_against_the_working_directory() {
    let env = AgentEnv::new("/home/user", "/work/project");
    assert_eq!(hooks().directory(&env), PathBuf::from("/home/user/.codex"));
    assert_eq!(
        hooks().directory(&env.clone().with_var("CODEX_HOME", "")),
        PathBuf::from("/home/user/.codex")
    );
    assert_eq!(
        hooks().directory(&env.clone().with_var("CODEX_HOME", "/opt/codex")),
        PathBuf::from("/opt/codex")
    );
    assert_eq!(
        hooks().directory(&env.clone().with_var("CODEX_HOME", "../conf/./codex")),
        PathBuf::from("/work/conf/codex")
    );
    // The rollout scan only follows an absolute CODEX_HOME (v3 session.ts).
    assert_eq!(
        rollout_home(&env.clone().with_var("CODEX_HOME", "relative")),
        PathBuf::from("/home/user/.codex")
    );
    assert_eq!(
        rollout_home(&env.with_var("CODEX_HOME", "/opt/codex")),
        PathBuf::from("/opt/codex")
    );
}

#[test]
fn the_plan_is_read_only_and_install_then_uninstall_preserves_other_settings_and_hooks() {
    let dir = temp_dir();
    let backups = dir.path().join("backups");
    let target = dir.path().join("hooks.json");
    let original = json!({"model": "keep", "secret": "never-print", "hooks": {
        "Stop": [{"matcher": "custom", "hooks": [{"type": "command", "command": "keep-original"}]}],
        "FutureEvent": [{"hooks": []}],
    }});
    fs::write(&target, original.to_string()).unwrap();
    let read = || serde_json::from_str::<Value>(&fs::read_to_string(&target).unwrap()).unwrap();
    let plan = hooks()
        .plan(dir.path(), Operation::Install, Some(COMMAND))
        .unwrap();
    assert_eq!(read(), original);
    assert!(
        !serde_json::to_string(&plan)
            .unwrap()
            .contains("never-print")
    );
    assert!(plan.requires_agent_trust);
    assert_eq!(plan.target, target);
    assert_eq!(
        plan.changes
            .iter()
            .filter(|change| change.action == Action::Add)
            .map(|change| change.event.as_str())
            .collect::<Vec<_>>(),
        EVENTS
    );
    assert!(
        plan.changes
            .iter()
            .all(|change| change.command == format!("{COMMAND}{MARKER}"))
    );
    hooks().apply(&plan, &backups).unwrap();
    let installed = read();
    assert_eq!(installed["hooks"]["Stop"][0], original["hooks"]["Stop"][0]);
    assert_eq!(
        installed["hooks"]["FutureEvent"],
        original["hooks"]["FutureEvent"]
    );
    assert_eq!(
        installed["hooks"]["PostModelRequest"][0]["hooks"][0],
        json!({"type": "command", "command": format!("{COMMAND}{MARKER}"), "timeout": 1})
    );
    let again = hooks()
        .plan(dir.path(), Operation::Install, Some(COMMAND))
        .unwrap();
    hooks().apply(&again, &backups).unwrap();
    assert_eq!(read(), installed);
    let uninstall = hooks()
        .plan(dir.path(), Operation::Uninstall, None)
        .unwrap();
    assert!(!uninstall.requires_agent_trust);
    hooks().apply(&uninstall, &backups).unwrap();
    assert_eq!(read(), original);
    let nothing = hooks()
        .plan(dir.path(), Operation::Uninstall, None)
        .unwrap();
    assert!(!hooks().apply(&nothing, &backups).unwrap().changed);
}

#[test]
fn a_new_configuration_stays_untrusted_and_uninstall_removes_only_owned_entries() {
    let dir = temp_dir();
    let backups = dir.path().join("backups");
    let plan = hooks()
        .plan(
            dir.path(),
            Operation::Install,
            Some("node /app/cli.cjs hook codex"),
        )
        .unwrap();
    assert_eq!(plan.before_hash, None);
    assert!(plan.requires_agent_trust);
    hooks().apply(&plan, &backups).unwrap();
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(&plan.target).unwrap()).unwrap();
    assert!(config.get("trusted").is_none());
    let unrelated = json!({"hooks": [{"type": "command", "command": "unrelated-tarmac-helper"}]});
    config["hooks"]["Stop"]
        .as_array_mut()
        .unwrap()
        .push(unrelated.clone());
    fs::write(&plan.target, config.to_string()).unwrap();
    let uninstall = hooks()
        .plan(dir.path(), Operation::Uninstall, None)
        .unwrap();
    hooks().apply(&uninstall, &backups).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(&plan.target).unwrap()).unwrap(),
        json!({"hooks": {"Stop": [unrelated]}})
    );
}

#[test]
fn an_absolute_directory_a_regular_file_and_a_single_line_command_are_required() {
    assert!(matches!(
        hooks().plan(Path::new("."), Operation::Install, Some("node cli.cjs")),
        Err(ConfigError::RelativeDirectory)
    ));
    let dir = temp_dir();
    for text in ["[]", "{", r#"{"hooks":[]}"#, r#"{"hooks":{"Stop":{}}}"#] {
        fs::write(dir.path().join("hooks.json"), text).unwrap();
        assert!(
            hooks()
                .plan(dir.path(), Operation::Install, Some("node cli.cjs"))
                .is_err(),
            "{text}"
        );
    }
    fs::remove_file(dir.path().join("hooks.json")).unwrap();
    #[cfg(unix)]
    {
        let real = dir.path().join("real.json");
        fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("hooks.json")).unwrap();
        assert!(matches!(
            hooks().plan(dir.path(), Operation::Install, Some("node cli.cjs")),
            Err(ConfigError::NotRegularFile)
        ));
    }
    for command in ["", "node cli\nsecret", "node\0cli"] {
        assert!(matches!(
            hooks().plan(&dir.path().join("new"), Operation::Install, Some(command)),
            Err(ConfigError::CommandRequired)
        ));
    }
    assert!(
        hooks()
            .plan(&dir.path().join("new"), Operation::Install, None)
            .is_err()
    );
}

struct Inspect {
    dir: tempfile::TempDir,
    home: PathBuf,
}

impl Inspect {
    fn new() -> Self {
        let dir = temp_dir();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(dir.path().join("project")).unwrap();
        Self { dir, home }
    }

    fn env(&self) -> AgentEnv {
        AgentEnv::new(&self.home, self.dir.path().join("project"))
    }

    fn put(&self, file: &Path, value: &Value) -> PathBuf {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, value.to_string()).unwrap();
        file.to_owned()
    }

    fn hooks_file(&self) -> PathBuf {
        self.home.join(".codex").join("hooks.json")
    }
}

fn owned() -> Value {
    json!({"hooks": {"SessionStart": [{"hooks": [
        {"type": "command", "command": format!("node /app/cli.cjs hook codex{MARKER}")}]}]}})
}

#[test]
fn missing_configuration_reports_false_with_the_exact_json_inspection_scope() {
    let f = Inspect::new();
    let result = hooks().inspect(&f.env(), &[]);
    assert!(!result.configured);
    assert_eq!(result.error, None);
    assert_eq!(
        result.source,
        Some(format!(
            "JSON hooks file only; TOML, project/plugin/managed layers and trust are not \
             inspected; checked: {}",
            f.hooks_file().display()
        ))
    );
}

#[test]
fn an_owned_hook_is_found_without_changing_bytes_or_reporting_contents() {
    let f = Inspect::new();
    let mut settings = owned();
    settings["token"] = json!("do-not-report");
    let file = f.put(&f.hooks_file(), &settings);
    let before = fs::read(&file).unwrap();
    let result = hooks().inspect(&f.env(), &[]);
    assert!(result.configured);
    assert_eq!(fs::read(&file).unwrap(), before);
    assert!(!format!("{result:?}").contains("do-not-report"));
}

#[test]
fn codex_home_overrides_the_default_home_path() {
    let f = Inspect::new();
    let directory = f.dir.path().join("codex");
    let file = f.put(&directory.join("hooks.json"), &owned());
    let env = f.env().with_var("CODEX_HOME", directory.to_str().unwrap());
    let result = hooks().inspect(&env, &[]);
    assert!(result.configured);
    let source = result.source.unwrap();
    assert!(source.contains(&file.display().to_string()));
    assert!(!source.contains(&f.home.join(".codex").display().to_string()));
}

#[test]
fn ordinary_hooks_marker_substrings_non_commands_and_disabled_entries_are_not_owned() {
    let f = Inspect::new();
    let marked = format!("node cli.cjs{MARKER}");
    f.put(
        &f.hooks_file(),
        &json!({"hooks": {"Stop": [{"hooks": [
            {"type": "command", "command": "tarmac-helper --event Stop"},
            {"type": "command", "command": format!("echo{MARKER} is just text")},
            {"type": "prompt", "command": marked},
            {"type": "command", "command": marked, "enabled": false},
            {"type": "command", "command": marked, "disabled": true},
        ]}, {"enabled": false, "hooks": [{"type": "command", "command": marked}]},
            {"disabled": true, "hooks": [{"type": "command", "command": marked}]}]}}),
    );
    assert!(!hooks().inspect(&f.env(), &[]).configured);
}

#[test]
fn malformed_files_report_an_error_rather_than_claiming_hooks_are_missing() {
    let f = Inspect::new();
    let file = f.hooks_file();
    let label = file.display().to_string();
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    for (text, error) in [
        (
            "{\"token\":\"confidential\",",
            format!("Invalid JSON in {label}"),
        ),
        ("[]", format!("Settings must be a JSON object: {label}")),
        (
            r#"{"hooks":[]}"#,
            format!("Invalid hooks object in {label}"),
        ),
        (
            r#"{"hooks":{"Stop":{}}}"#,
            format!("Invalid hook event list in {label}"),
        ),
        (
            r#"{"hooks":{"Stop":[{}]}}"#,
            format!("Invalid hook group in {label}"),
        ),
        (
            r#"{"hooks":{"Stop":[{"hooks":[1]}]}}"#,
            format!("Invalid hook handler in {label}"),
        ),
    ] {
        fs::write(&file, text).unwrap();
        let result = hooks().inspect(&f.env(), &[]);
        assert!(!result.configured, "{text}");
        assert_eq!(result.error.as_deref(), Some(error.as_str()), "{text}");
        assert!(!format!("{result:?}").contains("confidential"));
    }
    fs::write(&file, " ".repeat(2 * 1024 * 1024 + 1)).unwrap();
    let result = hooks().inspect(&f.env(), &[]);
    assert!(!result.configured);
    assert_eq!(
        result.error,
        Some(format!("Settings exceed 2 MiB: {label}"))
    );
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert_eq!(
        hooks().inspect(&f.env(), &[]).error,
        Some(format!("Not a regular settings file: {label}"))
    );
    let relative = AgentEnv::new("home", "/project");
    let result = hooks().inspect(&relative, &[]);
    assert_eq!(
        result.error.as_deref(),
        Some("homeDir and cwd must be absolute")
    );
    assert!(result.source.unwrap().ends_with("checked: none"));
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_reports_its_error_code() {
    use std::os::unix::fs::PermissionsExt;
    let f = Inspect::new();
    let file = f.put(&f.hooks_file(), &owned());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads any file; the check is meaningful only for ordinary users.
    if fs::File::open(&file).is_err() {
        let result = hooks().inspect(&f.env(), &[]);
        assert!(!result.configured);
        assert!(result.error.unwrap().contains("(EACCES)"));
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn codex_inspection_never_treats_toml_or_plugins_as_a_checked_json_source() {
    let f = Inspect::new();
    f.put(&f.home.join(".codex").join("config.toml"), &owned());
    let absent = hooks().inspect(&f.env(), &[]);
    assert!(!absent.configured);
    let source = absent.source.unwrap();
    assert!(source.contains("TOML") && source.contains("not inspected"));
    assert!(!source.contains("config.toml"));
    f.put(&f.hooks_file(), &owned());
    let found = hooks().inspect(&f.env(), &[]);
    assert!(found.configured);
    assert!(found.source.unwrap().contains("trust are not inspected"));
}

#[test]
fn approval_needs_a_codex_question_and_a_yes_no_option_near_the_bottom() {
    let menu = [
        "",
        "  Would you like to run the following command?",
        "  $ rm -rf build",
        "",
        "› 1. Yes, just this once",
        "  2. Yes, and don't ask again for this command in this session",
        "  3. No, and tell Codex what to do differently",
    ];
    assert!(Codex.approval_on_screen(&menu));
    assert!(!Codex.approval_on_screen(&[
        "• The prompt says: Would you like to run the following command?",
        "› "
    ]));
    assert!(!Codex.approval_on_screen(&["Yes, just this once"]));
    let mut scrolled = menu.to_vec();
    scrolled.extend(["later output"; 25]);
    assert!(!Codex.approval_on_screen(&scrolled));
    let screen: Vec<&str> = include_str!("fixtures/approval-screen.txt")
        .lines()
        .collect();
    assert!(Codex.approval_on_screen(&screen));
}

#[test]
fn option_lines_follow_the_v3_pattern() {
    for line in [
        "Yes, proceed",
        "No, cancel",
        "› Yes, proceed",
        "> 2. No, stop",
        "❯ 12) Yes, go",
        "▶1.Yes, go",
        "3. No,\tstop",
    ] {
        assert!(option_line(line), "{line}");
    }
    for line in [
        "Yes,proceed",
        "Yes",
        "yes, proceed",
        "1 Yes, proceed",
        "›› Yes, proceed",
        "- Yes, proceed",
        "Maybe. Yes, proceed",
    ] {
        assert!(!option_line(line), "{line}");
    }
}
