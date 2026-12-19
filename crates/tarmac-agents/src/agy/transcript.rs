//! Token usage from Antigravity's `transcript_full.jsonl` (the agy branch of v3
//! `packages/daemon/src/usage.ts`, and `agyTranscript`). Its rows carry no conversation ID, so the
//! file is accepted only at `<brain>/<conversationId>/.system_generated/logs/transcript_full.jsonl`
//! for the current conversation.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tarmac_proto::{Provider, ReasoningEffort, TokenUsage};

use crate::usage::history::{HistorySource, UsageCounts};
use crate::usage::{JsonlTail, UsageError, UsageReader, add, count};
use crate::{SessionMetadata, context_from_counts, split_model_and_effort};

const FILE_NAME: &str = "transcript_full.jsonl";
const SAFE_INTEGER: u64 = (1 << 53) - 1;

/// The exact transcript of `session_id` under `~/.gemini/antigravity-cli/brain`, when it is a
/// file. Never falls back to a directory scan or modification time.
pub(super) fn transcript_for(session_id: &str, home: &Path) -> Option<PathBuf> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || session_id.contains(['/', '\\', '\0'])
    {
        return None;
    }
    let file = home
        .join(".gemini/antigravity-cli/brain")
        .join(session_id)
        .join(".system_generated/logs")
        .join(FILE_NAME);
    file.is_file().then_some(file)
}

fn name(path: Option<&Path>) -> Option<&str> {
    path?.file_name()?.to_str()
}

/// Whether `file` is `<…>/<session_id>/.system_generated/logs/transcript_full.jsonl`.
fn matches_session(file: &Path, session_id: &str) -> bool {
    let logs = file.parent();
    let generated = logs.and_then(Path::parent);
    let conversation = generated.and_then(Path::parent);
    !session_id.is_empty()
        && name(Some(file)) == Some(FILE_NAME)
        && name(logs) == Some("logs")
        && name(generated) == Some(".system_generated")
        && name(conversation) == Some(session_id)
}

/// What the lines read so far say: one entry per planner step, or the first failure.
#[derive(Debug, Default)]
struct Steps {
    steps: HashMap<u64, UsageCounts>,
    latest_step: Option<u64>,
    latest_context_used: Option<u64>,
    latest_model: Option<String>,
    latest_effort: Option<ReasoningEffort>,
    failure: Option<String>,
}

/// A count that may be absent or null (v3 `count(value ?? 0)`).
fn optional_count(row: &serde_json::Map<String, Value>, key: &str) -> Result<u64, UsageError> {
    match row.get(key) {
        None | Some(Value::Null) => Ok(0),
        value => count(value),
    }
}

impl Steps {
    fn clear(&mut self) {
        *self = Self::default();
    }

    fn line(&mut self, line: &[u8]) {
        if self.failure.is_some() || line.is_empty() {
            return;
        }
        if let Err(error) = self.parse(line) {
            self.failure = Some(error);
        }
    }

    /// One `PLANNER_RESPONSE` step from the model per model call; `input_tokens` excludes
    /// `cache_read_tokens`, and a repeated `step_index` replaces the earlier row.
    fn parse(&mut self, line: &[u8]) -> Result<(), String> {
        let row = match serde_json::from_str::<Value>(&String::from_utf8_lossy(line)) {
            Ok(Value::Object(row)) => row,
            Ok(_) => return Ok(()),
            Err(_) => return Err("无法解析 token 记录".into()),
        };
        if let Some((step, counts)) = planner_usage(&row).map_err(|error| error.to_string())? {
            self.steps.insert(step, counts);
            if self.latest_step.is_none_or(|prev| step >= prev) {
                self.latest_step = Some(step);
                self.latest_context_used = Some(counts.input);
                if let Some(raw_model) = row
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                {
                    let (model, effort) = split_model_and_effort(raw_model);
                    if model.is_some() {
                        self.latest_model = model;
                    }
                    self.latest_effort = effort;
                }
            }
        }
        Ok(())
    }

