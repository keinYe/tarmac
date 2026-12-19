//! Tarmac agent adapters (docs/app-rust-spec.md section 8): everything Tarmac knows about each
//! agent sits behind [`Agent`], one module per agent. Core and the App use only this interface,
//! plus the few agent-specific APIs an adapter exports for behavior no other agent has (for
//! example the Codex rollout correlation).

pub mod config;
pub mod env;
pub mod hook;
pub mod http;
pub mod state;
pub mod usage;

pub mod agy;
pub mod claude;
pub mod codex;
pub mod kimi;

#[cfg(test)]
mod integration_tests;
#[cfg(test)]
mod test_support;

use std::path::Path;

use serde_json::{Map, Value};
use tarmac_proto::{ContextUsage, Provider, RateLimits, ReasoningEffort};
use tarmac_sys::process::{AgentClassifier, ProcessEntry};

pub use env::AgentEnv;

/// A hook payload: one JSON object.
pub type Payload = Map<String, Value>;

/// Optional live metadata extracted from statusLine snapshots, transcripts or CLI flags.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionMetadata {
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub context: Option<ContextUsage>,
}

/// Parses a raw reasoning effort string into the normalized 4-level enum; unknown values return
/// `None` instead of guessing.
pub fn parse_reasoning_effort(raw: &str) -> Option<ReasoningEffort> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" | "minimal" => Some(ReasoningEffort::Low),
        "medium" | "med" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" | "x-high" | "x_high" | "extra_high" | "extra-high" | "max" => {
            Some(ReasoningEffort::XHigh)
        }
        _ => None,
    }
}

/// Splits an optional parenthesized or trailing `-<effort>` / `_<effort>` reasoning suffix off a
/// model label (for example `"Gemini 4 Neon (High)"` or `"gemini-3.8-flash-medium"`).
pub fn split_model_and_effort(raw: &str) -> (Option<String>, Option<ReasoningEffort>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    if let Some(open) = trimmed.rfind('(')
        && trimmed.ends_with(')')
        && open > 0
    {
        let inner = &trimmed[open + 1..trimmed.len() - 1];
        if let Some(effort) = parse_reasoning_effort(inner) {
            let base = trimmed[..open].trim();
            if !base.is_empty() {
                return (Some(base.to_owned()), Some(effort));
            }
        }
    }
    if let Some(sep) = trimmed.rfind(['-', '_'])
        && sep > 0
        && sep + 1 < trimmed.len()
    {
        let tail = &trimmed[sep + 1..];
        if let Some(effort) = parse_reasoning_effort(tail) {
            let base = trimmed[..sep].trim();
            if !base.is_empty() {
                return (Some(base.to_owned()), Some(effort));
            }
        }
    }
    (Some(trimmed.to_owned()), None)
}

/// Builds a [`ContextUsage`] from validated counts, computing `used_percent` only when a positive
/// limit is known or explicitly reported.
pub fn context_from_counts(
    used_tokens: u64,
    limit_tokens: Option<u64>,
    used_percent: Option<f64>,
) -> ContextUsage {
    let limit_tokens = limit_tokens.filter(|&limit| limit > 0);
    let used_percent = used_percent
        .filter(|pct| pct.is_finite() && (0.0..=100.0).contains(pct))
        .or_else(|| {
            limit_tokens
                .map(|limit| ((used_tokens as f64 / limit as f64) * 100.0).clamp(0.0, 100.0))
        });
    ContextUsage {
        used_tokens,
        limit_tokens,
        used_percent,
    }
}

/// Who a process is (v3 `providerFromProcess` and `codexProfile`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub provider: Provider,
    /// Configuration profile the agent runs with, shown as `Codex · <profile>`.
    pub profile: Option<String>,
}

/// What a session's usage reader is given to find the exact record of one conversation.
#[derive(Debug, Clone, Copy)]
pub struct UsageContext<'a> {
    /// The session's launch environment, home and the agent's working directory.
    pub env: &'a AgentEnv,
    /// The observed agent process.
    pub pid: u32,
    pub agent_run_id: &'a str,
    /// The agent conversation, once hooks or the record itself named it.
    pub agent_session_id: Option<&'a str>,
    /// A record file already tied to this run by exact evidence: the hook's `transcript_path`
    /// (Claude, Antigravity) or the Codex rollout binding.
    pub record: Option<&'a Path>,
}

/// The agent-specific knowledge Tarmac uses. Every method that has a default describes the
/// behavior of agents without that capability; adapters override only what they support.
pub trait Agent: Sync {
    fn provider(&self) -> Provider;

    /// Recognizes this agent's process from its name, argv and executable.
    fn identify(&self, process: &ProcessEntry) -> Option<Identity>;

