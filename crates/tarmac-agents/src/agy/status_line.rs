//! Antigravity statusLine forwarding (docs/app-hooks-usage.md, "Antigravity statusLine 转发配置").
//! `statusLine.command` in `~/.gemini/antigravity-cli/settings.json` becomes
//! `$CLI statusline agy[ --forward <original>] # tarmac-app`: Tarmac receives the quota snapshot
//! while the original status line keeps printing. Only the `statusLine` entry changes.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use tarmac_proto::Provider;
use tarmac_sys::shell::{quote_config_arg, unquote_config_arg};

use crate::AgentEnv;
use crate::config::{
    Action, Applied, Change, ConfigError, HookConfig, Inspection, MARKER, Operation, PLAN_VERSION,
    Plan, check_plan, json_hooks::render, marked_command, read_existing, sha256_hex, write_checked,
};

const FILE_NAME: &str = "settings.json";
const KEY: &str = "statusLine";
const SUBCOMMAND: &str = "statusline agy";
const FORWARD: &str = " --forward ";

#[derive(Debug, Clone, Copy, Default)]
pub struct AgyStatusLine;

fn invalid(message: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(message.into())
}

/// `command` split into its program (a bare word, or a double-quoted path as the hooks card
/// writes one with spaces) and the rest after one space.
fn split_program(command: &str) -> Option<(&str, &str)> {
    match command.strip_prefix('"') {
        Some(quoted) => {
            let (program, rest) = quoted.split_once('"')?;
            Some((program, rest.strip_prefix(' ')?))
        }
        None => command.split_once(' '),
    }
}

/// What a `<tarmac> statusline agy[ --forward <quoted>]` command forwards: `Some(None)` for
/// nothing, `None` when `command` is not of that form.
fn forwarded(command: &str) -> Option<Option<String>> {
    let (program, rest) = split_program(command)?;
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if !name.eq_ignore_ascii_case("tarmac") && !name.eq_ignore_ascii_case("tarmac.exe") {
        return None;
    }
    let rest = rest.strip_prefix(SUBCOMMAND)?;
    if rest.is_empty() {
        return Some(None);
    }
    unquote_config_arg(rest.strip_prefix(FORWARD)?).map(Some)
}

/// The marked command that runs `base` and forwards `original`.
fn build(base: &str, original: Option<&str>) -> Result<String, ConfigError> {
    let command = match original {
        None => base.to_owned(),
        Some(original) => {
            let quoted = quote_config_arg(original).ok_or_else(|| {
                invalid("the existing statusLine command cannot be quoted for forwarding")
            })?;
            format!("{base}{FORWARD}{quoted}")
        }
    };
    marked_command(Some(&command))
}

fn parse(text: &str) -> Result<Map<String, Value>, ConfigError> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(data)) => Ok(data),
        _ => Err(invalid("configuration must be a JSON object")),
    }
}

/// The current `statusLine.command`; an empty one counts as none.
fn current_command(data: &Map<String, Value>) -> Result<Option<&str>, ConfigError> {
    match data.get(KEY) {
        None => Ok(None),
        Some(Value::Object(status)) => match status.get("command") {
            None => Ok(None),
            Some(Value::String(command)) => Ok(Some(command.as_str()).filter(|c| !c.is_empty())),
            Some(_) => Err(invalid("statusLine.command must be a string")),
        },
        Some(_) => Err(invalid("statusLine must be an object")),
    }
}

fn change(command: &str, action: Action) -> Change {
    Change {
        event: KEY.to_owned(),
        command: command.to_owned(),
        action,
    }
}