    fn totals(&self) -> Result<Option<UsageCounts>, UsageError> {
        if self.steps.is_empty() {
            return Ok(None);
        }
        let mut totals = UsageCounts::default();
        for step in self.steps.values() {
            totals.input = add(totals.input, step.input)?;
            totals.output = add(totals.output, step.output)?;
            totals.cache_read = add(totals.cache_read, step.cache_read)?;
        }
        add(totals.input, totals.output)?;
        Ok(Some(totals))
    }
}

pub(crate) fn planner_usage(
    row: &serde_json::Map<String, Value>,
) -> Result<Option<(u64, UsageCounts)>, UsageError> {
    if row.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE")
        || row.get("source").and_then(Value::as_str) != Some("MODEL")
        || !["input_tokens", "output_tokens", "cache_read_tokens"]
            .iter()
            .any(|key| row.contains_key(*key))
    {
        return Ok(None);
    }
    let step = row
        .get("step_index")
        .and_then(Value::as_u64)
        .filter(|step| *step <= SAFE_INTEGER)
        .ok_or_else(|| UsageError::Invalid("token 记录缺少步骤序号".into()))?;
    let cache_read = optional_count(row, "cache_read_tokens")?;
    let input = add(optional_count(row, "input_tokens")?, cache_read)?;
    let output = optional_count(row, "output_tokens")?;
    add(input, output)?;
    Ok(Some((
        step,
        UsageCounts {
            input,
            output,
            cache_read,
            cache_write: 0,
        },
    )))
}

/// Reads one conversation's transcript for one observed run.
#[derive(Debug)]
pub(super) struct TranscriptReader {
    tail: JsonlTail,
    session_id: String,
    agent_run_id: String,
    steps: Steps,
}

impl TranscriptReader {
    /// Refuses a file that is not this conversation's transcript.
    pub(super) fn new(
        file: &Path,
        session_id: &str,
        agent_run_id: &str,
    ) -> Result<Self, UsageError> {
        if !matches_session(file, session_id) {
            return Err(UsageError::Invalid("agy 记录与当前会话路径不匹配".into()));
        }
        Ok(Self {
            tail: JsonlTail::new(file)?,
            session_id: session_id.to_owned(),
            agent_run_id: agent_run_id.to_owned(),
            steps: Steps::default(),
        })
    }
}

impl UsageReader for TranscriptReader {
    fn poll(&mut self) -> Result<Option<TokenUsage>, UsageError> {
        let steps = RefCell::new(&mut self.steps);
        let polled = self.tail.poll(
            || steps.borrow_mut().clear(),
            |line| steps.borrow_mut().line(line),
        )?;
        if let Some(failure) = &self.steps.failure {
            return Err(UsageError::Invalid(failure.clone()));
        }
        if !polled.caught_up {
            return Ok(None);
        }
        let Some(totals) = self.steps.totals()? else {
            return Ok(None);
        };
        let context = self
            .steps
            .latest_context_used
            .map(|used| context_from_counts(used, None, None));
        Ok(Some(TokenUsage {
            provider: Provider::Agy,
            agent_session_id: self.session_id.clone(),
            agent_run_id: self.agent_run_id.clone(),
            input_tokens: totals.input,
            output_tokens: totals.output,
            cache_read_tokens: totals.cache_read,
            cache_write_tokens: 0,
            total_tokens: add(totals.input, totals.output)?,
            scope: None,
            rate_limits: None,
            context,
        }))
    }

    fn history_source(&self) -> Option<HistorySource> {
        let file = self.tail.file();
        HistorySource::new(
            Provider::Agy,
            file.ancestors().nth(4)?,
            file,
            &self.session_id,
        )
    }

    fn session_meta(&self) -> SessionMetadata {
        SessionMetadata {
            model: self.steps.latest_model.clone(),
            reasoning_effort: self.steps.latest_effort,
            context: self
                .steps
                .latest_context_used
                .map(|used| context_from_counts(used, None, None)),
        }
    }
}
