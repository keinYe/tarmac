//! Codex token usage (v3 `usage.ts`): the latest cumulative `token_count` of the exact rollout,
//! and the partial count of delivered PostModelRequest hooks when there is no rollout.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;

use serde_json::{Map, Value};
use tarmac_proto::{HookEnvelope, Provider, RateLimits, RateWindow, TokenUsage, UsageScope};

use super::time::{format_iso, parse_iso};
use crate::usage::{JsonlTail, UsageError, UsageReader, add, count};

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
        self.failure = None;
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
        let Some(usage) = payload
            .get("info")
            .and_then(Value::as_object)
            .and_then(|info| info.get("total_token_usage"))
            .and_then(Value::as_object)
        else {
            return Ok(());
        };
        let input = count(usage.get("input_tokens"))?;
        let output = count(usage.get("output_tokens"))?;
        let cache_read = count_or_zero(usage.get("cached_input_tokens"))?;
        let cache_write = count_or_zero(usage.get("cache_write_input_tokens"))?;
        if cache_read + cache_write > input {
            return Err(UsageError::Invalid("缓存 token 计数无效".into()));
        }
        let total = match usage.get("total_tokens") {
            None | Some(Value::Null) => add(input, output)?,
            total => count(total)?,
        };
        self.totals = Some(Counts {
            input,
            output,
            cache_read,
            cache_write,
            total,
        });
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
        Ok(Some(usage))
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
        let payload = &event.payload;
        if event.provider != Provider::Codex
            || payload.get("hook_event_name").and_then(Value::as_str) != Some("PostModelRequest")
            || self.events.contains(&event.event_id)
        {
            return;
        }
        let Some(usage) = payload.get("token_usage").and_then(Value::as_object) else {
            return;
        };
        let Some(session) = payload
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|session| !session.is_empty())
        else {
            return;
        };
        let Ok(next) = Self::counts(usage) else {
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

    fn counts(usage: &Map<String, Value>) -> Result<Counts, UsageError> {
        let input = count(usage.get("input_tokens"))?;
        let output = count(usage.get("output_tokens"))?;
        let cache_read = count_or_zero(usage.get("cached_input_tokens"))?;
        let cache_write = count_or_zero(usage.get("cache_write_input_tokens"))?;
        if cache_read + cache_write > input {
            return Err(UsageError::Invalid("缓存 token 计数无效".into()));
        }
        Ok(Counts {
            input,
            output,
            cache_read,
            cache_write,
            total: add(input, output)?,
        })
    }
}

#[cfg(test)]
mod tests;
