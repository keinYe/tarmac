//! Kimi usage and turn ends from its wire log (v3 `kimi-usage.ts` and the Kimi branch of
//! `usage.ts`): `<KIMI_CODE_HOME>/sessions/<bucket>/<sessionId>/agents/main/wire.jsonl`.

use std::cell::Cell;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use tarmac_proto::{Provider, TokenUsage};

use super::{SAFE_INTEGER, kimi_home};
use crate::usage::history::{HistorySource, UsageCounts};
use crate::usage::{JsonlTail, TurnEnd, UsageError, UsageReader, add, count};
use crate::{AgentEnv, SessionMetadata, context_from_counts};

/// At most this many turn ends are remembered; the oldest is dropped first.
const TURN_ENDS: usize = 32;
const MAX_BUCKETS: usize = 1000;

fn valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let allowed = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-');
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().all(allowed)
}

/// The wire log of exactly `session_id`: found only when one project bucket holds it. The hook's
/// session ID is authoritative; neither cwd nor modification time selects a run.
pub fn transcript(session_id: &str, env: &AgentEnv) -> Option<PathBuf> {
    if !valid_session_id(session_id) {
        return None;
    }
    let root = kimi_home(env).join("sessions");
    let entries = fs::read_dir(&root)
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if entries.len() > MAX_BUCKETS {
        return None;
    }
    let mut found = entries
        .iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| {
            root.join(entry.file_name())
                .join(session_id)
                .join("agents/main/wire.jsonl")
        })
        .filter(|file| fs::metadata(file).is_ok_and(|info| info.is_file()));
    match (found.next(), found.next()) {
        (Some(file), None) => Some(file),
        _ => None,
    }
}

/// What the lines read so far say; dropped whenever the file is replaced or truncated.
#[derive(Debug, Default)]
struct State {
    totals: Option<UsageCounts>,
    latest_context_used: Option<u64>,
    latest_model: Option<String>,
    turn_ends: VecDeque<(u64, TurnEnd)>,
    /// A failure stays until the file is replaced (v3 `failure`).
    failure: Option<Failure>,
}

#[derive(Debug, Clone)]
enum Failure {
    Invalid(String),
    LineTooLong,
}

impl Failure {
    fn error(&self) -> UsageError {
        match self {
            Self::Invalid(message) => UsageError::Invalid(message.clone()),
            Self::LineTooLong => UsageError::LineTooLong,
        }
    }
}

/// An optional count: absent or `null` is 0, anything else must be a valid count.
fn optional_count(usage: &Map<String, Value>, key: &str) -> Result<u64, UsageError> {
    match usage.get(key) {
        None | Some(Value::Null) => Ok(0),
        value => count(value),
    }
}

fn safe_u64(value: Option<&Value>) -> Option<u64> {
    value
        .and_then(Value::as_u64)
        .filter(|value| *value <= SAFE_INTEGER)
}

impl State {
    fn line(&mut self, line: &[u8]) {
        if self.failure.is_some() || line.is_empty() {
            return;
        }
        if let Err(error) = self.parse(line) {
            self.failure = Some(Failure::Invalid(error.to_string()));
        }
    }

    fn parse(&mut self, line: &[u8]) -> Result<(), UsageError> {
        let value: Value = serde_json::from_slice(line)
            .map_err(|_| UsageError::Invalid("无法解析 token 记录".into()))?;
        let Value::Object(row) = value else {
            return Ok(());
        };
        match row.get("type").and_then(Value::as_str) {
            Some("turn.ended") => {
                self.turn_ended(&row);
                Ok(())
            }
            Some("usage.record") => self.usage(&row),
            _ => Ok(()),
        }
    }

    /// Only the main agent's turns: subagents have their own turn numbers.
    fn turn_ended(&mut self, row: &Map<String, Value>) {
        let main = row
            .get("agentId")
            .is_none_or(|agent| agent.as_str() == Some("main"));
        let turn = safe_u64(row.get("turnId"));
        let reason = row.get("reason").and_then(Value::as_str);
        let time = safe_u64(row.get("time"));
        let (true, Some(turn), Some(reason), Some(time)) = (main, turn, reason, time) else {
            return;
        };
        self.turn_ends.retain(|(known, _)| *known != turn);
        self.turn_ends.push_back((
            turn,
            TurnEnd {
                reason: reason.to_owned(),
                time,
            },
        ));
        if self.turn_ends.len() > TURN_ENDS {
            self.turn_ends.pop_front();
        }
    }

    /// One model request's increment; non-cached input, cache reads and cache writes add up to
    /// the input total.
    fn usage(&mut self, row: &Map<String, Value>) -> Result<(), UsageError> {
        let Some(counts) = wire_usage(row)? else {
            return Ok(());
        };
        let sum = self.totals.unwrap_or_default();
        let sum = UsageCounts {
            input: add(sum.input, counts.input)?,
            output: add(sum.output, counts.output)?,
            cache_read: add(sum.cache_read, counts.cache_read)?,
            cache_write: add(sum.cache_write, counts.cache_write)?,
        };
        sum.total()?;
        self.totals = Some(sum);
        // Totals count every request; the current context and model are the main agent's only,
        // like `turn_ended`.
        if row
            .get("agentId")
            .is_some_and(|agent| agent.as_str() != Some("main"))
        {
            return Ok(());
        }
        self.latest_context_used = Some(counts.input);
        if let Some(model) = row
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            self.latest_model = Some(model.to_owned());
        }
        Ok(())
    }
}