fn transform(
    data: &Map<String, Value>,
    operation: Operation,
    base: Option<&str>,
) -> Result<(Map<String, Value>, Vec<Change>), ConfigError> {
    let current = current_command(data)?;
    // The marked command Tarmac owns, and the command the status line forwards to.
    let (owned, original) = match current {
        None => (None, None),
        Some(command) => match command.strip_suffix(MARKER) {
            Some(inner) => {
                let original = forwarded(inner).ok_or_else(|| {
                    invalid("cannot read the forwarded command from Tarmac's statusLine")
                })?;
                (Some(command), original)
            }
            // A hand-written forward through Tarmac is unwrapped instead of forwarded again.
            None => (
                None,
                forwarded(command).unwrap_or_else(|| Some(command.to_owned())),
            ),
        },
    };
    let mut next = data.clone();
    let mut changes = Vec::new();
    if let Some(command) = owned {
        changes.push(change(command, Action::Remove));
    }
    match operation {
        Operation::Install => {
            let base = base.ok_or(ConfigError::CommandRequired)?;
            if forwarded(base) != Some(None) {
                return Err(invalid(
                    "the statusLine command must be `<tarmac> statusline agy`",
                ));
            }
            let command = build(base, original.as_deref())?;
            match next.get_mut(KEY) {
                Some(Value::Object(status)) => {
                    status.insert("command".into(), Value::String(command.clone()));
                }
                _ => {
                    next.insert(
                        KEY.into(),
                        json!({"type": "command", "command": command, "enabled": true}),
                    );
                }
            }
            changes.push(change(&command, Action::Add));
        }
        Operation::Uninstall if owned.is_some() => match original {
            Some(original) => {
                if let Some(Value::Object(status)) = next.get_mut(KEY) {
                    status.insert("command".into(), Value::String(original.clone()));
                }
                changes.push(change(&original, Action::Add));
            }
            None => {
                next.shift_remove(KEY);
            }
        },
        Operation::Uninstall => {}
    }
    Ok((next, changes))
}

/// The settings file and its hash; Tarmac never creates it.
fn load(target: &Path) -> Result<(Map<String, Value>, String), ConfigError> {
    let existing = read_existing(target)?.ok_or(ConfigError::Missing)?;
    Ok((parse(&existing.text)?, sha256_hex(&existing.text)))
}

impl HookConfig for AgyStatusLine {
    /// `~/.gemini/antigravity-cli`, beside the hooks' `~/.gemini/config`.
    fn directory(&self, env: &AgentEnv) -> PathBuf {
        env.home().join(".gemini").join("antigravity-cli")
    }

    /// `command` is the base `<tarmac> statusline agy`, required for install.
    fn plan(
        &self,
        directory: &Path,
        operation: Operation,
        command: Option<&str>,
    ) -> Result<Plan, ConfigError> {
        if !directory.is_absolute() {
            return Err(ConfigError::RelativeDirectory);
        }
        let target = directory.join(FILE_NAME);
        let (data, before_hash) = load(&target)?;
        let (_, changes) = transform(&data, operation, command)?;
        Ok(Plan {
            version: PLAN_VERSION,
            provider: Provider::Agy,
            operation,
            directory: directory.to_owned(),
            target,
            before_hash: Some(before_hash),
            command: command.map(str::to_owned),
            changes,
            requires_agent_trust: false,
        })
    }

    fn apply(&self, plan: &Plan, backup_dir: &Path) -> Result<Applied, ConfigError> {
        check_plan(plan, Provider::Agy, &plan.directory.join(FILE_NAME))?;
        let (data, before_hash) = load(&plan.target)?;
        if Some(before_hash) != plan.before_hash {
            return Err(ConfigError::Changed);
        }
        let (next, changes) = transform(&data, plan.operation, plan.command.as_deref())?;
        if changes != plan.changes {
            return Err(ConfigError::PlanMismatch);
        }
        if changes.is_empty() {
            return Ok(Applied {
                target: plan.target.clone(),
                changed: false,
                backup: None,
            });
        }
        write_checked(plan, &render(&next), backup_dir)
    }

