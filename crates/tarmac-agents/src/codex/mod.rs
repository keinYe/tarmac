//! Codex adapter: process recognition and `Codex · <profile>`, the npm launcher, JSON hooks in
//! `<CODEX_HOME>/hooks.json`, rollout usage and, for the shared `codex app-server` (where hooks
//! only work when the user runs `--no-daemon`), the rollout correlation and on-screen approval
//! recognition this module exports.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};
use tarmac_proto::Provider;
use tarmac_sys::process::ProcessEntry;

use crate::config::{self, Applied, ConfigError, HookConfig, Inspection, Operation, Plan};
use crate::{Agent, AgentEnv, Identity, Payload, UsageContext, hook};

mod rollout;
mod time;
mod usage;

pub(crate) use rollout::root_thread;
pub use rollout::{
    CodexRolloutTracker, RolloutActivity, RolloutBinding, RolloutFile, RolloutIndex, RolloutPrompt,
    RolloutRun, RolloutTurn, START_AFTER_MS, START_BEFORE_MS, SUBMIT_WINDOW_MS, TurnKind,
    bind_rollouts, is_rollout_path, parse_rollout_meta, parse_rollout_prompt, parse_rollout_turn,
    rollout_activity,
};
pub(crate) use time::parse_iso;
pub(crate) use usage::rollout_usage_counts;
pub use usage::{HookUsage, RolloutUsage};

/// The events Tarmac installs (v3 `config.ts`).
pub const EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PermissionRequest",
    "PreToolUse",
    "PostToolUse",
    "PreModelRequest",
    "PostModelRequest",
    "Stop",
    "Interrupt",
];
const HOOKS_FILE: &str = "hooks.json";
const MAX_SETTINGS_BYTES: usize = 2 * 1024 * 1024;
const INSPECTION_SCOPE: &str =
    "JSON hooks file only; TOML, project/plugin/managed layers and trust are not inspected";
/// Codex 0.169 approval overlay questions.
const APPROVAL_QUESTIONS: [&str; 4] = [
    "Would you like to run the following command?",
    "Would you like to make the following edits?",
    "Would you like to grant these permissions?",
    "Would you like to send input to the existing terminal?",
];

#[derive(Debug, Clone, Copy, Default)]
pub struct Codex;

/// The Codex home the rollout scan reads: an absolute `CODEX_HOME`, else `~/.codex` (v3
/// `session.ts`; hook configuration resolves a relative value against the working directory).
pub fn rollout_home(env: &AgentEnv) -> PathBuf {
    match env.var("CODEX_HOME") {
        Some(home) if Path::new(home).is_absolute() => PathBuf::from(home),
        _ => env.home.join(".codex"),
    }
}

