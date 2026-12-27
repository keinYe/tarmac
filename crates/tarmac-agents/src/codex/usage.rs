//! Codex token usage (v3 `usage.ts`): the latest cumulative `token_count` of the exact rollout,
//! and the partial count of delivered PostModelRequest hooks when there is no rollout.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;

use serde_json::{Map, Value};
use tarmac_proto::{
    ContextUsage, HookEnvelope, Provider, RateLimits, RateWindow, ReasoningEffort, TokenUsage,
    UsageScope,
};

use super::time::{format_iso, parse_iso};
use crate::usage::history::{
    ConversationKey, HistorySource, RecordKey, RecordTime, UsageCounts, UsageDetails, UsageRecord,
    project_path,
};
use crate::usage::{JsonlTail, UsageError, UsageReader, add, count};
use crate::{SessionMetadata, context_from_counts, parse_reasoning_effort};

/// The largest integer a JavaScript number holds exactly (v3 `Number.isSafeInteger`).
const SAFE_INTEGER: i64 = (1 << 53) - 1;
/// The latest `resets_at` (seconds) a JavaScript `Date` can hold.
const RESET_LIMIT: i64 = 8_640_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counts {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    total: u64,
}

impl Counts {
    fn normalized(self) -> UsageCounts {
        UsageCounts {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        }
    }

    fn usage(self, session: &str, agent_run_id: &str) -> TokenUsage {
        TokenUsage {
            provider: Provider::Codex,
            agent_session_id: session.to_owned(),
            agent_run_id: agent_run_id.to_owned(),
            input_tokens: self.input,
            output_tokens: self.output,
            cache_read_tokens: self.cache_read,
            cache_write_tokens: self.cache_write,
            total_tokens: self.total,
            scope: None,
            rate_limits: None,
            context: None,
        }
    }
}

/// A count that may be absent (or `null`), meaning 0 (v3 `value ?? 0`).
fn count_or_zero(value: Option<&Value>) -> Result<u64, UsageError> {
    match value {
        None | Some(Value::Null) => Ok(0),
        value => count(value),
    }
}

fn token_counts(usage: &Map<String, Value>) -> Result<UsageCounts, UsageError> {
    let input = count(usage.get("input_tokens"))?;
    let output = count(usage.get("output_tokens"))?;
    let cache_read = count_or_zero(usage.get("cached_input_tokens"))?;
    let cache_write = count_or_zero(usage.get("cache_write_input_tokens"))?;
    if cache_read + cache_write > input {
        return Err(UsageError::Invalid("缓存 token 计数无效".into()));
    }
    Ok(UsageCounts {
        input,
        output,
        cache_read,
        cache_write,
    })
}

fn rollout_counts(usage: &Map<String, Value>) -> Result<Counts, UsageError> {
    let UsageCounts {
        input,
        output,
        cache_read,
        cache_write,
    } = token_counts(usage)?;
    let total = match usage.get("total_tokens") {
        None | Some(Value::Null) => add(input, output)?,
        total => count(total)?,
    };
    Ok(Counts {
        input,
        output,
        cache_read,
        cache_write,
        total,
    })
}

pub(crate) fn rollout_usage_counts(usage: &Map<String, Value>) -> Result<UsageCounts, UsageError> {
    let counts = rollout_counts(usage)?.normalized();
    counts.total()?;
    Ok(counts)
}

/// An integral JSON number within the JavaScript safe range, written as `10080` or `10080.0`.
fn safe_integer(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    let number = match value.as_i64() {
        Some(number) => number,
        None => {
            let number = value.as_f64()?;
            if number.fract() != 0.0 || number.abs() > SAFE_INTEGER as f64 {
                return None;
            }
            number as i64
        }
    };
    (number.abs() <= SAFE_INTEGER).then_some(number)
}

/// One rate-limit window of the account pool; anything out of range drops the window.
fn window(value: Option<&Value>) -> Option<RateWindow> {
    let bucket = value?.as_object()?;
    let minutes = safe_integer(bucket.get("window_minutes")).filter(|&minutes| minutes > 0)?;
    let used = bucket
        .get("used_percent")?
        .as_f64()
        .filter(|used| used.is_finite() && (0.0..=100.0).contains(used))?;
    let resets_at = safe_integer(bucket.get("resets_at"))
        .filter(|&resets_at| resets_at > 0 && resets_at <= RESET_LIMIT)?;
    Some(RateWindow {
        window_minutes: u32::try_from(minutes).ok()?,
        period: None,
        used_percent: used,
        resets_at,
    })
}

