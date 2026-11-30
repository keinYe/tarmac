//! Kimi Code adapter (v3 `process.ts`, `hook.ts`, `kimi-config.ts`, `kimi-usage.ts`,
//! `kimi-quota.ts` and the Kimi branch of `usage.ts`).
//!
//! Kimi-only APIs: [`kimi_home`], [`config_snippet`], [`transcript`], [`WireReader`] and the plan
//! quota [`KimiQuota`] (the one credential exception, see docs/app-hooks-usage.md "凭据").

mod hooks;
mod quota;
mod wire;

use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use tarmac_proto::Provider;
use tarmac_sys::process::ProcessEntry;

use crate::usage::UsageReader;
use crate::{Agent, AgentEnv, Identity, Payload, UsageContext, config::HookConfig, hook};

pub use hooks::{KimiHooks, config_snippet};
pub use quota::{KimiQuota, QUOTA_BASES, QUOTA_MAX_AGE_MS, QUOTA_REFRESH_MS, parse_quota};
pub(crate) use wire::wire_usage;
pub use wire::{WireReader, transcript};

#[derive(Debug, Clone, Copy, Default)]
pub struct Kimi;

const NATIVE_NAMES: [&str; 3] = ["kimi", "kimi-cli", "kimi-code"];
const SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Kimi's data directory as the agent itself resolves it from its launch environment:
/// `KIMI_CODE_HOME` (relative to the agent's working directory) or `~/.kimi-code`.
pub fn kimi_home(env: &AgentEnv) -> PathBuf {
    normalize(&env.dir("KIMI_CODE_HOME", ".kimi-code"))
}

/// Lexical `.`/`..` resolution, as v3 `path.resolve` did; symlinks are not followed.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The last path segment, splitting at both separators.
fn base(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn ends_with_segment(path: &str, tail: &str) -> bool {
    path == tail
        || path
            .strip_suffix(tail)
            .is_some_and(|head| head.ends_with(['/', '\\']))
}

fn python_name(command: &str) -> bool {
    let Some(version) = base(command).strip_prefix("python") else {
        return false;
    };
    if version.is_empty() {
        return true;
    }
    let (major, minor) = match version.split_once('.') {
        Some((major, minor)) => (major, Some(minor)),
        None => (version, None),
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    digits(major) && minor.is_none_or(digits)
}

fn node_name(command: &str) -> bool {
    let Some(rest) = base(command).strip_prefix("node") else {
        return false;
    };
    let rest = rest.strip_prefix("js").unwrap_or(rest);
    rest.bytes().all(|b| b.is_ascii_digit())
}

/// Node 24 can expose `MainThread` as the Linux comm; only a verified argv[0] makes it Node.
fn is_node_runtime(process: &ProcessEntry) -> bool {
    node_name(&process.command)
        || (base(&process.command) == "MainThread"
            && process
                .argv
                .as_ref()
                .and_then(|argv| argv.first())
                .is_some_and(|first| node_name(first)))
}

/// The script Node runs (v3 `entryScript`); `None` for `-e`/`-p` code.
fn entry_script(argv: &[String]) -> Option<&str> {
    let mut index = 1;
    while index < argv.len() {
        let arg = argv[index].as_str();
        if matches!(arg, "-e" | "--eval" | "-p" | "--print")
            || arg.starts_with("--eval=")
            || arg.starts_with("--print=")
        {
            return None;
        }
        if matches!(
            arg,
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader"
        ) {
            index += 2;
            continue;
        }
        if arg == "--" {
            return argv.get(index + 1).map(String::as_str);
        }
        if !arg.starts_with('-') {
            return Some(arg);
        }
        index += 1;
    }
    None
}

fn python_kimi_script(script: &str) -> bool {
    [
        "kimi",
        "kimi-cli",
        "kimi_cli/__main__.py",
        "kimi_cli\\__main__.py",
    ]
    .iter()
    .any(|tail| ends_with_segment(script, tail))
}

/// The legacy Python CLI: `python -m kimi_cli` or a script named `kimi`, `kimi-cli` or
/// `kimi_cli/__main__.py`.
fn python_kimi(argv: &[String]) -> bool {
    let mut index = 1;
    while index < argv.len() {
        let arg = argv[index].as_str();
        if arg.starts_with("-c") {
            return false;
        }
        if arg == "-m" {
            return argv
                .get(index + 1)
                .is_some_and(|module| matches!(module.as_str(), "kimi_cli" | "kimi_cli.__main__"));
        }
        if arg == "-W" || arg == "-X" {
            index += 2;
            continue;
        }
        if arg == "--" {
            return argv
                .get(index + 1)
                .is_some_and(|script| python_kimi_script(script));
        }
        if !arg.starts_with('-') {
            return python_kimi_script(arg);
        }
        index += 1;
    }
    false
}

fn is_kimi(process: &ProcessEntry) -> bool {
    // Bun can truncate both comm and argv[0] (observed `kimi-cod`); the actual executable is
    // authoritative, a title prefix alone is not.
    if let Some(executable) = &process.executable {
        let name = base(executable);
        let stem = match name.len().checked_sub(4) {
            Some(cut) if name.is_char_boundary(cut) && name[cut..].eq_ignore_ascii_case(".exe") => {
                &name[..cut]
            }
            _ => name,
        };
        if NATIVE_NAMES.contains(&stem) {
            return true;
        }
    }
    if NATIVE_NAMES.contains(&base(&process.command)) {
        return true;
    }
    if python_name(&process.command) {
        return process.argv.as_deref().is_some_and(python_kimi);
    }
    if !is_node_runtime(process) {
        return false;
    }
    let Some(script) = process.argv.as_deref().and_then(entry_script) else {
        return false;
    };
    let script = script.replace('\\', "/");
    ends_with_segment(&script, "@moonshot-ai/kimi-code/dist/main.mjs")
}

/// v3 `normalizeHookPayload` for Kimi: content parts become one prompt string, the numeric
/// `turn_id` a decimal string, and `tool_call_id` the `tool_use_id` other agents send.
fn normalize_payload(payload: &mut Payload) -> Result<(), hook::InvalidPayload> {
    if let Some(Value::Array(parts)) = payload.get("prompt") {
        let mut texts = Vec::with_capacity(parts.len());
        for part in parts {
            let Some(kind) = part.get("type").and_then(Value::as_str) else {
                return Err(hook::InvalidPayload);
            };
            if kind != "text" {
                texts.push("[附件]");
                continue;
            }
            texts.push(
                part.get("text")
                    .and_then(Value::as_str)
                    .ok_or(hook::InvalidPayload)?,
            );
        }
        let prompt = texts.join(" ");
        payload.insert("prompt".into(), prompt.into());
    }
    if let Some(Value::Number(number)) = payload.get("turn_id") {
        // Any safe non-negative integer, including the float spelling `3.0` JavaScript accepted.
        let turn = number
            .as_u64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|value| value.fract() == 0.0 && *value >= 0.0)
                    .map(|value| value as u64)
            })
            .filter(|turn| *turn <= SAFE_INTEGER)
            .ok_or(hook::InvalidPayload)?;
        payload.insert("turn_id".into(), turn.to_string().into());
    }
    if let Some(id) = payload
        .get("tool_call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    {
        if payload
            .get("tool_use_id")
            .is_some_and(|existing| existing.as_str() != Some(id.as_str()))
        {
            return Err(hook::InvalidPayload);
        }
        payload.insert("tool_use_id".into(), id.into());
    }
    Ok(())
}

