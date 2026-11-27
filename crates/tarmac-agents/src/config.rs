//! Hook configuration plans shared by the adapters (v3 `packages/cli/src/config.ts`): plan →
//! show → apply with a backup → remove. Tarmac only adds and removes entries whose command ends
//! with [`MARKER`]; everything else in the user's file is kept.

use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tarmac_proto::Provider;
use tarmac_sys::files;

use crate::AgentEnv;

/// Suffix of every hook command Tarmac installs; uninstall removes exactly these.
pub const MARKER: &str = " # tarmac-app";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Install,
    Uninstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Add,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub event: String,
    pub command: String,
    pub action: Action,
}

/// A reviewable plan (v3 `ConfigPlan`): what will change in which file, and the file's hash when
/// planned. Applying refuses when the file changed since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub version: u32,
    pub provider: Provider,
    pub operation: Operation,
    pub directory: PathBuf,
    pub target: PathBuf,
    /// SHA-256 hex of the file when planned; `None` when it did not exist.
    pub before_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub changes: Vec<Change>,
    /// The agent must trust the new hooks itself before they run (Codex).
    pub requires_agent_trust: bool,
}

pub const PLAN_VERSION: u32 = 1;

impl Plan {
    /// Marked commands this plan removes that differ from the one it adds: entries an older
    /// Tarmac installed (another install path, or the v3 forms that went through Electron or
    /// `tarmac-native.exe`). A non-empty result on an install plan is what the App's upgrade card
    /// offers to rewrite to the fixed `<install dir>/tarmac` command.
    pub fn replaced_commands(&self) -> Vec<&str> {
        let added: Vec<&str> = self
            .changes
            .iter()
            .filter(|change| change.action == Action::Add)
            .map(|change| change.command.as_str())
            .collect();
        let mut replaced: Vec<&str> = Vec::new();
        for change in &self.changes {
            let command = change.command.as_str();
            if change.action == Action::Remove
                && !added.contains(&command)
                && !replaced.contains(&command)
            {
                replaced.push(command);
            }
        }
        replaced
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub target: PathBuf,
    pub changed: bool,
    /// Copy of the previous file, when there was one and it changed.
    pub backup: Option<PathBuf>,
}

/// What the on-disk configuration says (v3 `HookConfigInspection`). Finding an owned command is
/// not proof of trust, policy eligibility or actual delivery.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inspection {
    pub configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("--dir must be an explicit absolute directory")]
    RelativeDirectory,
    #[error("configuration must be a regular file")]
    NotRegularFile,
    #[error("{0}")]
    Invalid(String),
    #[error("a single-line hook command is required")]
    CommandRequired,
    #[error("the configuration file does not exist; Tarmac does not create it")]
    Missing,
    #[error("invalid configuration plan")]
    InvalidPlan,
    #[error("configuration directory cannot contain symlinks")]
    Symlink,
    #[error("configuration changed since plan; generate a new plan")]
    Changed,
    #[error("configuration plan changes do not match")]
    PlanMismatch,
    #[error("configuration changed while applying plan; target left unchanged")]
    ChangedWhileApplying,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// One agent's hook configuration.
pub trait HookConfig: Sync {
    /// The configuration directory for this environment (for example `CLAUDE_CONFIG_DIR` or
    /// `~/.claude`); plans may also name another absolute directory.
    fn directory(&self, env: &AgentEnv) -> PathBuf;

    /// Plans an install or uninstall in `directory`. `command` is the base hook command (for
    /// example `'/opt/tarmac/tarmac' hook claude`), required for install.
    fn plan(
        &self,
        directory: &Path,
        operation: Operation,
        command: Option<&str>,
    ) -> Result<Plan, ConfigError>;

    /// Applies a plan made by [`HookConfig::plan`]; the previous file is copied to `backup_dir`.
    fn apply(&self, plan: &Plan, backup_dir: &Path) -> Result<Applied, ConfigError>;

    /// Reads, never writes, the configuration that the agent started with `args` would load.
    fn inspect(&self, env: &AgentEnv, args: &[String]) -> Inspection;
}

pub fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A single-line, non-empty command with the marker appended.
pub fn marked_command(command: Option<&str>) -> Result<String, ConfigError> {
    match command {
        Some(command) if !command.trim().is_empty() && !command.contains(['\n', '\r', '\0']) => {
            Ok(format!("{command}{MARKER}"))
        }
        _ => Err(ConfigError::CommandRequired),
    }
}

/// An existing configuration file: its text and permissions.
#[derive(Debug, Clone)]
pub struct Existing {
    pub text: String,
    pub permissions: Permissions,
}

