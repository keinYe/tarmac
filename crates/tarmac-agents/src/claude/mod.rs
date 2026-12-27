//! Claude Code adapter: process recognition, hook input, the `settings.json` hooks, statusLine
//! forwarding, transcript usage and the account quota (v3 `process.ts`, `hook.ts`, `config.ts`,
//! `inspect.ts`, `usage.ts` and `claude-usage.ts`).

mod record;
mod settings;

use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use tarmac_proto::{Provider, RateLimits};
use tarmac_sys::process::ProcessEntry;

use crate::usage::UsageReader;
use crate::{
    Agent, AgentEnv, Identity, Payload, SessionMetadata, UsageContext, config::HookConfig, hook,
};

pub use record::{AccountQuota, AgentsCommand, ClaudeCli, Transcript, account_of, discover};
pub(crate) use record::{transcript_usage, usage_details};
pub use settings::{ClaudeHooks, EVENTS};

#[derive(Debug, Clone, Copy, Default)]
pub struct Claude;

impl Claude {
    /// [`Agent::usage_reader`] with the `claude agents --json` runner injected.
    pub fn usage_reader_with(
        &self,
        ctx: &UsageContext<'_>,
        command: &dyn AgentsCommand,
    ) -> Option<Box<dyn UsageReader>> {
        record::usage_reader(ctx, command)
    }

    /// [`Agent::account_key`] with the `claude agents --json` runner injected.
    pub fn account_key_with(
        &self,
        ctx: &UsageContext<'_>,
        status_line: Option<&Payload>,
        command: &dyn AgentsCommand,
    ) -> Option<String> {
        record::account_key(ctx, status_line, command)
    }
}

impl Agent for Claude {
    fn provider(&self) -> Provider {
        Provider::Claude
    }

    fn identify(&self, process: &ProcessEntry) -> Option<Identity> {
        is_claude(process).then_some(Identity {
            provider: Provider::Claude,
            profile: None,
        })
    }

    fn is_hook_ancestor(&self, process: &ProcessEntry) -> bool {
        let name = basename(&process.command).to_lowercase();
        name == "claude" || name == "claude-cli"
    }

    fn hook_payload(
        &self,
        stdin: &[u8],
        status_line: bool,
    ) -> Result<Payload, hook::InvalidPayload> {
        hook::plain_payload(stdin, status_line)
    }

    fn hooks(&self) -> Option<&dyn HookConfig> {
        Some(&ClaudeHooks)
    }

    fn forwards_status_line(&self) -> bool {
        true
    }

    fn usage_reader(&self, ctx: &UsageContext<'_>) -> Option<Box<dyn UsageReader>> {
        self.usage_reader_with(ctx, &ClaudeCli)
    }

    fn status_line_limits(&self, payload: &Payload, observed_at_ms: u64) -> Option<RateLimits> {
        let session = payload
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?;
        let transcript = payload.get("transcript_path").and_then(Value::as_str)?;
        let observed_at = i64::try_from(observed_at_ms).ok()?;
        record::snapshot_limits(payload, session, Path::new(transcript), Some(observed_at))
    }

    fn status_line_meta(&self, payload: &Payload) -> Option<SessionMetadata> {
        record::snapshot_meta(payload)
    }

    fn account_key(&self, ctx: &UsageContext<'_>, status_line: Option<&Payload>) -> Option<String> {
        self.account_key_with(ctx, status_line, &ClaudeCli)
    }

    fn resume_command(
        &self,
        agent_session_id: &str,
        _profile: Option<&str>,
    ) -> Option<Vec<String>> {
        crate::is_safe_resume_token(agent_session_id).then(|| {
            vec![
                "claude".to_owned(),
                "--resume".to_owned(),
                agent_session_id.to_owned(),
            ]
        })
    }
}

/// v3 `providerFromProcess` for Claude: the native binary by name, or Node running the npm
/// package's entry script.
fn is_claude(process: &ProcessEntry) -> bool {
    if basename(&process.command) == "claude" {
        return true;
    }
    let Some(argv) = process.argv.as_deref() else {
        return false;
    };
    if !is_node_runtime(&process.command, argv) {
        return false;
    }
    entry_script(argv).is_some_and(|script| {
        let script = script.replace('\\', "/");
        ["cli.js", "index.js"].iter().any(|file| {
            let package = format!("@anthropic-ai/claude-code/{file}");
            script == package || script.ends_with(&format!("/{package}"))
        })
    })
}

/// Node, `nodejs`, `node22`, ... Node 24 can expose `MainThread` as the Linux comm; then argv[0]
/// must name Node, the thread name alone is not evidence.
fn is_node_runtime(command: &str, argv: &[String]) -> bool {
    node_name(command)
        || (basename(command) == "MainThread" && argv.first().is_some_and(|arg| node_name(arg)))
}

fn node_name(command: &str) -> bool {
    let name = basename(command);
    let Some(rest) = name.strip_prefix("node") else {
        return false;
    };
    let rest = rest.strip_prefix("js").unwrap_or(rest);
    rest.bytes().all(|byte| byte.is_ascii_digit())
}

/// The script Node runs: the first operand after its options, `None` for `-e`/`-p` code.
fn entry_script(argv: &[String]) -> Option<&str> {
    let mut index = 1;
    while let Some(arg) = argv.get(index) {
        match arg.as_str() {
            "-e" | "--eval" | "-p" | "--print" => return None,
            _ if arg.starts_with("--eval=") || arg.starts_with("--print=") => return None,
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader" => index += 2,
            "--" => return argv.get(index + 1).map(String::as_str),
            _ if arg.starts_with('-') => index += 1,
            _ => return Some(arg),
        }
    }
    None
}

/// The last path segment, ignoring trailing separators (Node `path.basename`).
fn basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}

/// The configuration directory: `CLAUDE_CONFIG_DIR` (relative to the working directory) or
/// `~/.claude`.
fn config_dir(env: &AgentEnv) -> PathBuf {
    match env.var("CLAUDE_CONFIG_DIR") {
        Some(dir) => resolve(&env.cwd, dir),
        None => resolve(&env.home, ".claude"),
    }
}

/// Node `path.resolve(base, path)`: joins and removes `.` and `..` lexically.
fn resolve(base: &Path, path: impl AsRef<Path>) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in base.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

#[cfg(test)]
mod tests;
