use std::fs;

use serde_json::json;

use super::json_hooks::{self, render};
use super::*;
use crate::test_support::temp_dir;

const EVENTS: &[&str] = &["SessionStart", "Stop"];
const COMMAND: &str = "'/opt/tarmac/tarmac' hook claude";

fn plan(directory: &Path, operation: Operation) -> Result<Plan, ConfigError> {
    json_hooks::plan(
        Provider::Claude,
        EVENTS,
        directory,
        "settings.json",
        operation,
        Some(COMMAND),
        false,
    )
}

fn apply(plan: &Plan, backups: &Path) -> Result<Applied, ConfigError> {
    json_hooks::apply(plan, Provider::Claude, EVENTS, "settings.json", backups)
}

#[test]
fn transform_keeps_foreign_handlers_and_key_order_and_removes_only_marked_ones() {
    let data = json_hooks::parse(
        &json!({
            "theme": "dark",
            "hooks": {
                "Stop": [
                    {"hooks": [{"type": "command", "command": "mine"}, {"type": "command", "command": format!("old{MARKER}")}]},
                    {"matcher": "x", "hooks": [{"type": "command", "command": format!("old{MARKER}")}]}
                ],
                "Notification": [{"hooks": [{"type": "command", "command": format!("old{MARKER}")}]}]
            },
            "model": "m"
        })
        .to_string(),
    )
    .unwrap();
    let (next, changes) = json_hooks::transform(&data, EVENTS, Operation::Uninstall, None).unwrap();
    assert_eq!(
        serde_json::Value::Object(next.clone()),
        json!({"theme": "dark", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "mine"}]}]}, "model": "m"})
    );
    assert_eq!(next.keys().collect::<Vec<_>>(), ["theme", "hooks", "model"]);
    assert_eq!(changes.len(), 3);
    assert!(changes.iter().all(|change| change.action == Action::Remove));

    let marked = format!("{COMMAND}{MARKER}");
    let (installed, changes) =
        json_hooks::transform(&next, EVENTS, Operation::Install, Some(&marked)).unwrap();
    let hooks = installed["hooks"].as_object().unwrap();
    assert_eq!(
        hooks.keys().collect::<Vec<_>>(),
        ["Stop", "SessionStart"],
        "existing events keep their place"
    );
    assert_eq!(
        hooks["Stop"][1],
        json!({"hooks": [{"type": "command", "command": marked, "timeout": 1}]})
    );
    assert_eq!(
        changes.iter().map(|c| c.event.as_str()).collect::<Vec<_>>(),
        EVENTS
    );
}

#[test]
fn malformed_hook_layouts_are_errors() {
    for bad in [
        json!({"hooks": {"Stop": {}}}),
        json!({"hooks": {"Stop": [1]}}),
        json!({"hooks": {"Stop": [{"hooks": 1}]}}),
    ] {
        let data = json_hooks::parse(&bad.to_string()).unwrap();
        assert!(matches!(
            json_hooks::transform(&data, EVENTS, Operation::Uninstall, None),
            Err(ConfigError::Invalid(_))
        ));
    }
    for bad in ["[]", "{", r#"{"hooks": []}"#] {
        assert!(json_hooks::parse(bad).is_err());
    }
}

#[test]
fn commands_must_be_single_non_empty_lines() {
    for bad in [
        None,
        Some(""),
        Some("  "),
        Some("a\nb"),
        Some("a\rb"),
        Some("a\0b"),
    ] {
        assert!(matches!(
            marked_command(bad),
            Err(ConfigError::CommandRequired)
        ));
    }
    assert_eq!(marked_command(Some("x")).unwrap(), format!("x{MARKER}"));
}