    /// Whether the user settings run an enabled marked statusLine command.
    fn inspect(&self, env: &AgentEnv, _args: &[String]) -> Inspection {
        let file = self.directory(env).join(FILE_NAME);
        let source = Some(file.display().to_string());
        let configured = match load(&file) {
            Ok((data, _)) => {
                let enabled = data
                    .get(KEY)
                    .and_then(|status| status.get("enabled"))
                    .and_then(Value::as_bool)
                    != Some(false);
                enabled
                    && current_command(&data).is_ok_and(|c| c.is_some_and(|c| c.ends_with(MARKER)))
            }
            Err(ConfigError::Missing) => false,
            Err(error) => {
                return Inspection {
                    configured: false,
                    source,
                    error: Some(error.to_string()),
                };
            }
        };
        Inspection {
            configured,
            source,
            error: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;
    use std::fs;

    const BASE: &str = "/opt/tarmac/tarmac statusline agy";

    fn settings(dir: &Path, text: &str) -> PathBuf {
        let file = dir.join(FILE_NAME);
        fs::write(&file, text).unwrap();
        file
    }

    fn status_command(file: &Path) -> Option<String> {
        let data = parse(&fs::read_to_string(file).unwrap()).unwrap();
        current_command(&data).unwrap().map(str::to_owned)
    }

    fn install(dir: &Path, base: &str) -> Plan {
        AgyStatusLine
            .plan(dir, Operation::Install, Some(base))
            .unwrap()
    }

    #[test]
    fn installs_without_original_keeps_other_keys_and_uninstalls_the_entry() {
        let dir = temp_dir();
        let original = "{\n  \"model\": \"m\",\n  \"agentMode\": \"accept-edits\"\n}\n";
        let file = settings(dir.path(), original);
        let plan = install(dir.path(), BASE);
        let marked = format!("{BASE}{MARKER}");
        assert_eq!(plan.changes, [change(&marked, Action::Add)]);
        let applied = AgyStatusLine
            .apply(&plan, &dir.path().join("backups"))
            .unwrap();
        assert!(applied.backup.is_some_and(|backup| backup.exists()));
        let text = fs::read_to_string(&file).unwrap();
        assert!(
            text.find("\"model\"").unwrap() < text.find("\"statusLine\"").unwrap(),
            "keys keep their order: {text}"
        );
        let data = parse(&text).unwrap();
        assert_eq!(
            data[KEY],
            json!({"type": "command", "command": marked, "enabled": true})
        );

        // Installing again changes nothing: the plan removes and re-adds the same command.
        let again = install(dir.path(), BASE);
        assert_eq!(
            again.changes,
            [
                change(&marked, Action::Remove),
                change(&marked, Action::Add)
            ]
        );

        let uninstall = AgyStatusLine
            .plan(dir.path(), Operation::Uninstall, None)
            .unwrap();
        assert_eq!(uninstall.changes, [change(&marked, Action::Remove)]);
        AgyStatusLine
            .apply(&uninstall, &dir.path().join("backups"))
            .unwrap();
        assert_eq!(
            parse(&fs::read_to_string(&file).unwrap()).unwrap(),
            parse(original).unwrap()
        );
    }

    #[test]
    fn wraps_an_existing_command_and_uninstall_restores_it() {
        let dir = temp_dir();
        let file = settings(
            dir.path(),
            r#"{"statusLine": {"type": "command", "command": "echo it's ok", "padding": 1}}"#,
        );
        let plan = install(dir.path(), BASE);
        let wrapped = format!("{BASE} --forward 'echo it'\\''s ok'{MARKER}");
        assert_eq!(plan.changes, [change(&wrapped, Action::Add)]);
        AgyStatusLine
            .apply(&plan, &dir.path().join("backups"))
            .unwrap();
        let data = parse(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(data[KEY]["command"], wrapped);
        assert_eq!(data[KEY]["padding"], 1, "other statusLine keys stay");

        // A newer install path rewrites the command around the same original.
        let moved = "\"/new dir/tarmac\" statusline agy";
        let upgrade = install(dir.path(), moved);
        assert_eq!(
            upgrade.changes,
            [
                change(&wrapped, Action::Remove),
                change(
                    &format!("{moved} --forward 'echo it'\\''s ok'{MARKER}"),
                    Action::Add
                )
            ]
        );

        let uninstall = AgyStatusLine
            .plan(dir.path(), Operation::Uninstall, None)
            .unwrap();
        AgyStatusLine
            .apply(&uninstall, &dir.path().join("backups"))
            .unwrap();
        assert_eq!(status_command(&file).as_deref(), Some("echo it's ok"));
    }

    #[test]
    fn a_hand_written_forward_through_tarmac_is_unwrapped_not_nested() {
        let dir = temp_dir();
        settings(
            dir.path(),
            r#"{"statusLine": {"type": "command", "command": "/opt/tarmac/tarmac statusline agy --forward 'python3 ~/.gemini/antigravity-cli/statusline.py'", "enabled": true}}"#,
        );
        let plan = install(dir.path(), BASE);
        assert_eq!(
            plan.changes,
            [change(
                &format!(
                    "{BASE} --forward 'python3 ~/.gemini/antigravity-cli/statusline.py'{MARKER}"
                ),
                Action::Add
            )]
        );

        settings(
            dir.path(),
            r#"{"statusLine": {"command": "C:/Tarmac/TARMAC.EXE statusline agy"}}"#,
        );
        assert_eq!(
            install(dir.path(), BASE).changes,
            [change(&format!("{BASE}{MARKER}"), Action::Add)]
        );
    }

    #[test]
    fn refuses_what_it_cannot_read_or_forward_and_never_creates_the_file() {
        let dir = temp_dir();
        let missing = AgyStatusLine.plan(dir.path(), Operation::Install, Some(BASE));
        assert!(matches!(missing, Err(ConfigError::Missing)));
        assert!(!dir.path().join(FILE_NAME).exists());

        for text in [
            r#"{"statusLine": "echo"}"#,
            r#"{"statusLine": {"command": 1}}"#,
            "[]",
            r#"{"statusLine": {"command": "/x/tarmac statusline agy --forward 'unterminated # tarmac-app"}}"#,
        ] {
            settings(dir.path(), text);
            assert!(
                matches!(
                    AgyStatusLine.plan(dir.path(), Operation::Install, Some(BASE)),
                    Err(ConfigError::Invalid(_))
                ),
                "{text}"
            );
        }

        settings(dir.path(), "{}");
        for base in ["/opt/tarmac/tarmac hook agy", "/opt/other statusline agy"] {
            assert!(
                AgyStatusLine
                    .plan(dir.path(), Operation::Install, Some(base))
                    .is_err(),
                "{base}"
            );
        }
        assert!(matches!(
            AgyStatusLine.plan(dir.path(), Operation::Install, None),
            Err(ConfigError::CommandRequired)
        ));
        // Nothing Tarmac owns: uninstall plans no change and writes nothing.
        let file = settings(dir.path(), r#"{"statusLine": {"command": "echo"}}"#);
        let uninstall = AgyStatusLine
            .plan(dir.path(), Operation::Uninstall, None)
            .unwrap();
        assert!(uninstall.changes.is_empty());
        let applied = AgyStatusLine
            .apply(&uninstall, &dir.path().join("backups"))
            .unwrap();
        assert!(!applied.changed);
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            r#"{"statusLine": {"command": "echo"}}"#
        );
    }

    #[test]
    fn inspect_reports_an_enabled_marked_command_under_home() {
        let home = temp_dir();
        let env = AgentEnv::new(home.path(), home.path());
        let directory = AgyStatusLine.directory(&env);
        assert_eq!(directory, home.path().join(".gemini/antigravity-cli"));
        let missing = AgyStatusLine.inspect(&env, &[]);
        assert!(!missing.configured && missing.error.is_none());

        fs::create_dir_all(&directory).unwrap();
        let marked = format!("{BASE}{MARKER}");
        settings(
            &directory,
            &json!({"statusLine": {"command": marked}}).to_string(),
        );
        assert!(AgyStatusLine.inspect(&env, &[]).configured);
        settings(
            &directory,
            &json!({"statusLine": {"command": marked, "enabled": false}}).to_string(),
        );
        assert!(!AgyStatusLine.inspect(&env, &[]).configured);
        settings(&directory, "not json");
        assert!(AgyStatusLine.inspect(&env, &[]).error.is_some());
    }

    #[test]
    fn apply_refuses_a_file_changed_since_the_plan() {
        let dir = temp_dir();
        let file = settings(dir.path(), "{}");
        let plan = install(dir.path(), BASE);
        fs::write(&file, r#"{"model": "edited"}"#).unwrap();
        assert!(matches!(
            AgyStatusLine.apply(&plan, &dir.path().join("backups")),
            Err(ConfigError::Changed)
        ));
        assert_eq!(fs::read_to_string(&file).unwrap(), r#"{"model": "edited"}"#);
    }
}
