//! Replayable statistics from an already associated usage source. The live titlebar reader
//! continues to own its own totals and quota state.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tarmac_proto::Provider;

use super::{JsonlTail, Piece, UsageError, add};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl UsageCounts {
    pub fn total(self) -> Result<u64, UsageError> {
        add(self.input, self.output)
    }

    fn delta(self, previous: Self) -> Option<Self> {
        let delta = Self {
            input: self.input.checked_sub(previous.input)?,
            output: self.output.checked_sub(previous.output)?,
            cache_read: self.cache_read.checked_sub(previous.cache_read)?,
            cache_write: self.cache_write.checked_sub(previous.cache_write)?,
        };
        (delta.cache_read + delta.cache_write <= delta.input).then_some(delta)
    }
}

/// What prices a request besides its token counts. Anything the source does not state is empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDetails {
    pub model: Option<String>,
    /// The part of `cache_write` kept for one hour (Claude only).
    pub cache_write_1h: u64,
    pub fast: bool,
}

impl UsageDetails {
    pub(crate) fn of_model(raw: Option<&str>) -> Self {
        Self {
            model: raw
                .map(str::trim)
                .filter(|model| {
                    !model.is_empty()
                        && model.len() <= MODEL_BYTES
                        && !model.contains(char::is_control)
                })
                .map(str::to_owned),
            ..Self::default()
        }
    }
}

const MODEL_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConversationKey {
    pub provider: Provider,
    pub source_namespace: [u8; 32],
    pub native_id: String,
}