    /// Whether `child`, a direct child of this agent's `launcher` process, is the real agent the
    /// launcher only starts (the npm Codex launcher and its native binary).
    fn unwraps_to(&self, _launcher: &ProcessEntry, _child: &ProcessEntry) -> bool {
        false
    }

    /// Whether `process` is this agent while the hook CLI walks up from its own parent
    /// (v3 `findAgentAncestor`).
    fn is_hook_ancestor(&self, process: &ProcessEntry) -> bool;

    /// CLI side: validates one hook's stdin and normalizes it for the daemon (v3 `parsePayload`
    /// and `normalizeHookPayload`). `status_line` marks a statusLine invocation, which carries no
    /// event name of its own. Errors make the hook exit 0 without delivering anything.
    fn hook_payload(
        &self,
        stdin: &[u8],
        status_line: bool,
    ) -> Result<Payload, hook::InvalidPayload>;

    /// Hook configuration the App can plan, install, inspect and remove; `None` when Tarmac
    /// offers no installation for this agent.
    fn hooks(&self) -> Option<&dyn config::HookConfig>;

    /// Whether `tarmac statusline <provider> --forward <command>` is supported.
    fn forwards_status_line(&self) -> bool {
        false
    }

    /// Whether hook events can tell that the agent waits for permission.
    fn reports_permission(&self) -> bool {
        true
    }

    /// Finds the usage record of exactly this conversation and returns a reader for it. Never
    /// picks a record by working directory, modification time or another process's session.
    fn usage_reader(&self, _ctx: &UsageContext<'_>) -> Option<Box<dyn usage::UsageReader>> {
        None
    }

    /// Rate limits carried by a statusLine payload.
    fn status_line_limits(&self, _payload: &Payload, _observed_at_ms: u64) -> Option<RateLimits> {
        None
    }

    /// Model, reasoning effort and context usage carried by a statusLine payload.
    fn status_line_meta(&self, _payload: &Payload) -> Option<SessionMetadata> {
        None
    }

    /// Explicit model flag passed on the agent's launch command line, when available.
    fn process_model(&self, _process: &ProcessEntry) -> Option<String> {
        None
    }

    /// The account whose quota sessions share, from the run's record or its statusLine payload.
    fn account_key(
        &self,
        _ctx: &UsageContext<'_>,
        _status_line: Option<&Payload>,
    ) -> Option<String> {
        None
    }

    /// Whether the screen shows this agent asking for approval (Codex without hooks).
    fn approval_on_screen(&self, _lines: &[&str]) -> bool {
        false
    }

    /// Command that resumes `agent_session_id` (and optional configuration `profile`) after a
    /// restart, or `None` when resuming safely is unsupported or arguments fail validation.
    fn resume_command(
        &self,
        _agent_session_id: &str,
        _profile: Option<&str>,
    ) -> Option<Vec<String>> {
        None
    }
}

/// Validates an agent session ID or profile name passed to a CLI resume command so unsafe flag
/// injections or whitespace/control characters are never forwarded.
pub fn is_safe_resume_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 256
        && !token.starts_with('-')
        && token
            .chars()
            .all(|ch| !ch.is_control() && !ch.is_whitespace())
}

/// Every adapter, in the order the App lists them.
pub fn agents() -> [&'static dyn Agent; 4] {
    [&claude::Claude, &codex::Codex, &kimi::Kimi, &agy::Agy]
}

pub fn agent(provider: Provider) -> &'static dyn Agent {
    match provider {
        Provider::Claude => &claude::Claude,
        Provider::Codex => &codex::Codex,
        Provider::Kimi => &kimi::Kimi,
        Provider::Agy => &agy::Agy,
    }
}

/// Recognizes the first adapter that claims `process`. Kimi is asked first, as v3 did: its
/// native binary is recognized by the executable even when the process title (`comm`) is
/// truncated to a name another agent uses.
pub fn identify(process: &ProcessEntry) -> Option<Identity> {
    [
        &kimi::Kimi as &dyn Agent,
        &claude::Claude,
        &codex::Codex,
        &agy::Agy,
    ]
    .into_iter()
    .find_map(|agent| agent.identify(process))
}

/// The registry as `tarmac-sys` foreground selection sees it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Classifier;

impl AgentClassifier for Classifier {
    fn is_agent(&self, process: &ProcessEntry) -> bool {
        identify(process).is_some()
    }

    fn unwraps_to(&self, launcher: &ProcessEntry, child: &ProcessEntry) -> bool {
        identify(launcher).is_some_and(|who| agent(who.provider).unwraps_to(launcher, child))
    }
}