pub(crate) fn wire_usage(row: &Map<String, Value>) -> Result<Option<UsageCounts>, UsageError> {
    if row.get("type").and_then(Value::as_str) != Some("usage.record") {
        return Ok(None);
    }
    let Some(Value::Object(usage)) = row.get("usage") else {
        return Ok(None);
    };
    if ![
        "inputOther",
        "output",
        "inputCacheRead",
        "inputCacheCreation",
    ]
    .iter()
    .any(|key| usage.contains_key(*key))
    {
        return Ok(None);
    }
    let cache_read = optional_count(usage, "inputCacheRead")?;
    let cache_write = optional_count(usage, "inputCacheCreation")?;
    let input = add(
        add(optional_count(usage, "inputOther")?, cache_read)?,
        cache_write,
    )?;
    let output = optional_count(usage, "output")?;
    add(input, output)?;
    Ok(Some(UsageCounts {
        input,
        output,
        cache_read,
        cache_write,
    }))
}

/// Reads one Kimi conversation's wire log: the sum of its `usage.record` increments, and the
/// main agent's `turn.ended` records (the supplementary end for a missing Stop hook).
#[derive(Debug)]
pub struct WireReader {
    tail: JsonlTail,
    agent_run_id: String,
    session_id: String,
    state: State,
}

impl WireReader {
    /// `file` must be `…/<session_id>/agents/main/wire.jsonl`.
    pub fn new(agent_run_id: &str, file: &Path, session_id: &str) -> Result<Self, UsageError> {
        let name = |path: Option<&Path>| {
            path.and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        };
        let parent = file.parent();
        let agents = parent.and_then(Path::parent);
        let session = agents.and_then(Path::parent);
        if session_id.is_empty()
            || name(Some(file)).as_deref() != Some("wire.jsonl")
            || name(parent).as_deref() != Some("main")
            || name(agents).as_deref() != Some("agents")
            || name(session).as_deref() != Some(session_id)
        {
            return Err(UsageError::Invalid("Kimi 记录与当前会话路径不匹配".into()));
        }
        Ok(Self {
            tail: JsonlTail::new(file)?,
            agent_run_id: agent_run_id.to_owned(),
            session_id: session_id.to_owned(),
            state: State::default(),
        })
    }

    pub fn file(&self) -> &Path {
        self.tail.file()
    }
}

impl UsageReader for WireReader {
    fn poll(&mut self) -> Result<Option<TokenUsage>, UsageError> {
        let state = &mut self.state;
        let restarted = Cell::new(false);
        let polled = self.tail.poll(
            || restarted.set(true),
            |line| {
                if restarted.replace(false) {
                    *state = State::default();
                }
                state.line(line);
            },
        );
        if restarted.get() {
            *state = State::default();
        }
        let polled = match polled {
            Ok(polled) => polled,
            Err(UsageError::LineTooLong) => {
                state.failure = Some(Failure::LineTooLong);
                return Err(UsageError::LineTooLong);
            }
            Err(error) => return Err(error),
        };
        if let Some(failure) = &state.failure {
            return Err(failure.error());
        }
        let (true, Some(totals)) = (polled.caught_up, state.totals) else {
            return Ok(None);
        };
        let context = state
            .latest_context_used
            .map(|used| context_from_counts(used, None, None));
        Ok(Some(TokenUsage {
            provider: Provider::Kimi,
            agent_session_id: self.session_id.clone(),
            agent_run_id: self.agent_run_id.clone(),
            input_tokens: totals.input,
            output_tokens: totals.output,
            cache_read_tokens: totals.cache_read,
            cache_write_tokens: totals.cache_write,
            total_tokens: totals.total()?,
            scope: None,
            rate_limits: None,
            context,
        }))
    }

    fn history_source(&self) -> Option<HistorySource> {
        let file = self.tail.file();
        let sessions = file.ancestors().nth(5)?;
        if sessions.file_name()?.to_str()? != "sessions" {
            return None;
        }
        HistorySource::new(Provider::Kimi, sessions.parent()?, file, &self.session_id)
    }

    fn turn_end(&self, turn: u64) -> Option<TurnEnd> {
        self.state
            .turn_ends
            .iter()
            .find(|(known, _)| *known == turn)
            .map(|(_, end)| end.clone())
    }

    fn session_meta(&self) -> SessionMetadata {
        SessionMetadata {
            model: self.state.latest_model.clone(),
            reasoning_effort: None,
            context: self
                .state
                .latest_context_used
                .map(|used| context_from_counts(used, None, None)),
        }
    }
}

#[cfg(test)]
mod tests;