/// Reads one rollout of exactly one conversation: `session_meta` names it, every `token_count`
/// replaces the totals, and only the `codex` pool's windows are the account's limits.
#[derive(Debug)]
pub struct RolloutUsage {
    tail: JsonlTail,
    agent_run_id: String,
    state: State,
}

#[derive(Debug)]
struct State {
    expected: Option<String>,
    session: Option<String>,
    totals: Option<Counts>,
    /// The adopted limits and the record time they were observed at.
    limits: Option<(i64, RateLimits)>,
    latest_model: Option<String>,
    latest_effort: Option<ReasoningEffort>,
    context_limit: Option<u64>,
    latest_context_used: Option<u64>,
    /// Sticky until the file is replaced: the record contradicts the session or is invalid.
    failure: Option<String>,
}

impl RolloutUsage {
    /// `expected` is the agent session already known for this run (hooks, the rollout binding);
    /// without it the file's own `session_meta` names the conversation.
    pub fn new(
        file: &Path,
        agent_run_id: &str,
        expected: Option<&str>,
    ) -> Result<Self, UsageError> {
        let expected = expected.map(str::to_owned);
        Ok(Self {
            tail: JsonlTail::new(file)?,
            agent_run_id: agent_run_id.to_owned(),
            state: State {
                session: expected.clone(),
                expected,
                totals: None,
                limits: None,
                latest_model: None,
                latest_effort: None,
                context_limit: None,
                latest_context_used: None,
                failure: None,
            },
        })
    }
}

impl State {
    fn reset(&mut self) {
        self.session = self.expected.clone();
        self.totals = None;
        self.limits = None;
        self.latest_model = None;
        self.latest_effort = None;
        self.context_limit = None;
        self.latest_context_used = None;
        self.failure = None;
    }

    fn context(&self) -> Option<ContextUsage> {
        self.latest_context_used
            .map(|used| context_from_counts(used, self.context_limit, None))
    }

