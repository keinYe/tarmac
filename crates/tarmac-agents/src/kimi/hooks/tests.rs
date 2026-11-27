use std::fs;

use super::*;
use crate::test_support::temp_dir;

const USER: &str = include_str!("../fixtures/user-config.toml");

fn install(text: &str, command: &str) -> (String, Vec<Change>) {
    transform(text, Operation::Install, Some(command)).unwrap()
}

fn uninstall(text: &str) -> (String, Vec<Change>) {
    transform(text, Operation::Uninstall, None).unwrap()
}

fn count(changes: &[Change], action: Action) -> usize {
    changes
        .iter()
        .filter(|change| change.action == action)
        .count()
}

// v3 config.test.ts: "Kimi snippet includes native lifecycle events, quoted commands and no extra
// TOML fields".
#[test]
fn snippet_has_every_event_quoted_commands_and_no_extra_fields() {
    let command = "'/path with spaces/node' '/app/cli.cjs' hook kimi";
    let snippet = config_snippet(command).unwrap();
    let blocks: Vec<&str> = snippet.split("[[hooks]]\n").skip(1).collect();
    assert_eq!(blocks.len(), 12);
    for block in blocks {
        let lines: Vec<&str> = block.trim().split('\n').collect();
        assert_eq!(lines.len(), 3);
        let quoted = lines[1].strip_prefix("command = ").unwrap();
        assert_eq!(
            serde_json::from_str::<String>(quoted).unwrap(),
            format!("{command} # tarmac-app")
        );
        assert_eq!(lines[2], "timeout = 1");
    }
    for event in ["TurnStarted", "PermissionResult", "Stop", "Interrupt"] {
        assert!(snippet.contains(&format!("event = \"{event}\"")), "{event}");
    }
    assert!(matches!(
        config_snippet("bad\ncommand"),
        Err(ConfigError::CommandRequired)
    ));
    assert!(matches!(
        config_snippet("  "),
        Err(ConfigError::CommandRequired)
    ));
}

// v3 kimi-config.test.ts: "Kimi install appends owned blocks and uninstall restores the exact
// file".
#[test]
fn install_appends_owned_blocks_and_uninstall_restores_the_exact_file() {
    let (installed, changes) = install(USER, "/app/cli hook kimi");
    assert_eq!(count(&changes, Action::Add), 12);
    assert_eq!(count(&changes, Action::Remove), 0);
    assert!(
        installed.starts_with(USER),
        "user content is kept byte for byte"
    );
    assert!(installed.contains("command = \"/app/cli hook kimi # tarmac-app\""));
    let (removed, changes) = uninstall(&installed);
    assert_eq!(changes.len(), 12);
    assert_eq!(removed, USER);
}

// v3 kimi-config.test.ts: "reinstalling replaces stale owned blocks anywhere and keeps the user
// hook and comments".
#[test]
fn reinstalling_replaces_stale_owned_blocks_anywhere_and_keeps_user_hooks_and_comments() {
    let (stale, _) = install(USER, "/old/cli hook kimi");
    // An owned block between user tables, followed by a comment that belongs to the next table.
    let middle = USER.replace(
        "# search settings",
        "[[hooks]]\nevent = \"Stop\"\ncommand = \"/old/cli hook kimi # tarmac-app\"\ntimeout = 1\n\n# search settings",
    );
    for text in [stale, middle] {
        let (next, changes) = install(&text, "/new/cli hook kimi");
        assert!(changes.iter().any(|change| change.action == Action::Remove
            && change.command == "/old/cli hook kimi # tarmac-app"));
        assert!(!next.contains("/old/cli"));
        assert!(next.contains("command = \"my-own-hook\""));
        assert!(next.contains("# search settings\n[services.moonshot_search]"));
        assert_eq!(uninstall(&next).0, USER);
    }
}

// v3 kimi-config.test.ts: "CRLF files stay CRLF".
#[test]
fn crlf_files_stay_crlf() {
    let crlf = USER.replace('\n', "\r\n");
    let (installed, _) = install(&crlf, "x hook kimi");
    assert!(!installed.replace("\r\n", "").contains('\n'));
    assert_eq!(uninstall(&installed).0, crlf);
}

// v3 kimi-config.test.ts: "block-level editing refuses what it cannot handle safely".
#[test]
fn block_level_editing_refuses_what_it_cannot_handle_safely() {
    let error = |result: Result<(String, Vec<Change>), ConfigError>| match result {
        Err(ConfigError::Invalid(message)) => message,
        other => panic!("unexpected {other:?}"),
    };
    assert!(
        error(transform(
            "prompt = \"\"\"\n[[hooks]]\n\"\"\"\n",
            Operation::Install,
            Some("x")
        ))
        .contains("multi-line strings")
    );
    let edited = "[[hooks]]\nevent = \"Stop\"\n# my note\ncommand = \"x # tarmac-app\"\n";
    assert!(error(transform(edited, Operation::Uninstall, None)).contains("edited by hand"));
    let stray = "[[hooks]]\nevent = \"Stop\"\ncommand = \"x # tarmac-app\"\nnot a key\n";
    assert!(error(transform(stray, Operation::Uninstall, None)).contains("edited by hand"));
    assert!(matches!(
        transform(USER, Operation::Install, Some("bad\ncommand")),
        Err(ConfigError::CommandRequired)
    ));
    assert!(matches!(
        transform(USER, Operation::Install, None),
        Err(ConfigError::CommandRequired)
    ));
}