fn base(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn node_name(command: &str) -> bool {
    let name = base(command);
    let rest = name.strip_prefix("node").unwrap_or("-");
    let rest = rest.strip_prefix("js").unwrap_or(rest);
    rest.bytes().all(|byte| byte.is_ascii_digit())
}

/// Node 24 can expose `MainThread` as the Linux comm; argv[0] must then name Node.
fn node_runtime(process: &ProcessEntry) -> bool {
    node_name(&process.command)
        || (base(&process.command) == "MainThread"
            && process
                .argv
                .as_ref()
                .and_then(|argv| argv.first())
                .is_some_and(|first| !first.is_empty() && node_name(first)))
}

/// The script Node runs: the first operand after Node's own options; none for `-e`/`-p`.
fn entry_script(argv: &[String]) -> Option<&str> {
    let mut index = 1;
    while let Some(arg) = argv.get(index) {
        match arg.as_str() {
            "-e" | "--eval" | "-p" | "--print" => return None,
            arg if arg.starts_with("--eval=") || arg.starts_with("--print=") => return None,
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader" => index += 1,
            "--" => return argv.get(index + 1).map(String::as_str),
            arg if arg.starts_with('-') => {}
            arg => return Some(arg),
        }
        index += 1;
    }
    None
}

/// `…/@openai/codex/bin/codex.js` (or without `bin/`).
fn launcher_script(script: &str) -> bool {
    let script = script.replace('\\', "/");
    ["@openai/codex/bin/codex.js", "@openai/codex/codex.js"]
        .iter()
        .any(|tail| {
            script == *tail
                || script
                    .strip_suffix(tail)
                    .is_some_and(|head| head.ends_with('/'))
        })
}

fn is_codex(process: &ProcessEntry) -> bool {
    // The actual executable is authoritative over a (possibly truncated) title: a Kimi binary is
    // never Codex, whatever its name says.
    if process.executable.as_deref().is_some_and(|file| {
        let name = base(file);
        let name = name
            .len()
            .checked_sub(4)
            .filter(|&at| name.is_char_boundary(at) && name[at..].eq_ignore_ascii_case(".exe"))
            .map_or(name, |at| &name[..at]);
        ["kimi", "kimi-cli", "kimi-code"].contains(&name)
    }) {
        return false;
    }
    if ["codex", "codex-ds", "codex-ark"].contains(&base(&process.command)) {
        return true;
    }
    node_runtime(process)
        && process
            .argv
            .as_deref()
            .and_then(entry_script)
            .is_some_and(launcher_script)
}

/// `-p`/`--profile` before `--`, the last one winning; else the alias's own profile.
fn profile(process: &ProcessEntry) -> Option<String> {
    let argv = process.argv.as_deref().unwrap_or_default();
    let mut profile: Option<String> = None;
    let mut index = 1;
    while let Some(arg) = argv.get(index) {
        match arg.as_str() {
            "--" => break,
            "-p" | "--profile" => {
                index += 1;
                if let Some(value) = argv
                    .get(index)
                    .filter(|value| !value.is_empty() && !value.starts_with('-'))
                {
                    profile = Some(value.clone());
                }
            }
            arg if arg.starts_with("--profile=") => {
                profile =
                    Some(arg["--profile=".len()..].to_owned()).filter(|value| !value.is_empty());
            }
            arg if arg.starts_with("-p")
                && arg.as_bytes().get(2).is_some_and(|&next| next != b'-') =>
            {
                profile = Some(arg[2..].to_owned());
            }
            // Values of other options, including values named -p.
            "-c"
            | "--config"
            | "-m"
            | "--model"
            | "-C"
            | "--cd"
            | "-i"
            | "--image"
            | "--remote"
            | "--remote-auth-token-env"
            | "--enable"
            | "--disable"
            | "-a"
            | "--ask-for-approval"
            | "-s"
            | "--sandbox"
            | "--add-dir" => index += 1,
            _ => {}
        }
        index += 1;
    }
    profile.or_else(|| match base(&process.command) {
        "codex-ds" => Some("deepseek".into()),
        "codex-ark" => Some("ark".into()),
        _ => None,
    })
}

/// `-m`/`--model` before `--`, the last one winning.
fn cli_model(process: &ProcessEntry) -> Option<String> {
    let argv = process.argv.as_deref()?;
    let mut model: Option<String> = None;
    let mut index = 1;
    while let Some(arg) = argv.get(index) {
        match arg.as_str() {
            "--" => break,
            "-m" | "--model" => {
                index += 1;
                if let Some(value) = argv
                    .get(index)
                    .filter(|value| !value.is_empty() && !value.starts_with('-'))
                {
                    model = Some(value.clone());
                }
            }
            arg if arg.starts_with("--model=") => {
                model = Some(arg["--model=".len()..].to_owned()).filter(|value| !value.is_empty());
            }
            arg if arg.starts_with("-m")
                && arg.as_bytes().get(2).is_some_and(|&next| next != b'-') =>
            {
                model = Some(arg[2..].to_owned());
            }
            "-c"
            | "--config"
            | "-p"
            | "--profile"
            | "-C"
            | "--cd"
            | "-i"
            | "--image"
            | "--remote"
            | "--remote-auth-token-env"
            | "--enable"
            | "--disable"
            | "-a"
            | "--ask-for-approval"
            | "-s"
            | "--sandbox"
            | "--add-dir" => index += 1,
            _ => {}
        }
        index += 1;
    }
    model
}

/// v3 `codexApprovalOnScreen`: one of the overlay's questions together with a `Yes,`/`No,`
/// option line among the last 20 non-empty lines. Model output that merely quotes a question is
/// not enough.
fn approval_on_screen(lines: &[&str]) -> bool {
    let lines: Vec<&str> = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();
    let tail = &lines[lines.len().saturating_sub(20)..];
    let question = tail.iter().any(|line| {
        APPROVAL_QUESTIONS
            .iter()
            .any(|question| line.contains(question))
    });
    question && tail.iter().any(|line| option_line(line))
}

/// `^(?:[›>❯▶]\s*)?(?:\d+[.)]\s*)?(?:Yes|No),\s`
fn option_line(line: &str) -> bool {
    let mut rest = line;
    if let Some(stripped) = rest.strip_prefix(['›', '>', '❯', '▶']) {
        rest = stripped.trim_start();
    }
    let numbered = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if numbered.len() < rest.len()
        && let Some(stripped) = numbered.strip_prefix(['.', ')'])
    {
        rest = stripped.trim_start();
    }
    rest.strip_prefix("Yes,")
        .or_else(|| rest.strip_prefix("No,"))
        .and_then(|after| after.chars().next())
        .is_some_and(char::is_whitespace)
}

/// `path.resolve`: removes `.` and resolves `..` lexically.
fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other),
        }
    }
    result
}