    fn absorb_model_and_effort(&mut self, payload: &Map<String, Value>) {
        if let Some(model) = payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            self.latest_model = Some(model.to_owned());
        }
        let effort = payload
            .get("effort")
            .or_else(|| payload.get("reasoning_effort"))
            .or_else(|| payload.get("reasoningEffort"))
            .or_else(|| {
                payload
                    .get("collaboration_mode")
                    .and_then(Value::as_object)
                    .and_then(|cm| cm.get("settings"))
                    .and_then(Value::as_object)
                    .and_then(|settings| {
                        settings
                            .get("reasoning_effort")
                            .or_else(|| settings.get("effort"))
                    })
            })
            .and_then(Value::as_str)
            .and_then(parse_reasoning_effort);
        if let Some(effort) = effort {
            self.latest_effort = Some(effort);
        }
        if let Some(limit) = safe_integer(payload.get("model_context_window"))
            .and_then(|limit| u64::try_from(limit).ok())
            .filter(|&limit| limit > 0)
        {
            self.context_limit = Some(limit);
        }
    }

    fn line(&mut self, bytes: &[u8]) {
        if self.failure.is_some() || bytes.is_empty() {
            return;
        }
        if let Err(error) = self.parse(bytes) {
            self.failure = Some(error.to_string());
        }
    }

    fn identify(&mut self, id: Option<&Value>) -> Result<(), UsageError> {
        let Some(id) = id.and_then(Value::as_str).filter(|id| !id.is_empty()) else {
            return Err(UsageError::Invalid("会话记录缺少 ID".into()));
        };
        if self.session.as_deref().is_some_and(|session| session != id) {
            return Err(UsageError::Invalid("token 记录与当前会话不匹配".into()));
        }
        self.session = Some(id.to_owned());
        Ok(())
    }

    fn parse(&mut self, bytes: &[u8]) -> Result<(), UsageError> {
        let Ok(row) = serde_json::from_str::<Value>(&String::from_utf8_lossy(bytes)) else {
            return Err(UsageError::Invalid("无法解析 token 记录".into()));
        };
        let Value::Object(row) = row else {
            return Ok(());
        };
        let payload = row.get("payload").and_then(Value::as_object);
        let kind = row.get("type").and_then(Value::as_str);
        if kind == Some("session_meta") {
            return self.identify(payload.and_then(|payload| payload.get("id")));
        }
        if kind == Some("turn_context") {
            if let Some(payload) = payload {
                self.absorb_model_and_effort(payload);
            }
            return Ok(());
        }
        if kind == Some("event_msg")
            && let Some(payload) = payload
            && matches!(
                payload.get("type").and_then(Value::as_str),
                Some("thread_settings_applied" | "task_started")
            )
        {
            self.absorb_model_and_effort(payload);
            return Ok(());
        }
        let Some(payload) = payload.filter(|payload| {
            kind == Some("event_msg")
                && payload.get("type").and_then(Value::as_str) == Some("token_count")
        }) else {
            return Ok(());
        };
        if self.session.is_none() {
            return Err(UsageError::Invalid("token 记录缺少会话关联".into()));
        }
        self.limits(&row, payload);
        let Some(info) = payload.get("info").and_then(Value::as_object) else {
            return Ok(());
        };
        if let Some(limit) = safe_integer(info.get("model_context_window"))
            .and_then(|limit| u64::try_from(limit).ok())
            .filter(|&limit| limit > 0)
        {
            self.context_limit = Some(limit);
        }
        if let Some(last) = info.get("last_token_usage").and_then(Value::as_object)
            && let Ok(last_counts) = token_counts(last)
        {
            self.latest_context_used = Some(last_counts.input);
        }
        let Some(usage) = info.get("total_token_usage").and_then(Value::as_object) else {
            return Ok(());
        };
        self.totals = Some(rollout_counts(usage)?);
        Ok(())
    }

    /// Independent pools (for example Spark) never overwrite the account limits, and an older
    /// record never replaces newer limits. Quota-only events keep the last token totals.
    fn limits(&mut self, row: &Map<String, Value>, payload: &Map<String, Value>) {
        let Some(limits) = payload
            .get("rate_limits")
            .and_then(Value::as_object)
            .filter(|limits| limits.get("limit_id").and_then(Value::as_str) == Some("codex"))
        else {
            return;
        };
        let windows: Vec<RateWindow> = [limits.get("primary"), limits.get("secondary")]
            .into_iter()
            .filter_map(window)
            .collect();
        let Some(at) = row
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso)
        else {
            return;
        };
        if self
            .limits
            .as_ref()
            .is_some_and(|(observed, _)| at < *observed)
        {
            return;
        }
        self.limits = (!windows.is_empty()).then(|| {
            (
                at,
                RateLimits {
                    observed_at: format_iso(at),
                    source: None,
                    windows,
                },
            )
        });
    }
}

impl UsageReader for RolloutUsage {
    fn poll(&mut self) -> Result<Option<TokenUsage>, UsageError> {
        let restarted = Cell::new(false);
        let state = &mut self.state;
        let polled = self.tail.poll(
            || restarted.set(true),
            |line| {
                if restarted.replace(false) {
                    state.reset();
                }
                state.line(line);
            },
        )?;
        if restarted.get() {
            state.reset();
        }
        if let Some(failure) = &state.failure {
            return Err(UsageError::Invalid(failure.clone()));
        }
        let (Some(session), Some(totals), true) = (&state.session, state.totals, polled.caught_up)
        else {
            return Ok(None);
        };
        let mut usage = totals.usage(session, &self.agent_run_id);
        usage.rate_limits = state.limits.as_ref().map(|(_, limits)| limits.clone());
        usage.context = state.context();
        Ok(Some(usage))
    }

    fn history_source(&self) -> Option<HistorySource> {
        let session = self.state.session.as_deref()?;
        let file = self.tail.file();
        let sessions = file
            .ancestors()
            .skip(1)
            .find(|path| path.file_name().is_some_and(|name| name == "sessions"))?;
        HistorySource::new(Provider::Codex, sessions.parent()?, file, session)
    }