#[test]
fn install_then_uninstall_restores_the_file_byte_for_byte_and_backs_up_each_change() {
    let dir = temp_dir();
    let config = dir.path().join("claude");
    let backups = dir.path().join("hook-config-backups");
    fs::create_dir(&config).unwrap();
    let original = render(&json_hooks::parse(r#"{"z": 1, "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "mine"}]}]}, "a": 2}"#).unwrap());
    fs::write(config.join("settings.json"), &original).unwrap();

    let install = plan(&config, Operation::Install).unwrap();
    assert_eq!(
        install.before_hash.as_deref(),
        Some(sha256_hex(&original).as_str())
    );
    let applied = apply(&install, &backups).unwrap();
    assert!(applied.changed);
    assert_eq!(
        fs::read_to_string(applied.backup.unwrap()).unwrap(),
        original
    );
    assert_ne!(
        fs::read_to_string(config.join("settings.json")).unwrap(),
        original
    );

    let uninstall = plan(&config, Operation::Uninstall).unwrap();
    assert!(apply(&uninstall, &backups).unwrap().changed);
    assert_eq!(
        fs::read_to_string(config.join("settings.json")).unwrap(),
        original
    );
    // Nothing left to remove: the plan is empty and applying it writes nothing.
    let again = plan(&config, Operation::Uninstall).unwrap();
    assert!(again.changes.is_empty());
    assert_eq!(
        apply(&again, &backups).unwrap(),
        Applied {
            target: config.join("settings.json"),
            changed: false,
            backup: None
        }
    );
    assert_eq!(fs::read_dir(&backups).unwrap().count(), 2);
}

#[test]
fn a_missing_file_is_created_and_a_stale_or_forged_plan_is_refused() {
    let dir = temp_dir();
    let config = dir.path().join("new-dir");
    let backups = dir.path().join("backups");
    let install = plan(&config, Operation::Install).unwrap();
    assert_eq!(install.before_hash, None);
    let applied = apply(&install, &backups).unwrap();
    assert_eq!(applied.backup, None);
    assert!(
        fs::read_to_string(config.join("settings.json"))
            .unwrap()
            .ends_with("}\n")
    );

    let stale = plan(&config, Operation::Uninstall).unwrap();
    fs::write(config.join("settings.json"), "{}\n").unwrap();
    assert!(matches!(apply(&stale, &backups), Err(ConfigError::Changed)));

    let fresh = plan(&config, Operation::Install).unwrap();
    let mut forged = fresh.clone();
    forged.changes.pop();
    assert!(matches!(
        apply(&forged, &backups),
        Err(ConfigError::PlanMismatch)
    ));
    let mut elsewhere = fresh.clone();
    elsewhere.target = dir.path().join("other.json");
    assert!(matches!(
        apply(&elsewhere, &backups),
        Err(ConfigError::InvalidPlan)
    ));
    let mut wrong = fresh;
    wrong.provider = Provider::Codex;
    assert!(matches!(
        apply(&wrong, &backups),
        Err(ConfigError::InvalidPlan)
    ));
    assert!(matches!(
        plan(Path::new("relative"), Operation::Install),
        Err(ConfigError::RelativeDirectory)
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_targets_and_directories_are_refused() {
    let dir = temp_dir();
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    fs::write(real.join("settings.json"), "{}\n").unwrap();
    let link = dir.path().join("link");
    if std::os::unix::fs::symlink(&real, &link).is_err() {
        return;
    }
    let install = plan(&link, Operation::Install).unwrap();
    assert!(matches!(
        apply(&install, &dir.path().join("b")),
        Err(ConfigError::Symlink)
    ));
    let target_link = dir.path().join("t");
    fs::create_dir(&target_link).unwrap();
    std::os::unix::fs::symlink(
        real.join("settings.json"),
        target_link.join("settings.json"),
    )
    .unwrap();
    assert!(matches!(
        plan(&target_link, Operation::Install),
        Err(ConfigError::NotRegularFile)
    ));
}

#[test]
fn plans_serialize_with_v3_field_names() {
    let dir = temp_dir();
    let value = serde_json::to_value(plan(dir.path(), Operation::Install).unwrap()).unwrap();
    for key in [
        "version",
        "provider",
        "operation",
        "directory",
        "target",
        "beforeHash",
        "command",
        "changes",
        "requiresAgentTrust",
    ] {
        assert!(value.get(key).is_some(), "{key}");
    }
    assert_eq!(value["operation"], "install");
    assert_eq!(value["changes"][0]["action"], "add");
}