fn error_code(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::NotADirectory => "ENOTDIR",
        io::ErrorKind::IsADirectory => "EISDIR",
        _ => "READ_FAILED",
    }
}

/// v3 `readSource` for one optional JSON settings file: `None` when it does not exist.
fn read_settings(file: &Path, label: &str) -> Result<Option<Map<String, Value>>, String> {
    let cannot = |error: io::Error| format!("Cannot read {label} ({})", error_code(&error));
    let mut handle = match File::open(file) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(cannot(error)),
    };
    if !handle.metadata().map_err(cannot)?.is_file() {
        return Err(format!("Not a regular settings file: {label}"));
    }
    let mut bytes = Vec::new();
    (&mut handle)
        .take(MAX_SETTINGS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(cannot)?;
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(format!("Settings exceed 2 MiB: {label}"));
    }
    match serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) {
        Ok(Value::Object(settings)) => Ok(Some(settings)),
        Ok(_) => Err(format!("Settings must be a JSON object: {label}")),
        Err(_) => Err(format!("Invalid JSON in {label}")),
    }
}

/// v3 `ownsHook`: an enabled command handler ending with the marker in an enabled group.
fn owns_hook(settings: &Map<String, Value>, label: &str) -> Result<bool, String> {
    let Some(hooks) = settings.get("hooks") else {
        return Ok(false);
    };
    let Some(hooks) = hooks.as_object() else {
        return Err(format!("Invalid hooks object in {label}"));
    };
    let mut found = false;
    for groups in hooks.values() {
        let Some(groups) = groups.as_array() else {
            return Err(format!("Invalid hook event list in {label}"));
        };
        for group in groups {
            let Some(handlers) = group.get("hooks").and_then(Value::as_array) else {
                return Err(format!("Invalid hook group in {label}"));
            };
            let group_on = group.get("disabled") != Some(&Value::Bool(true))
                && group.get("enabled") != Some(&Value::Bool(false));
            for handler in handlers {
                if !handler.is_object() {
                    return Err(format!("Invalid hook handler in {label}"));
                }
                if config::json_hooks::owned(handler)
                    && handler.get("disabled") != Some(&Value::Bool(true))
                    && handler.get("enabled") != Some(&Value::Bool(false))
                    && group_on
                {
                    found = true;
                }
            }
        }
    }
    Ok(found)
}

impl HookConfig for Codex {
    /// `CODEX_HOME` resolved against the working directory, else `~/.codex`.
    fn directory(&self, env: &AgentEnv) -> PathBuf {
        normalize(&env.dir("CODEX_HOME", ".codex"))
    }

    fn plan(
        &self,
        directory: &Path,
        operation: Operation,
        command: Option<&str>,
    ) -> Result<Plan, ConfigError> {
        // New or changed hook definitions run only after the user reviews them in Codex `/hooks`.
        config::json_hooks::plan(
            Provider::Codex,
            EVENTS,
            directory,
            HOOKS_FILE,
            operation,
            command,
            true,
        )
    }