    fn session_meta(&self) -> SessionMetadata {
        SessionMetadata {
            model: self.state.latest_model.clone(),
            reasoning_effort: self.state.latest_effort,
            context: self.state.context(),
        }
    }
}

/// The fallback count of delivered PostModelRequest hooks (scope `observed`). It counts only
/// request attempts Tarmac saw; a rollout always replaces this partial view rather than being
/// added to it, since resume history and missed events are unknown.
#[derive(Debug, Clone, Default)]
pub struct HookUsage {
    events: HashSet<String>,
    usage: Option<TokenUsage>,
}

impl HookUsage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.events.clear();
        self.usage = None;
    }

    pub fn view(&self) -> Option<TokenUsage> {
        self.usage.clone()
    }

    /// Adds one delivered event's `token_usage`. Duplicates, other conversations or runs, and
    /// missing or invalid counts leave the view unchanged.
    pub fn apply(&mut self, event: &HookEnvelope, agent_run_id: &str) {
        if self.events.contains(&event.event_id) {
            return;
        }
        let Some((session, next)) = model_request(event) else {
            return;
        };
        let next = match &self.usage {
            Some(previous)
                if previous.agent_session_id != session
                    || previous.agent_run_id != agent_run_id =>
            {
                return;
            }
            Some(previous) => {
                let sum = || -> Result<Counts, UsageError> {
                    Ok(Counts {
                        input: add(next.input, previous.input_tokens)?,
                        output: add(next.output, previous.output_tokens)?,
                        cache_read: add(next.cache_read, previous.cache_read_tokens)?,
                        cache_write: add(next.cache_write, previous.cache_write_tokens)?,
                        total: add(next.total, previous.total_tokens)?,
                    })
                };
                let Ok(sum) = sum() else {
                    return;
                };
                sum
            }
            None => next,
        };
        self.events.insert(event.event_id.clone());
        let mut usage = next.usage(session, agent_run_id);
        usage.scope = Some(UsageScope::Observed);
        self.usage = Some(usage);
    }

    /// A partial statistics record from a main-agent hook the daemon has already verified.
    /// The caller supplies the verified Codex data root shared with any subsequent rollout.
    pub fn history_record(
        event: &HookEnvelope,
        session_id: &str,
        data_root: &Path,
        project: Option<&Path>,
        observed_at: i64,
    ) -> Option<(ConversationKey, UsageRecord)> {
        let record = Self::history_entry(event, session_id, project, observed_at)?;
        let conversation = ConversationKey::new(Provider::Codex, data_root, session_id)?;
        Some((conversation, record))
    }

    /// The normalized hook record before resolving its data root on a background worker.
    pub fn history_entry(
        event: &HookEnvelope,
        session_id: &str,
        project: Option<&Path>,
        observed_at: i64,
    ) -> Option<UsageRecord> {
        let (session, counts) = model_request(event)?;
        if session != session_id
            || event.event_id.is_empty()
            || crate::state::is_subagent_event(&event.payload)
        {
            return None;
        }
        let time = event
            .hook_started_at
            .and_then(|at| i64::try_from(at).ok())
            .filter(|&at| at <= observed_at)
            .unwrap_or(observed_at);
        Some(UsageRecord {
            key: RecordKey::CodexHook(event.event_id.clone()),
            counts: counts.normalized(),
            time: RecordTime::Observed(time),
            project_path: project.and_then(project_path),
            details: UsageDetails::of_model(event.payload.get("model").and_then(Value::as_str)),
        })
    }
}

fn model_request(event: &HookEnvelope) -> Option<(&str, Counts)> {
    let payload = &event.payload;
    if event.provider != Provider::Codex
        || payload.get("hook_event_name").and_then(Value::as_str) != Some("PostModelRequest")
    {
        return None;
    }
    let usage = payload.get("token_usage")?.as_object()?;
    let session = payload
        .get("session_id")?
        .as_str()
        .filter(|session| !session.is_empty())?;
    let UsageCounts {
        input,
        output,
        cache_read,
        cache_write,
    } = token_counts(usage).ok()?;
    Some((
        session,
        Counts {
            input,
            output,
            cache_read,
            cache_write,
            total: add(input, output).ok()?,
        },
    ))
}

#[cfg(test)]
mod tests;