#[test]
fn owned_blocks_are_recognized_by_their_quoted_command_only() {
    // Single-quoted literal commands and trailing comments still identify an owned block.
    let literal = "[[hooks]] # tarmac\nevent = 'Stop'\ncommand = 'x # tarmac-app' # owned\n";
    let (next, changes) = uninstall(literal);
    assert_eq!(next, "");
    assert_eq!(
        changes,
        [Change {
            event: "Stop".into(),
            command: "x # tarmac-app".into(),
            action: Action::Remove
        }]
    );
    // A marker outside the value, an unterminated string or an escaped quote is not ownership.
    for text in [
        "[[hooks]]\ncommand = \"x\" # tarmac-app\n",
        "[[hooks]]\ncommand = \"x # tarmac-app\n",
        "[[hooks]]\ncommand = \"x # tarmac-app\\\"\n",
        "[[hook]]\ncommand = \"x # tarmac-app\"\n",
    ] {
        assert_eq!(uninstall(text), (text.to_owned(), vec![]), "{text}");
    }
    let escaped = "[[hooks]]\ncommand = \"say \\\"hi\\\" # tarmac-app\"\n";
    assert_eq!(uninstall(escaped).1[0].command, "say \"hi\" # tarmac-app");
    assert_eq!(uninstall(escaped).1[0].event, "");
    let (empty, changes) = install("", "x hook kimi");
    assert!(empty.starts_with("[[hooks]]\nevent = \"SessionStart\""));
    assert_eq!(changes.len(), 12);
}

// v3 kimi-config.test.ts: "Kimi plans apply only to the unchanged file they were made from".
#[test]
fn plans_apply_only_to_the_unchanged_file_they_were_made_from() {
    let dir = temp_dir();
    let home = dir.path().join("kimi");
    fs::create_dir(&home).unwrap();
    let backups = dir.path().join("backups");
    let hooks = KimiHooks;
    assert!(matches!(
        hooks.plan(&home, Operation::Install, Some("x hook kimi")),
        Err(ConfigError::Missing)
    ));
    assert!(
        fs::read_dir(&home).unwrap().next().is_none(),
        "Tarmac does not create config.toml"
    );
    let target = home.join("config.toml");
    fs::write(&target, USER).unwrap();
    let plan = hooks
        .plan(&home, Operation::Install, Some("x hook kimi"))
        .unwrap();
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        USER,
        "planning is read-only"
    );
    assert_eq!(plan.provider, Provider::Kimi);
    assert_eq!(plan.target, target);
    assert!(!plan.requires_agent_trust);
    fs::write(&target, format!("{USER}\n# edited\n")).unwrap();
    assert!(matches!(
        hooks.apply(&plan, &backups),
        Err(ConfigError::Changed)
    ));
    fs::write(&target, USER).unwrap();
    let plan = hooks
        .plan(&home, Operation::Install, Some("x hook kimi"))
        .unwrap();
    let applied = hooks.apply(&plan, &backups).unwrap();
    assert_eq!(applied.target, target);
    assert!(applied.changed);
    assert_eq!(
        fs::read_to_string(applied.backup.unwrap()).unwrap(),
        USER,
        "the previous file is backed up"
    );
    assert!(
        fs::read_to_string(&target)
            .unwrap()
            .contains("x hook kimi # tarmac-app")
    );
    let plan = hooks.plan(&home, Operation::Uninstall, None).unwrap();
    hooks.apply(&plan, &backups).unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), USER);
    let plan = hooks.plan(&home, Operation::Uninstall, None).unwrap();
    assert!(!hooks.apply(&plan, &backups).unwrap().changed);
}

#[test]
fn plans_are_checked_before_anything_is_written() {
    let dir = temp_dir();
    let home = dir.path().join("kimi");
    fs::create_dir(&home).unwrap();
    let target = home.join("config.toml");
    fs::write(&target, USER).unwrap();
    let backups = dir.path().join("backups");
    let hooks = KimiHooks;
    assert!(matches!(
        hooks.plan(Path::new("relative"), Operation::Uninstall, None),
        Err(ConfigError::RelativeDirectory)
    ));
    let plan = hooks
        .plan(&home, Operation::Install, Some("x hook kimi"))
        .unwrap();
    let mut other = plan.clone();
    other.provider = Provider::Claude;
    assert!(matches!(
        hooks.apply(&other, &backups),
        Err(ConfigError::InvalidPlan)
    ));
    let mut moved = plan.clone();
    moved.target = home.join("other.toml");
    assert!(matches!(
        hooks.apply(&moved, &backups),
        Err(ConfigError::InvalidPlan)
    ));
    let mut tampered = plan.clone();
    tampered.command = Some("y hook kimi".into());
    assert!(matches!(
        hooks.apply(&tampered, &backups),
        Err(ConfigError::PlanMismatch)
    ));
    assert_eq!(fs::read_to_string(&target).unwrap(), USER);
    assert!(!backups.exists());
    // A plan made through a `..` path names the resolved directory.
    let indirect = hooks
        .plan(&home.join("..").join("kimi"), Operation::Uninstall, None)
        .unwrap();
    assert_eq!(indirect.directory, home);
}

#[cfg(unix)]
#[test]
fn symlinked_files_and_directories_are_refused() {
    let dir = temp_dir();
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    fs::write(real.join("config.toml"), USER).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let hooks = KimiHooks;
    let plan = hooks
        .plan(&link, Operation::Install, Some("x hook kimi"))
        .unwrap();
    assert!(matches!(
        hooks.apply(&plan, &dir.path().join("backups")),
        Err(ConfigError::Symlink)
    ));
    let file_link = dir.path().join("file-link");
    fs::create_dir(&file_link).unwrap();
    std::os::unix::fs::symlink(real.join("config.toml"), file_link.join("config.toml")).unwrap();
    assert!(matches!(
        hooks.plan(&file_link, Operation::Uninstall, None),
        Err(ConfigError::NotRegularFile)
    ));
    assert_eq!(fs::read_to_string(real.join("config.toml")).unwrap(), USER);
}
