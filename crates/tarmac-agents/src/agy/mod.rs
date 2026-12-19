//! Antigravity CLI (`agy`) adapter: native hooks with protojson camelCase payloads, a
//! `hooks.json` layout of named hook groups, statusLine quota snapshots, and token usage from the
//! exact conversation's `transcript_full.jsonl`. Antigravity has no permission event.

mod hooks;
mod quota;
mod status_line;
mod transcript;

pub use status_line::AgyStatusLine;

use serde_json::Value;
use tarmac_proto::{Provider, RateLimits};
use tarmac_sys::process::ProcessEntry;

use crate::{
    Agent, Identity, Payload, SessionMetadata, UsageContext, config::HookConfig, hook,
    usage::UsageReader,
};

use hooks::AgyHooks;
use quota::{account_of, snapshot_limits, snapshot_meta};
pub(crate) use transcript::planner_usage;
use transcript::{TranscriptReader, transcript_for};

#[derive(Debug, Clone, Copy, Default)]
pub struct Agy;

/// The last path component, for either separator.
fn base_name(command: &str) -> &str {
    command.rsplit(['/', '\\']).next().unwrap_or(command)
}

/// JavaScript falsiness of an optional JSON value, as the v3 `!value` checks used it.
fn falsy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => !value,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Number(number)) => number.as_f64() == Some(0.0),
        Some(_) => false,
    }
}

fn string<'a>(payload: &'a Payload, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

/// Antigravity sends protojson camelCase identity fields for hooks and snake_case ones for its
/// statusLine (v3 `parsePayload`).
fn fill_identity(payload: &mut Payload) {
    if falsy(payload.get("hook_event_name"))
        && let Some(name) = string(payload, "hookEventName").map(str::to_owned)
    {
        payload.insert("hook_event_name".into(), name.into());
    }
    if falsy(payload.get("session_id"))
        && let Some(id) = string(payload, "conversationId").map(str::to_owned)
    {
        payload.insert("session_id".into(), id.into());
    }
    if payload.get("session_id").is_none()
        && let Some(id) = string(payload, "conversation_id").map(str::to_owned)
    {
        payload.insert("session_id".into(), id.into());
    }
}

/// Maps Antigravity's own fields onto the common ones (v3 `normalizeHookPayload`).
fn normalize(payload: &mut Payload) {
    if falsy(payload.get("prompt"))
        && let Some(input) = string(payload, "lastUserInput").map(str::to_owned)
    {
        payload.insert("prompt".into(), input.into());
    }
    if payload.get("transcript_path").is_none()
        && let Some(file) = string(payload, "transcriptPath").map(str::to_owned)
    {
        payload.insert("transcript_path".into(), file.into());
    }
    let Some(Value::Object(call)) = payload.get("toolCall") else {
        return;
    };
    let nonempty = |key: &str| {
        call.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let (id, name) = (nonempty("id"), nonempty("name"));
    if let Some(id) = id {
        payload.insert("tool_use_id".into(), id.into());
    }
    if let Some(name) = name {
        payload.insert("tool_name".into(), name.into());
    }
}

impl Agent for Agy {
    fn provider(&self) -> Provider {
        Provider::Agy
    }

    fn identify(&self, process: &ProcessEntry) -> Option<Identity> {
        (base_name(&process.command) == "agy").then_some(Identity {
            provider: Provider::Agy,
            profile: None,
        })
    }

    fn is_hook_ancestor(&self, process: &ProcessEntry) -> bool {
        let name = base_name(&process.command).to_lowercase();
        name == "agy" || name == "agy-cli"
    }

    fn hook_payload(
        &self,
        stdin: &[u8],
        status_line: bool,
    ) -> Result<Payload, hook::InvalidPayload> {
        let mut payload = hook::parse_object(stdin)?;
        if status_line {
            hook::mark_status_line(&mut payload);
        }
        fill_identity(&mut payload);
        // The statusLine snapshot arrives with an empty session_id before the first message.
        let status = string(&payload, "hook_event_name") == Some("StatusLine");
        hook::require_identity(&payload, status)?;
        normalize(&mut payload);
        Ok(payload)
    }

    fn hooks(&self) -> Option<&dyn HookConfig> {
        Some(&AgyHooks)
    }

    fn forwards_status_line(&self) -> bool {
        true
    }

    fn reports_permission(&self) -> bool {
        false
    }

    fn usage_reader(&self, ctx: &UsageContext<'_>) -> Option<Box<dyn UsageReader>> {
        let session = ctx.agent_session_id.filter(|id| !id.is_empty())?;
        let file = match ctx.record {
            Some(file) => file.to_owned(),
            None => transcript_for(session, ctx.env.home())?,
        };
        let reader = TranscriptReader::new(&file, session, ctx.agent_run_id).ok()?;
        Some(Box::new(reader))
    }

    fn status_line_limits(&self, payload: &Payload, observed_at_ms: u64) -> Option<RateLimits> {
        snapshot_limits(payload, observed_at_ms)
    }

    fn status_line_meta(&self, payload: &Payload) -> Option<SessionMetadata> {
        snapshot_meta(payload)
    }

    fn account_key(
        &self,
        _ctx: &UsageContext<'_>,
        status_line: Option<&Payload>,
    ) -> Option<String> {
        status_line.map(account_of)
    }
}

#[cfg(test)]
mod tests;
