//! Claude Code hooks in `settings.json` (v3 `config.ts` and the Claude branch of `inspect.ts`).

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use tarmac_proto::Provider;

use super::{config_dir, resolve};
use crate::AgentEnv;
use crate::config::{
    Applied, ConfigError, HookConfig, Inspection, MARKER, Operation, Plan, json_hooks,
};

/// The hook events Tarmac installs, in installation order.
pub const EVENTS: [&str; 10] = [
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PermissionRequest",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "Notification",
    "Stop",
    "StopFailure",
];

const FILE_NAME: &str = "settings.json";
const MAX_SETTINGS_BYTES: u64 = 2 * 1024 * 1024;
const SCOPE: &str = "user/current-directory/explicit JSON only; ancestor/worktree/managed/plugin \
                     layers and trust are not inspected";

#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeHooks;

impl HookConfig for ClaudeHooks {
    fn directory(&self, env: &AgentEnv) -> PathBuf {
        config_dir(env)
    }

    fn plan(
        &self,
        directory: &Path,
        operation: Operation,
        command: Option<&str>,
    ) -> Result<Plan, ConfigError> {
        json_hooks::plan(
            Provider::Claude,
            &EVENTS,
            directory,
            FILE_NAME,
            operation,
            command,
            false,
        )
    }

    fn apply(&self, plan: &Plan, backup_dir: &Path) -> Result<Applied, ConfigError> {
        json_hooks::apply(plan, Provider::Claude, &EVENTS, FILE_NAME, backup_dir)
    }

    fn inspect(&self, env: &AgentEnv, args: &[String]) -> Inspection {
        let mut sources = Vec::new();
        let result = inspect(env, args, &mut sources);
        let labels: Vec<&str> = sources.iter().map(|source| source.label.as_str()).collect();
        let checked = if labels.is_empty() {
            "none".to_owned()
        } else {
            labels.join(", ")
        };
        let source = Some(format!("{SCOPE}; checked: {checked}"));
        match result {
            Ok(configured) => Inspection {
                configured,
                source,
                error: None,
            },
            Err(error) => Inspection {
                configured: false,
                source,
                error: Some(error),
            },
        }
    }
}

/// One settings layer Claude would load.
struct Source {
    label: String,
    kind: Kind,
}

enum Kind {
    File { path: PathBuf, required: bool },
    Inline(String),
}

impl Source {
    fn file(path: PathBuf, required: bool) -> Self {
        Self {
            label: path.display().to_string(),
            kind: Kind::File { path, required },
        }
    }
}

/// Whether an owned, enabled hook is found and hooks are not disabled; `Err` carries the reason
/// the configuration cannot be judged (never the file's contents).
fn inspect(env: &AgentEnv, args: &[String], sources: &mut Vec<Source>) -> Result<bool, String> {
    if !env.home.is_absolute() || !env.cwd.is_absolute() {
        return Err("homeDir and cwd must be absolute".into());
    }
    let directory = config_dir(env);
    let selections = flags(args, "--setting-sources")?;
    let selection = selections
        .last()
        .map_or("user,project,local", String::as_str);
    let selected: Vec<&str> = selection
        .split(',')
        .filter(|value| !value.is_empty())
        .collect();
    if selected
        .iter()
        .any(|value| !["user", "project", "local"].contains(value))
    {
        return Err("Unsupported --setting-sources value".into());
    }
    if selected.contains(&"user") {
        sources.push(Source::file(directory.join(FILE_NAME), false));
    }
    if selected.contains(&"project") {
        sources.push(Source::file(
            resolve(&env.cwd, ".claude/settings.json"),
            false,
        ));
    }
    if selected.contains(&"local") {
        sources.push(Source::file(
            resolve(&env.cwd, ".claude/settings.local.json"),
            false,
        ));
    }
    let extra = flags(args, "--settings")?;
    if extra.len() > 1 {
        return Err("Multiple --settings arguments require runtime verification".into());
    }
    for value in extra {
        if value.trim_start().starts_with(['[', '{']) {
            sources.push(Source {
                label: "--settings (inline JSON)".into(),
                kind: Kind::Inline(value),
            });
        } else {
            sources.push(Source::file(resolve(&env.cwd, &value), true));
        }
    }
    let mut found = false;
    let mut disabled = false;
    for source in sources.iter() {
        let Some(settings) = read_source(source)? else {
            continue;
        };
        found = owns_hook(&settings, &source.label)? || found;
        match settings.get("disableAllHooks") {
            None => {}
            Some(Value::Bool(value)) => disabled = *value,
            Some(_) => return Err(format!("Invalid disableAllHooks in {}", source.label)),
        }
        if settings.get("allowManagedHooksOnly") == Some(&Value::Bool(true)) {
            return Err(format!(
                "allowManagedHooksOnly observed in {}; cannot establish local hook eligibility",
                source.label
            ));
        }
    }
    let options = args.split(|arg| arg == "--").next().unwrap_or_default();
    let enabled = |name: &str| {
        env.vars
            .get(name)
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    };
    let safe_mode =
        options.iter().any(|arg| arg == "--safe-mode") || enabled("CLAUDE_CODE_SAFE_MODE");
    let bare_mode = options.iter().any(|arg| arg == "--bare") || enabled("CLAUDE_CODE_SIMPLE");
    if bare_mode {
        return Err(
            "Bare mode skips hook discovery; explicit-hook eligibility requires runtime \
             verification"
                .into(),
        );
    }
    if safe_mode {
        return Err("Custom hooks disabled by safe mode".into());
    }
    if disabled {
        return Err("Custom hooks disabled by disableAllHooks".into());
    }
    Ok(found)
}