    fn apply(&self, plan: &Plan, backup_dir: &Path) -> Result<Applied, ConfigError> {
        config::json_hooks::apply(plan, Provider::Codex, EVENTS, HOOKS_FILE, backup_dir)
    }

    /// Only the JSON hooks file; TOML hooks, project, plugin and managed layers and trust are not
    /// inspected, so `configured` is no proof of delivery.
    fn inspect(&self, env: &AgentEnv, _args: &[String]) -> Inspection {
        let failed = |source: String, error: String| Inspection {
            configured: false,
            source: Some(source),
            error: Some(error),
        };
        if !env.home.is_absolute() || !env.cwd.is_absolute() {
            return failed(
                format!("{INSPECTION_SCOPE}; checked: none"),
                "homeDir and cwd must be absolute".into(),
            );
        }
        let file = self.directory(env).join(HOOKS_FILE);
        let label = file.display().to_string();
        let source = format!("{INSPECTION_SCOPE}; checked: {label}");
        let configured = read_settings(&file, &label).and_then(|settings| {
            settings.map_or(Ok(false), |settings| owns_hook(&settings, &label))
        });
        match configured {
            Ok(configured) => Inspection {
                configured,
                source: Some(source),
                error: None,
            },
            Err(error) => failed(source, error),
        }
    }
}

impl Agent for Codex {
    fn provider(&self) -> Provider {
        Provider::Codex
    }

    /// The native binary and its `codex-ds`/`codex-ark` aliases, or Node running the npm
    /// launcher. A launcher's unwrapped native child inherits the launcher's profile in v3; the
    /// caller asks `identify` of the launcher for it.
    fn identify(&self, process: &ProcessEntry) -> Option<Identity> {
        is_codex(process).then(|| Identity {
            provider: Provider::Codex,
            profile: profile(process),
        })
    }

    /// The npm launcher stays alive while its native child owns the rollout and runs the hooks;
    /// only this exact launcher shape is unwrapped.
    fn unwraps_to(&self, launcher: &ProcessEntry, child: &ProcessEntry) -> bool {
        child.ppid == launcher.pid
            && node_runtime(launcher)
            && is_codex(launcher)
            && base(&child.command) == "codex"
    }

    fn is_hook_ancestor(&self, process: &ProcessEntry) -> bool {
        matches!(
            base(&process.command).to_lowercase().as_str(),
            "codex" | "codex-cli"
        )
    }

    fn hook_payload(
        &self,
        stdin: &[u8],
        status_line: bool,
    ) -> Result<Payload, hook::InvalidPayload> {
        hook::plain_payload(stdin, status_line)
    }

    fn hooks(&self) -> Option<&dyn HookConfig> {
        Some(self)
    }

    /// The rollout tied to this run: an open file handle (`--no-daemon`) or the shared-mode
    /// binding, never one chosen by working directory or recency.
    fn usage_reader(&self, ctx: &UsageContext<'_>) -> Option<Box<dyn crate::usage::UsageReader>> {
        let record = ctx.record?;
        let reader = RolloutUsage::new(record, ctx.agent_run_id, ctx.agent_session_id).ok()?;
        Some(Box::new(reader))
    }

    fn approval_on_screen(&self, lines: &[&str]) -> bool {
        approval_on_screen(lines)
    }

    fn process_model(&self, process: &ProcessEntry) -> Option<String> {
        is_codex(process).then(|| cli_model(process)).flatten()
    }

    fn resume_command(&self, agent_session_id: &str, profile: Option<&str>) -> Option<Vec<String>> {
        if !crate::is_safe_resume_token(agent_session_id) {
            return None;
        }
        let mut argv = vec!["codex".to_owned()];
        if let Some(profile) = profile {
            if !crate::is_safe_resume_token(profile) {
                return None;
            }
            argv.push("-p".to_owned());
            argv.push(profile.to_owned());
        }
        argv.push("resume".to_owned());
        argv.push(agent_session_id.to_owned());
        Some(argv)
    }
}

#[cfg(test)]
mod tests;