/// Reads `target` when it is a regular file (not a symlink); `None` when it does not exist.
pub fn read_existing(target: &Path) -> Result<Option<Existing>, ConfigError> {
    match fs::symlink_metadata(target) {
        Ok(info) if info.is_file() => Ok(Some(Existing {
            text: fs::read_to_string(target)?,
            permissions: info.permissions(),
        })),
        Ok(_) => Err(ConfigError::NotRegularFile),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Checks the plan's own consistency before anything is read for it.
pub fn check_plan(plan: &Plan, provider: Provider, target: &Path) -> Result<(), ConfigError> {
    if plan.version != PLAN_VERSION
        || plan.provider != provider
        || !plan.directory.is_absolute()
        || plan.target != target
    {
        return Err(ConfigError::InvalidPlan);
    }
    Ok(())
}

/// Writes `content` over `plan.target` when the file still has `plan.before_hash`: the directory
/// is created (0700) and must not involve symlinks, the old file is backed up, a temporary file in
/// the same directory is written and fsynced, the hash is checked again and the temporary file is
/// renamed over the target. A new file is 0600; an existing one keeps its permissions.
pub fn write_checked(
    plan: &Plan,
    content: &str,
    backup_dir: &Path,
) -> Result<Applied, ConfigError> {
    files::create_private_dir_all(&plan.directory)?;
    if !files::resolves_to_itself(&plan.directory)? {
        return Err(ConfigError::Symlink);
    }
    let current = read_existing(&plan.target)?;
    if current.as_ref().map(|existing| sha256_hex(&existing.text)) != plan.before_hash {
        return Err(ConfigError::Changed);
    }
    let backup = match &current {
        Some(existing) => Some(back_up(&plan.target, existing, backup_dir)?),
        None => None,
    };
    let temporary = plan.directory.join(format!(
        ".tarmac-config-{}-{}.tmp",
        std::process::id(),
        nanos()
    ));
    let result = (|| -> Result<(), ConfigError> {
        let mut file = files::create_new_private(&temporary)?;
        if let Some(existing) = &current {
            file.set_permissions(existing.permissions.clone())?;
        }
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        let latest = read_existing(&plan.target)?;
        if latest.map(|existing| sha256_hex(&existing.text)) != plan.before_hash {
            return Err(ConfigError::ChangedWhileApplying);
        }
        fs::rename(&temporary, &plan.target)?;
        files::sync_directory(&plan.directory)?;
        Ok(())
    })();
    let _ = fs::remove_file(&temporary);
    result?;
    Ok(Applied {
        target: plan.target.clone(),
        changed: true,
        backup,
    })
}

fn back_up(target: &Path, existing: &Existing, backup_dir: &Path) -> Result<PathBuf, ConfigError> {
    files::create_private_dir_all(backup_dir)?;
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stamp = nanos();
    for attempt in 0..100u32 {
        let suffix = if attempt == 0 {
            String::new()
        } else {
            format!("-{attempt}")
        };
        let backup = backup_dir.join(format!("{name}.{stamp}{suffix}.bak"));
        match files::create_new_private(&backup) {
            Ok(mut file) => {
                file.write_all(existing.text.as_bytes())?;
                file.sync_all()?;
                return Ok(backup);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists).into())
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// The JSON hooks layout Claude and Codex share:
/// `{"hooks": {"<event>": [{"hooks": [{"type": "command", "command": "…", "timeout": 1}]}]}}`.
pub mod json_hooks {
    use super::*;

    /// A handler Tarmac installed.
    pub fn owned(handler: &Value) -> bool {
        handler.get("type").and_then(Value::as_str) == Some("command")
            && handler
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| command.ends_with(MARKER))
    }

    /// Parses an existing file: a JSON object whose `hooks`, when present, is an object.
    pub fn parse(text: &str) -> Result<Map<String, Value>, ConfigError> {
        let Ok(Value::Object(data)) = serde_json::from_str::<Value>(text) else {
            return Err(ConfigError::Invalid(
                "configuration must be a JSON object".into(),
            ));
        };
        if data.get("hooks").is_some_and(|hooks| !hooks.is_object()) {
            return Err(ConfigError::Invalid("hooks must be an object".into()));
        }
        Ok(data)
    }

    /// Removes every owned handler (dropping groups and events left empty) and, for install, adds
    /// one group with `marked` per event, in `events` order (v3 `transform`).
    pub fn transform(
        data: &Map<String, Value>,
        events: &[&str],
        operation: Operation,
        marked: Option<&str>,
    ) -> Result<(Map<String, Value>, Vec<Change>), ConfigError> {
        // Keys keep their order (serde_json `preserve_order`): the user's file is edited in place,
        // as v3 did with a cloned object, never re-sorted.
        let mut next = data.clone();
        let Value::Object(hooks) = next
            .entry("hooks")
            .or_insert_with(|| Value::Object(Map::new()))
        else {
            return Err(ConfigError::Invalid("hooks must be an object".into()));
        };
        let mut changes = Vec::new();
        let names: Vec<String> = hooks.keys().cloned().collect();
        for event in names {
            let Some(Value::Array(groups)) = hooks.get_mut(&event) else {
                return Err(ConfigError::Invalid(
                    "hook event must contain an array".into(),
                ));
            };
            let groups = std::mem::take(groups);
            let mut kept = Vec::new();
            for group in groups {
                let Some(handlers) = group.get("hooks").and_then(Value::as_array) else {
                    return Err(ConfigError::Invalid(
                        "hook group must contain a hooks array".into(),
                    ));
                };
                let mut removed = false;
                let remaining: Vec<Value> = handlers
                    .iter()
                    .filter(|handler| {
                        if !owned(handler) {
                            return true;
                        }
                        removed = true;
                        let command = handler["command"].as_str().unwrap_or_default().to_owned();
                        changes.push(Change {
                            event: event.clone(),
                            command,
                            action: Action::Remove,
                        });
                        false
                    })
                    .cloned()
                    .collect();
                if !removed {
                    kept.push(group);
                } else if !remaining.is_empty() {
                    let mut group = group;
                    group["hooks"] = Value::Array(remaining);
                    kept.push(group);
                }
            }
            if kept.is_empty() {
                hooks.shift_remove(&event);
            } else {
                hooks.insert(event, Value::Array(kept));
            }
        }
        if operation == Operation::Install {
            let marked = marked.ok_or(ConfigError::CommandRequired)?;
            for &event in events {
                let group = serde_json::json!({"hooks": [{"type": "command", "command": marked, "timeout": 1}]});
                match hooks.get_mut(event) {
                    Some(Value::Array(groups)) => groups.push(group),
                    _ => {
                        hooks.insert(event.to_owned(), Value::Array(vec![group]));
                    }
                }
                changes.push(Change {
                    event: event.to_owned(),
                    command: marked.to_owned(),
                    action: Action::Add,
                });
            }
        }
        if hooks.is_empty() {
            next.shift_remove("hooks");
        }
        Ok((next, changes))
    }

    /// The file text Tarmac writes: two-space JSON and a final newline, as v3 did.
    pub fn render(data: &Map<String, Value>) -> String {
        let mut text = serde_json::to_string_pretty(data).unwrap_or_else(|_| "{}".into());
        text.push('\n');
        text
    }

    /// v3 `planConfig` for one JSON hooks file.
    pub fn plan(
        provider: Provider,
        events: &[&str],
        directory: &Path,
        file_name: &str,
        operation: Operation,
        command: Option<&str>,
        requires_agent_trust: bool,
    ) -> Result<Plan, ConfigError> {
        if !directory.is_absolute() {
            return Err(ConfigError::RelativeDirectory);
        }
        let target = directory.join(file_name);
        let existing = read_existing(&target)?;
        let data = existing
            .as_ref()
            .map(|existing| parse(&existing.text))
            .transpose()?
            .unwrap_or_default();
        let marked = match operation {
            Operation::Install => Some(marked_command(command)?),
            Operation::Uninstall => None,
        };
        let (_, changes) = transform(&data, events, operation, marked.as_deref())?;
        Ok(Plan {
            version: PLAN_VERSION,
            provider,
            operation,
            directory: directory.to_owned(),
            target,
            before_hash: existing.map(|existing| sha256_hex(&existing.text)),
            command: command.map(str::to_owned),
            changes,
            requires_agent_trust: requires_agent_trust && operation == Operation::Install,
        })
    }

    /// v3 `applyConfigPlan` for one JSON hooks file.
    pub fn apply(
        plan: &Plan,
        provider: Provider,
        events: &[&str],
        file_name: &str,
        backup_dir: &Path,
    ) -> Result<Applied, ConfigError> {
        check_plan(plan, provider, &plan.directory.join(file_name))?;
        let existing = read_existing(&plan.target)?;
        if existing.as_ref().map(|existing| sha256_hex(&existing.text)) != plan.before_hash {
            return Err(ConfigError::Changed);
        }
        let data = existing
            .as_ref()
            .map(|existing| parse(&existing.text))
            .transpose()?
            .unwrap_or_default();
        let marked = match plan.operation {
            Operation::Install => Some(marked_command(plan.command.as_deref())?),
            Operation::Uninstall => None,
        };
        let (next, changes) = transform(&data, events, plan.operation, marked.as_deref())?;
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
}

#[cfg(test)]
mod tests;