/// Every value of `name` before `--`, as `name value` or `name=value`.
fn flags(args: &[String], name: &str) -> Result<Vec<String>, String> {
    let prefix = format!("{name}=");
    let mut values = Vec::new();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--" {
            break;
        }
        if arg == name {
            index += 1;
            match args.get(index) {
                Some(value) if !value.starts_with("--") => values.push(value.clone()),
                _ => return Err(format!("Missing value for {name}")),
            }
        } else if let Some(value) = arg.strip_prefix(&prefix) {
            values.push(value.to_owned());
        }
        index += 1;
    }
    Ok(values)
}

/// A settings object; `None` for an optional file that does not exist.
fn read_source(source: &Source) -> Result<Option<Map<String, Value>>, String> {
    let label = &source.label;
    let bytes = match &source.kind {
        Kind::Inline(text) => text.as_bytes().to_vec(),
        Kind::File { path, required } => {
            let cannot = |error: io::Error| format!("Cannot read {label} ({})", error_code(&error));
            match fs::metadata(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound && !required => {
                    return Ok(None);
                }
                Err(error) => return Err(cannot(error)),
                Ok(info) if !info.is_file() => {
                    return Err(format!("Not a regular settings file: {label}"));
                }
                Ok(_) => {}
            }
            let mut bytes = Vec::new();
            File::open(path)
                .and_then(|file| file.take(MAX_SETTINGS_BYTES + 1).read_to_end(&mut bytes))
                .map_err(cannot)?;
            bytes
        }
    };
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(format!("Settings exceed 2 MiB: {label}"));
    }
    match serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) {
        Ok(Value::Object(settings)) => Ok(Some(settings)),
        Ok(_) => Err(format!("Settings must be a JSON object: {label}")),
        Err(_) => Err(format!("Invalid JSON in {label}")),
    }
}

/// Whether the settings hold an enabled command hook Tarmac installed; a malformed layout is an
/// error rather than "not configured".
fn owns_hook(settings: &Map<String, Value>, label: &str) -> Result<bool, String> {
    let Some(hooks) = settings.get("hooks") else {
        return Ok(false);
    };
    let Some(hooks) = hooks.as_object() else {
        return Err(format!("Invalid hooks object in {label}"));
    };
    let on = |item: &Map<String, Value>| {
        item.get("disabled") != Some(&Value::Bool(true))
            && item.get("enabled") != Some(&Value::Bool(false))
    };
    let mut found = false;
    for groups in hooks.values() {
        let Some(groups) = groups.as_array() else {
            return Err(format!("Invalid hook event list in {label}"));
        };
        for group in groups {
            let Some((group, handlers)) = group
                .as_object()
                .and_then(|group| Some((group, group.get("hooks")?.as_array()?)))
            else {
                return Err(format!("Invalid hook group in {label}"));
            };
            for handler in handlers {
                let Some(handler) = handler.as_object() else {
                    return Err(format!("Invalid hook handler in {label}"));
                };
                if handler.get("type").and_then(Value::as_str) == Some("command")
                    && handler
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(|command| command.ends_with(MARKER))
                    && on(handler)
                    && on(group)
                {
                    found = true;
                }
            }
        }
    }
    Ok(found)
}

/// The Node error code v3 reported for a failed read.
fn error_code(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::IsADirectory => "EISDIR",
        io::ErrorKind::NotADirectory => "ENOTDIR",
        _ => "READ_FAILED",
    }
}