impl ConversationKey {
    pub fn new(provider: Provider, root: &Path, native_id: &str) -> Option<Self> {
        if !root.is_absolute() || native_id.is_empty() {
            return None;
        }
        let root = root.canonicalize().ok()?;
        Some(Self {
            provider,
            source_namespace: Sha256::digest(root.as_os_str().as_encoded_bytes()).into(),
            native_id: native_id.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RecordKey {
    Message(String),
    Step(u64),
    StreamOffset(u64),
    CodexHook(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordTime {
    Event(i64),
    Observed(i64),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub key: RecordKey,
    pub counts: UsageCounts,
    pub time: RecordTime,
    pub project_path: Option<String>,
    pub details: UsageDetails,
}

impl UsageRecord {
    /// Codex currently exposes no shared request ID between these sources. Exclude ambiguous
    /// overlap once a usable rollout exists; the store can retain the original hook record.
    pub fn included(&self, has_rollout: bool) -> bool {
        !has_rollout || !matches!(self.key, RecordKey::CodexHook(_))
    }
}

/// Created by an existing usage reader after it determines the conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySource {
    pub conversation: ConversationKey,
    file: PathBuf,
}

impl HistorySource {
    pub(crate) fn new(provider: Provider, root: &Path, file: &Path, id: &str) -> Option<Self> {
        let file = file.canonicalize().ok()?;
        let root = root.canonicalize().ok()?;
        if !file.starts_with(&root) || !file.is_file() {
            return None;
        }
        let file_id = match provider {
            Provider::Claude => file.file_stem(),
            Provider::Agy | Provider::Kimi => file.ancestors().nth(3)?.file_name(),
            Provider::Codex => None, // The collector verifies session_meta before counting.
        };
        if provider != Provider::Codex && file_id.and_then(|name| name.to_str()) != Some(id) {
            return None;
        }
        Some(Self {
            conversation: ConversationKey::new(provider, &root, id)?,
            file,
        })
    }

    pub fn open(&self, checkpoint: Option<HistoryCheckpoint>) -> Result<HistoryReader, UsageError> {
        if checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.conversation != self.conversation)
        {
            return Err(UsageError::Invalid("用量进度与当前对话不匹配".into()));
        }
        let mut tail = JsonlTail::new(&self.file)?;
        tail.track_append_anchors();
        Ok(HistoryReader {
            source: self.clone(),
            tail,
            state: Scan::default(),
            checkpoint,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCheckpoint {
    pub conversation: ConversationKey,
    pub end: u64,
    pub prefix_hash: [u8; 32],
    pub initial_end: u64,
    pub file_identity: Option<(u64, u64)>,
    pub codex_baseline: Option<UsageCounts>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_gap: bool,
}

#[derive(Debug)]
pub struct HistoryBatch {
    /// Upsert by `(conversation, key)`. A revision changes counts; an existing occurrence's
    /// date and project stay with the original record.
    pub records: Vec<UsageRecord>,
    /// Commit with the records. `None` means the previously committed prefix is still being
    /// checked; there is no replacement checkpoint yet.
    pub checkpoint: Option<HistoryCheckpoint>,
    pub caught_up: bool,
}

pub struct HistoryReader {
    source: HistorySource,
    tail: JsonlTail,
    state: Scan,
    checkpoint: Option<HistoryCheckpoint>,
}

#[derive(Default)]
struct Scan {
    initial_end: Option<u64>,
    live_start: u64,
    end: u64,
    hash: Sha256,
    /// `hash` with the read part of a skipped line, which `end` does not cover yet.
    skipped: Option<Sha256>,
    replay: Option<HistoryCheckpoint>,
    prefix_changed: bool,
    has_gap: bool,
    claude_project: Option<String>,
    codex: CodexScan,
    failure: Option<String>,
}

impl HistoryReader {
    /// Reads a bounded batch. If writing it fails, reopen with the last committed checkpoint.
    /// `project` must have been active over the appended interval. It is used only for bytes
    /// written after this reader opened, not for backlog read after a reopen.
    pub fn poll(
        &mut self,
        observed_at: i64,
        project: Option<&Path>,
    ) -> Result<HistoryBatch, UsageError> {
        if self.source.file.canonicalize()? != self.source.file {
            return Err(UsageError::Invalid("用量日志的来源路径已变更".into()));
        }
        let conversation = &self.source.conversation;
        let positioned = matches!(conversation.provider, Provider::Codex | Provider::Kimi);
        let state = RefCell::new(&mut self.state);
        let mut records = Vec::new();
        let polled = self.tail.poll_positioned(
            |restarted, size| {
                let mut state = state.borrow_mut();
                if restarted || state.initial_end.is_none() {
                    let prior = self.checkpoint.as_ref();
                    **state = Scan {
                        initial_end: Some(prior.map_or(size, |checkpoint| checkpoint.initial_end)),
                        live_start: size,
                        replay: prior.filter(|checkpoint| checkpoint.end > 0).cloned(),
                        has_gap: state.has_gap
                            || prior.is_some_and(|checkpoint| checkpoint.has_gap),
                        ..Scan::default()
                    };
                }
            },
            |piece| {
                let mut state = state.borrow_mut();
                if state.failure.is_some() {
                    return;
                }
                let (start, bytes) = match piece {
                    Piece::Line { start, bytes } => (start, bytes),
                    Piece::Skipped { bytes, end } => return state.skip(bytes, end),
                };
                match state.line(
                    conversation,
                    start,
                    bytes,
                    observed_at,
                    project,
                    &mut records,
                ) {
                    Ok(()) => {}
                    Err(LineError::Damaged) => {
                        state.has_gap = true;
                        state.claude_project = None;
                        state.codex.project = None;
                        state.codex.model = None;
                        state.codex.uncertain_interval = true;
                    }
                    Err(LineError::Unverified(error)) => state.failure = Some(error.to_owned()),
                }
            },
        );
        let polled = match polled {
            Ok(polled) => polled,
            Err(error) => {
                self.tail = JsonlTail::new(&self.source.file)?;
                self.tail.track_append_anchors();
                self.state = Scan {
                    has_gap: self.state.has_gap,
                    ..Scan::default()
                };
                return Err(error);
            }
        };
        if let Some(error) = &self.state.failure {
            return Err(UsageError::Invalid(error.clone()));
        }
        if self.state.prefix_changed || (self.state.replay.is_some() && polled.caught_up) {
            if !positioned {
                // Native keys survive a rewrite. Re-read from zero while an unchanged
                // prefix skips already committed revisions on ordinary reopen.
                self.checkpoint = None;
                self.tail = JsonlTail::new(&self.source.file)?;
                self.tail.track_append_anchors();
                self.state = Scan {
                    has_gap: self.state.has_gap,
                    ..Scan::default()
                };
                return Ok(HistoryBatch {
                    records: Vec::new(),
                    checkpoint: None,
                    caught_up: false,
                });
            }
            return Err(UsageError::Invalid("用量记录的已采集前缀已变更".into()));
        }
        let checkpoint = self.state.replay.is_none().then(|| HistoryCheckpoint {
            conversation: conversation.clone(),
            end: self.state.end,
            prefix_hash: self.state.hash.clone().finalize().into(),
            initial_end: self.state.initial_end.unwrap_or_default(),
            file_identity: self.tail.identity,
            codex_baseline: self.state.codex.high_water,
            has_gap: self.state.has_gap,
        });
        if let Some(checkpoint) = &checkpoint {
            self.checkpoint = Some(checkpoint.clone());
        }
        Ok(HistoryBatch {
            records,
            checkpoint,
            caught_up: polled.caught_up,
        })
    }
}

enum LineError {
    Damaged,
    Unverified(&'static str),
}

impl Scan {
    /// Moves behind a complete line that `hash` covers.
    fn advance(&mut self, end: u64) {
        self.end = end;
        if let Some(prior) = &self.replay
            && end >= prior.end
        {
            let hash: [u8; 32] = self.hash.clone().finalize().into();
            if end == prior.end && hash == prior.prefix_hash {
                self.replay = None;
            } else {
                self.prefix_changed = true;
            }
        }
    }

    /// Part of an over-long line: verified like any other, but not parsed.
    fn skip(&mut self, bytes: &[u8], end: Option<u64>) {
        if self.prefix_changed {
            return;
        }
        let mut hash = self.skipped.take().unwrap_or_else(|| self.hash.clone());
        hash.update(bytes);
        if let Some(end) = end {
            self.hash = hash;
            self.advance(end);
        } else {
            self.skipped = Some(hash);
        }
    }

    fn line(
        &mut self,
        conversation: &ConversationKey,
        start: u64,
        bytes: &[u8],
        observed_at: i64,
        project: Option<&Path>,
        records: &mut Vec<UsageRecord>,
    ) -> Result<(), LineError> {
        if self.prefix_changed {
            return Ok(());
        }
        self.hash.update(bytes);
        self.hash.update(b"\n");
        let rechecking = self.replay.is_some();
        self.advance(start + bytes.len() as u64 + 1);
        if self.prefix_changed || bytes.is_empty() {
            return Ok(());
        }
        let Value::Object(row) = serde_json::from_slice(bytes).map_err(|_| LineError::Damaged)?
        else {
            return Err(LineError::Damaged);
        };
        let from_append = start >= self.initial_end.unwrap_or_default();
        let raw_time = match conversation.provider {
            Provider::Kimi => epoch_ms(row.get("time")),
            _ => event_time(row.get("timestamp")),
        };
        let time = raw_time.map_or_else(
            || {
                if from_append {
                    RecordTime::Observed(observed_at)
                } else {
                    RecordTime::Unknown
                }
            },
            RecordTime::Event,
        );
        let project = absolute_project(row.get("cwd")).or_else(|| {
            (start >= self.live_start)
                .then_some(project)
                .flatten()
                .and_then(project_path)
        });
        let row = match conversation.provider {
            Provider::Claude => {
                if row.get("type").and_then(Value::as_str) == Some("user")
                    && row.get("isSidechain") != Some(&Value::Bool(true))
                    && row.get("sessionId").and_then(Value::as_str)
                        == Some(conversation.native_id.as_str())
                {
                    self.claude_project = absolute_project(row.get("cwd"));
                }
                if row.get("type").and_then(Value::as_str) == Some("assistant")
                    && row.get("isSidechain") != Some(&Value::Bool(true))
                    && row
                        .get("message")
                        .and_then(|message| message.get("usage"))
                        .is_some_and(Value::is_object)
                    && row
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty() && id != conversation.native_id)
                {
                    return Err(LineError::Unverified("token 记录与当前会话不匹配"));
                }
                crate::claude::transcript_usage(&row)
                    .map_err(|_| LineError::Damaged)?
                    .map(|(session, id, counts)| {
                        debug_assert_eq!(session, conversation.native_id);
                        let project = project.or_else(|| self.claude_project.clone());
                        let details = crate::claude::usage_details(&row, counts);
                        (
                            RecordKey::Message(id.to_owned()),
                            counts,
                            time,
                            project,
                            details,
                        )
                    })
            }
            Provider::Agy => crate::agy::planner_usage(&row)
                .map_err(|_| LineError::Damaged)?
                .map(|(step, counts)| {
                    let model = row.get("model").and_then(Value::as_str);
                    let model = model.and_then(|raw| crate::split_model_and_effort(raw).0);
                    let details = UsageDetails::of_model(model.as_deref());
                    (RecordKey::Step(step), counts, time, project, details)
                }),
            Provider::Kimi => crate::kimi::wire_usage(&row)
                .map_err(|_| LineError::Damaged)?
                .map(|counts| {
                    let details = UsageDetails::of_model(row.get("model").and_then(Value::as_str));
                    (
                        RecordKey::StreamOffset(start),
                        counts,
                        time,
                        project,
                        details,
                    )
                }),
            Provider::Codex => self
                .codex
                .record(&row, conversation, start, time, project)?,
        };
        if !rechecking && let Some((key, counts, time, project_path, details)) = row {
            records.push(UsageRecord {
                key,
                counts,
                time,
                project_path,
                details,
            });
        }
        Ok(())
    }
}

fn event_time(value: Option<&Value>) -> Option<i64> {
    let text = value?.as_str()?;
    (text.len() > 10)
        .then(|| crate::codex::parse_iso(text))
        .flatten()
}

/// Epoch milliseconds. A value in any other unit falls outside this range (2001 to 2286).
fn epoch_ms(value: Option<&Value>) -> Option<i64> {
    value?
        .as_i64()
        .filter(|at| (1_000_000_000_000..10_000_000_000_000).contains(at))
}

pub(crate) fn absolute_project(value: Option<&Value>) -> Option<String> {
    project_path(Path::new(value?.as_str()?))
}

pub(crate) fn project_path(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    (path.is_absolute() && !text.contains('\0')).then(|| text.to_owned())
}

type ParsedRecord = (
    RecordKey,
    UsageCounts,
    RecordTime,
    Option<String>,
    UsageDetails,
);

#[derive(Default)]
struct CodexScan {
    metadata_seen: bool,
    first_project: Option<String>,
    project: Option<String>,
    model: Option<String>,
    original_start: Option<i64>,
    high_water: Option<UsageCounts>,
    uncertain_interval: bool,
    last_event_time: Option<i64>,
}

impl CodexScan {
    fn record(
        &mut self,
        row: &Map<String, Value>,
        conversation: &ConversationKey,
        offset: u64,
        time: RecordTime,
        project: Option<String>,
    ) -> Result<Option<ParsedRecord>, LineError> {
        let kind = row.get("type").and_then(Value::as_str);
        let payload = row.get("payload").and_then(Value::as_object);
        if kind == Some("session_meta") {
            let get = |key| payload.and_then(|payload| payload.get(key));
            if get("id").and_then(Value::as_str) != Some(conversation.native_id.as_str()) {
                return Err(LineError::Unverified("token 记录与当前会话不匹配"));
            }
            if !payload.is_some_and(crate::codex::root_thread) {
                return Err(LineError::Unverified("Codex 记录不是独立的主对话"));
            }
            self.metadata_seen = true;
            self.original_start = (offset == 0)
                .then(|| event_time(row.get("timestamp")))
                .flatten();
            self.first_project = absolute_project(get("cwd"));
            self.project = None;
            self.model = None;
            return Ok(None);
        }
        if kind == Some("turn_context") {
            let get = |key| payload.and_then(|payload| payload.get(key));
            self.project = absolute_project(get("cwd"));
            self.model = UsageDetails::of_model(get("model").and_then(Value::as_str)).model;
        }
        if kind == Some("event_msg")
            && matches!(
                payload
                    .and_then(|value| value.get("type"))
                    .and_then(Value::as_str),
                Some("task_complete" | "turn_aborted")
            )
        {
            self.project = None;
        }
        let Some(payload) = payload.filter(|payload| {
            kind == Some("event_msg")
                && payload.get("type").and_then(Value::as_str) == Some("token_count")
        }) else {
            return Ok(None);
        };
        let Some(info) = payload.get("info").and_then(Value::as_object) else {
            return Ok(None);
        };
        let Some(usage) = info.get("total_token_usage").and_then(Value::as_object) else {
            return Ok(None);
        };
        if !self.metadata_seen {
            return Err(LineError::Unverified("token 记录缺少会话关联"));
        }
        let counts = crate::codex::rollout_usage_counts(usage).map_err(|_| LineError::Damaged)?;
        let mut project = self.project.clone().or(project);
        // An interval that may span unseen requests names no single model, as with its project.
        let mut model = self.model.clone();
        let event = match time {
            RecordTime::Event(at) => Some(at),
            _ => None,
        };
        let in_order =
            !matches!((self.last_event_time, event), (Some(previous), Some(at)) if at < previous);
        let (counts, time) = if let Some(previous) = self.high_water {
            let Some(delta) = counts.delta(previous) else {
                self.uncertain_interval = true;
                return Ok(None);
            };
            if delta == UsageCounts::default() {
                return Ok(None);
            }
            self.high_water = Some(counts);
            let time = if std::mem::take(&mut self.uncertain_interval) {
                project = None;
                model = None;
                RecordTime::Unknown
            } else if !in_order {
                RecordTime::Unknown
            } else {
                time
            };
            (delta, time)
        } else {
            self.high_water = Some(counts);
            let first_request = info
                .get("last_token_usage")
                .and_then(Value::as_object)
                .and_then(|value| crate::codex::rollout_usage_counts(value).ok())
                == Some(counts);
            if !std::mem::take(&mut self.uncertain_interval)
                && first_request
                && matches!((self.original_start, event), (Some(start), Some(at)) if start <= at)
            {
                project = project.or_else(|| self.first_project.clone());
                (counts, time)
            } else {
                project = None;
                model = None;
                (counts, RecordTime::Unknown)
            }
        };
        if in_order && event.is_some() {
            self.last_event_time = event;
        }
        Ok(Some((
            RecordKey::StreamOffset(offset),
            counts,
            time,
            project,
            UsageDetails {
                model,
                ..UsageDetails::default()
            },
        )))
    }
}

#[cfg(test)]
mod tests;