impl Agent for Kimi {
    fn provider(&self) -> Provider {
        Provider::Kimi
    }

    fn identify(&self, process: &ProcessEntry) -> Option<Identity> {
        is_kimi(process).then_some(Identity {
            provider: Provider::Kimi,
            profile: None,
        })
    }

    fn is_hook_ancestor(&self, process: &ProcessEntry) -> bool {
        NATIVE_NAMES.contains(&base(&process.command).to_lowercase().as_str())
            || process
                .executable
                .as_deref()
                .is_some_and(|executable| NATIVE_NAMES.contains(&base(executable)))
    }

    fn hook_payload(
        &self,
        stdin: &[u8],
        status_line: bool,
    ) -> Result<Payload, hook::InvalidPayload> {
        let mut payload = hook::plain_payload(stdin, status_line)?;
        normalize_payload(&mut payload)?;
        Ok(payload)
    }

    fn hooks(&self) -> Option<&dyn HookConfig> {
        Some(&KimiHooks)
    }

    fn reports_permission(&self) -> bool {
        true
    }

    fn forwards_status_line(&self) -> bool {
        false
    }

    /// The wire log is found only from the exact hook session ID; never by cwd or mtime.
    fn usage_reader(&self, ctx: &UsageContext<'_>) -> Option<Box<dyn UsageReader>> {
        let session = ctx.agent_session_id?;
        let file = transcript(session, ctx.env)?;
        let reader = WireReader::new(ctx.agent_run_id, &file, session).ok()?;
        Some(Box::new(reader))
    }

    /// Kimi's plan quota belongs to its data directory: sessions sharing it share the quota.
    fn account_key(
        &self,
        ctx: &UsageContext<'_>,
        _status_line: Option<&Payload>,
    ) -> Option<String> {
        Some(kimi_home(ctx.env).to_string_lossy().into_owned())
    }
}

#[cfg(test)]
mod tests;
