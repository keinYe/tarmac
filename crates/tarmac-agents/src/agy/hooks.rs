//! Antigravity hook installation (v3 `packages/cli/src/agy-config.ts`) and inspection (the agy
//! branch of v3 `packages/cli/src/inspect.ts`).
//!
//! `hooks.json` maps hook names to event tables:
//! `{"<name>": {"<event>": [{"type": "command", "command": "…"}]}}`, where the tool events hold
//! matcher groups instead: `{"PostToolUse": [{"matcher": "*", "hooks": [handler]}]}`. Tarmac
//! writes its handlers under the `tarmac` name.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use tarmac_proto::Provider;

use crate::AgentEnv;
use crate::config::{
    Action, Applied, Change, ConfigError, HookConfig, Inspection, MARKER, Operation, PLAN_VERSION,
    Plan, check_plan, json_hooks::render, marked_command, read_existing, sha256_hex, write_checked,
};

/// The events Tarmac installs. PreToolUse is not among them (Antigravity has no permission event
/// and its PreToolUse contract requires a decision); older installs are cleaned up.
pub(super) const AGY_EVENTS: [&str; 5] = [
    "SessionStart",
    "PreInvocation",
    "PostInvocation",
    "Stop",
    "PostToolUse",
];

const FILE_NAME: &str = "hooks.json";
const HOOK_NAME: &str = "tarmac";
const MAX_SETTINGS_BYTES: u64 = 2 * 1024 * 1024;
const INSPECT_SCOPE: &str =
    "user/workspace JSON hooks only; plugin and sidecar layers are not inspected";

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct AgyHooks;

fn invalid(message: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(message.into())
}

fn parse(text: &str) -> Result<Map<String, Value>, ConfigError> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(data)) => Ok(data),
        _ => Err(invalid("configuration must be a JSON object")),
    }
}

/// A handler Tarmac installed: any object whose command ends with the marker.
fn marked(handler: &Value) -> Option<&str> {
    handler
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| command.ends_with(MARKER))
}

/// Removes every marked handler under every hook name (dropping a matcher group, event or hook
/// name only when that removal emptied it) and, for install, appends one handler per event under
/// `tarmac` (v3 `transformAgy`).
fn transform(
    data: &Map<String, Value>,
    operation: Operation,
    marked_command: Option<&str>,
) -> Result<(Map<String, Value>, Vec<Change>), ConfigError> {
    let mut next = data.clone();
    let mut changes = Vec::new();
    let names: Vec<String> = next.keys().cloned().collect();
    for name in names {
        let Some(Value::Object(config)) = next.get_mut(&name) else {
            continue;
        };
        let mut removed_any = false;
        let events: Vec<String> = config.keys().cloned().collect();
        for event in events {
            let Some(Value::Array(handlers)) = config.get(&event) else {
                continue;
            };
            let grouped = event == "PreToolUse" || event == "PostToolUse";
            let mut removed = false;
            let mut kept = Vec::new();
            let mut remove = |handler: &Value| match marked(handler) {
                Some(command) => {
                    removed = true;
                    changes.push(Change {
                        event: event.clone(),
                        command: command.to_owned(),
                        action: Action::Remove,
                    });
                    true
                }
                None => false,
            };
            for item in handlers {
                let Some(hooks) = item
                    .get("hooks")
                    .and_then(Value::as_array)
                    .filter(|_| grouped)
                else {
                    if grouped || !remove(item) {
                        kept.push(item.clone());
                    }
                    continue;
                };
                let remaining: Vec<Value> = hooks
                    .iter()
                    .filter(|&handler| !remove(handler))
                    .cloned()
                    .collect();
                if remaining.is_empty() && !hooks.is_empty() {
                    continue;
                }
                let mut group = item.clone();
                group["hooks"] = Value::Array(remaining);
                kept.push(group);
            }
            if !removed {
                continue;
            }
            removed_any = true;
            if kept.is_empty() {
                config.shift_remove(&event);
            } else {
                config.insert(event, Value::Array(kept));
            }
        }
        if removed_any && config.is_empty() {
            next.shift_remove(&name);
        }
    }

    if operation == Operation::Install {
        let command = marked_command.ok_or(ConfigError::CommandRequired)?;
        let tarmac = next
            .entry(HOOK_NAME)
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(tarmac) = tarmac else {
            return Err(invalid(r#"hook name "tarmac" must be an object"#));
        };
        for event in AGY_EVENTS {
            let handler = json!({"type": "command", "command": command, "timeout": 1});
            let entry = if event == "PostToolUse" {
                json!({"matcher": "*", "hooks": [handler]})
            } else {
                handler
            };
            match tarmac.get_mut(event) {
                Some(Value::Array(current)) => current.push(entry),
                Some(_) => return Err(invalid(format!("tarmac.{event} must be an array"))),
                None => {
                    tarmac.insert(event.to_owned(), Value::Array(vec![entry]));
                }
            }
            changes.push(Change {
                event: event.to_owned(),
                command: command.to_owned(),
                action: Action::Add,
            });
        }
    }
    Ok((next, changes))
}

fn load(target: &Path) -> Result<(Map<String, Value>, Option<String>), ConfigError> {
    let existing = read_existing(target)?;
    let data = existing
        .as_ref()
        .map(|existing| parse(&existing.text))
        .transpose()?
        .unwrap_or_default();
    Ok((data, existing.map(|existing| sha256_hex(&existing.text))))
}

fn marked_for(operation: Operation, command: Option<&str>) -> Result<Option<String>, ConfigError> {
    match operation {
        Operation::Install => marked_command(command).map(Some),
        Operation::Uninstall => Ok(None),
    }
}

/// The node.js error code v3 reported for a read failure.
fn code(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::PermissionDenied => "EACCES",
        _ => "READ_FAILED",
    }
}

/// Reads one optional settings file (v3 `readSource`): a missing file is `None`, anything else
/// that is not a JSON object of at most 2 MiB is an error naming the file, never its contents.
fn read_source(file: &Path) -> Result<Option<Map<String, Value>>, String> {
    let label = file.display();
    let mut handle = match File::open(file) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cannot read {label} ({})", code(&error))),
    };
    let info = handle
        .metadata()
        .map_err(|error| format!("Cannot read {label} ({})", code(&error)))?;
    if !info.is_file() {
        return Err(format!("Not a regular settings file: {label}"));
    }
    let mut bytes = Vec::new();
    (&mut handle)
        .take(MAX_SETTINGS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Cannot read {label} ({})", code(&error)))?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(format!("Settings exceed 2 MiB: {label}"));
    }
    match serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) {
        Ok(Value::Object(settings)) => Ok(Some(settings)),
        Ok(_) => Err(format!("Settings must be a JSON object: {label}")),
        Err(_) => Err(format!("Invalid JSON in {label}")),
    }
}

fn enabled_command(handler: &Value) -> bool {
    handler.get("type").and_then(Value::as_str) == Some("command")
        && marked(handler).is_some()
        && handler.get("disabled").and_then(Value::as_bool) != Some(true)
        && handler.get("enabled").and_then(Value::as_bool) != Some(false)
}

/// Whether an enabled hook name holds an enabled marked handler (v3 `ownsAgyHook`).
fn owns_hook(settings: &Map<String, Value>) -> bool {
    settings
        .values()
        .filter_map(Value::as_object)
        .filter(|config| config.get("enabled").and_then(Value::as_bool) != Some(false))
        .flat_map(|config| {
            config
                .iter()
                .filter(|(event, _)| event.as_str() != "enabled")
                .filter_map(|(_, handlers)| handlers.as_array())
                .flatten()
        })
        .filter(|item| item.is_object())
        .any(|item| {
            enabled_command(item)
                || item
                    .get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|hooks| hooks.iter().any(enabled_command))
        })
}

impl HookConfig for AgyHooks {
    /// `~/.gemini/config`. The undocumented `ANTIGRAVITY_GEMINI_DIR` is not followed: its meaning
    /// is unknown.
    fn directory(&self, env: &AgentEnv) -> PathBuf {
        env.home().join(".gemini").join("config")
    }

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
        let marked = marked_for(operation, command)?;
        let (_, changes) = transform(&data, operation, marked.as_deref())?;
        Ok(Plan {
            version: PLAN_VERSION,
            provider: Provider::Agy,
            operation,
            directory: directory.to_owned(),
            target,
            before_hash,
            command: command.map(str::to_owned),
            changes,
            requires_agent_trust: false,
        })
    }

    fn apply(&self, plan: &Plan, backup_dir: &Path) -> Result<Applied, ConfigError> {
        check_plan(plan, Provider::Agy, &plan.directory.join(FILE_NAME))?;
        let (data, before_hash) = load(&plan.target)?;
        if before_hash != plan.before_hash {
            return Err(ConfigError::Changed);
        }
        let marked = marked_for(plan.operation, plan.command.as_deref())?;
        let (next, changes) = transform(&data, plan.operation, marked.as_deref())?;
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

    /// The user file `~/.gemini/config/hooks.json` and the workspace file
    /// `<cwd>/.agents/hooks.json`; either one holding an enabled marked handler counts.
    fn inspect(&self, env: &AgentEnv, _args: &[String]) -> Inspection {
        let mut checked: Vec<PathBuf> = Vec::new();
        let report = |checked: &[PathBuf]| {
            let labels: Vec<String> = checked
                .iter()
                .map(|file| file.display().to_string())
                .collect();
            let labels = if labels.is_empty() {
                "none".to_owned()
            } else {
                labels.join(", ")
            };
            format!("{INSPECT_SCOPE}; checked: {labels}")
        };
        if !env.home.is_absolute() || !env.cwd.is_absolute() {
            return Inspection {
                configured: false,
                source: Some(report(&checked)),
                error: Some("homeDir and cwd must be absolute".into()),
            };
        }
        checked.push(self.directory(env).join(FILE_NAME));
        checked.push(env.cwd.join(".agents").join(FILE_NAME));
        let mut configured = false;
        for file in &checked {
            match read_source(file) {
                Ok(settings) => configured |= settings.as_ref().is_some_and(owns_hook),
                Err(error) => {
                    return Inspection {
                        configured: false,
                        source: Some(report(&checked)),
                        error: Some(error),
                    };
                }
            }
        }
        Inspection {
            configured,
            source: Some(report(&checked)),
            error: None,
        }
    }
}
