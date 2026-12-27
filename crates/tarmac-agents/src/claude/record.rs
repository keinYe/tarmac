//! Claude Code transcripts, quota snapshots and accounts (the Claude branch of v3 `usage.ts` and
//! `claude-usage.ts`). Transcripts are an undocumented internal format: anything unexpected fails
//! the reader or yields nothing, never a guessed number.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tarmac_proto::{
    ContextUsage, Provider, RateLimitSource, RateLimits, RateWindow, ReasoningEffort, TokenUsage,
};

use super::{config_dir, resolve};
use crate::usage::history::{HistorySource, UsageCounts, UsageDetails};
use crate::usage::{JsonlTail, UsageError, UsageReader, add, count};
use crate::{
    AgentEnv, Payload, SessionMetadata, UsageContext, context_from_counts, parse_reasoning_effort,
};

const AGENTS_TIMEOUT: Duration = Duration::from_secs(2);
const AGENTS_BYTES: u64 = 1024 * 1024;
const CACHE_BYTES: u64 = 1024 * 1024;
const MAX_BUCKETS: usize = 1000;
/// The latest time a JavaScript `Date` can hold, in seconds.
const MAX_DATE_SECONDS: i64 = 8_640_000_000_000;
const SAFE_INTEGER: i64 = (1 << 53) - 1;

/// Runs `claude agents --json`, Claude's read-only list of live sessions. Injected so tests never
/// start a real agent.
pub trait AgentsCommand: Sync {
    /// The command's stdout when run in `cwd` with exactly `vars`; `None` when it cannot start,
    /// fails, takes longer than 2 s or prints more than 1 MiB.
    fn agents_json(&self, cwd: &Path, vars: &BTreeMap<String, String>) -> Option<Vec<u8>>;
}

/// The real `claude` on the session's `PATH`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeCli;

impl AgentsCommand for ClaudeCli {
    fn agents_json(&self, cwd: &Path, vars: &BTreeMap<String, String>) -> Option<Vec<u8>> {
        // The daemon runs this in the background: no console window on Windows.
        let mut command = tarmac_sys::process::background_command("claude");
        command
            .args(["agents", "--json"])
            .current_dir(cwd)
            .env_clear()
            .envs(vars)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().ok()?;
        let deadline = Instant::now() + AGENTS_TIMEOUT;
        let stdout = child.stdout.take();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut output = Vec::new();
            let read = stdout.map(|stdout| stdout.take(AGENTS_BYTES + 1).read_to_end(&mut output));
            let _ = sender.send(matches!(read, Some(Ok(_))).then_some(output));
        });
        let output = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
            .flatten()
            .filter(|output| output.len() as u64 <= AGENTS_BYTES);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if output.is_some() && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                _ => break None,
            }
        };
        if status.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        output.filter(|_| status.is_some_and(|status| status.success()))
    }
}

/// A live conversation's main transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    pub file: PathBuf,
    pub session_id: String,
}

/// v3 `claudeTranscript`: Claude keeps no transcript open, so the live PID → session mapping comes
/// from `claude agents --json` (it follows `/clear` and `/resume`). Exactly one row must name the
/// process; its file is looked up in the project bucket named after its working directory, else
/// in the one bucket that holds that session. Never chosen by working directory or modification
/// time.
pub fn discover(ctx: &UsageContext<'_>, command: &dyn AgentsCommand) -> Option<Transcript> {
    let output = command.agents_json(&ctx.env.cwd, &ctx.env.vars)?;
    let Ok(Value::Array(rows)) = serde_json::from_str(&String::from_utf8_lossy(&output)) else {
        return None;
    };
    let mut matches = rows.iter().filter_map(|row| {
        let row = row.as_object()?;
        if row.get("pid")?.as_f64()? != f64::from(ctx.pid) {
            return None;
        }
        let session = row.get("sessionId")?.as_str().filter(|id| is_uuid(id))?;
        let cwd = row
            .get("cwd")?
            .as_str()
            .filter(|cwd| Path::new(cwd).is_absolute())?;
        Some((session, cwd))
    });
    let (session, cwd) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let root = config_dir(ctx.env).join("projects");
    let name = format!("{session}.jsonl");
    let found = |file: PathBuf| Transcript {
        file,
        session_id: session.to_owned(),
    };
    let expected = root.join(bucket(cwd)).join(&name);
    if is_file(&expected) {
        return Some(found(expected));
    }
    // Long or non-ASCII working directories can use another bucket name; the live UUID decides.
    let entries = fs::read_dir(&root)
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if entries.len() > MAX_BUCKETS {
        return None;
    }
    let mut files = entries
        .iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| root.join(entry.file_name()).join(&name))
        .filter(|file| is_file(file));
    let file = files.next()?;
    files.next().is_none().then(|| found(file))
}

/// Claude's project bucket: every UTF-16 unit that is not an ASCII letter or digit becomes `-`.
pub(super) fn bucket(cwd: &str) -> String {
    cwd.chars()
        .flat_map(|c| {
            let (keep, units) = (c.is_ascii_alphanumeric(), c.len_utf16());
            std::iter::repeat_n(if keep { c } else { '-' }, if keep { 1 } else { units })
        })
        .collect()
}

fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|info| info.is_file())
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// The hook's `transcript_path` when there is one, else the discovered live session; the
/// discovered session must be the one hooks named.
pub(super) fn usage_reader(
    ctx: &UsageContext<'_>,
    command: &dyn AgentsCommand,
) -> Option<Box<dyn UsageReader>> {
    let expected = ctx.agent_session_id.filter(|id| !id.is_empty());
    let (file, session) = match ctx.record {
        Some(record) => (record.to_owned(), expected.map(str::to_owned)),
        None => {
            let found = discover(ctx, command)?;
            if expected.is_some_and(|id| id != found.session_id) {
                return None;
            }
            (found.file, Some(found.session_id))
        }
    };
    let reader = TranscriptReader::new(
        &file,
        ctx.agent_run_id,
        session.as_deref(),
        quota_cache(ctx.env),
    );
    reader
        .ok()
        .map(|reader| Box::new(reader) as Box<dyn UsageReader>)
}

/// The account of the run's transcript: the hook record, the statusLine's `transcript_path`, or
/// the discovered live session.
pub(super) fn account_key(
    ctx: &UsageContext<'_>,
    status_line: Option<&Payload>,
    command: &dyn AgentsCommand,
) -> Option<String> {
    if let Some(record) = ctx.record {
        return account_of(record);
    }
    let reported = status_line
        .and_then(|payload| payload.get("transcript_path"))
        .and_then(Value::as_str);
    match reported {
        Some(transcript) => account_of(Path::new(transcript)),
        None => account_of(&discover(ctx, command)?.file),
    }
}

/// v3 `claudeAccountOf`: the configuration directory (one account) of a main transcript laid out
/// as `<config>/projects/<project>/<session>.jsonl`. Taken from the file rather than the launch
/// environment, so a `CLAUDE_CONFIG_DIR` changed inside the shell cannot mix accounts.
pub fn account_of(transcript: &Path) -> Option<String> {
    if !transcript.is_absolute() {
        return None;
    }
    let file = resolve(transcript, "");
    let name = file.file_name()?.to_str()?;
    if !is_uuid(name.strip_suffix(".jsonl").unwrap_or(name)) {
        return None;
    }
    let projects = file.parent()?.parent()?;
    if projects.file_name() != Some(OsStr::new("projects")) {
        return None;
    }
    Some(projects.parent()?.display().to_string())
}

/// The token-tracker statusLine cache (`$XDG_CONFIG_HOME/token-tracker/tt-status.json`), a
/// compatibility source used only after an exact session and transcript match.
pub(super) fn quota_cache(env: &AgentEnv) -> Option<PathBuf> {
    let directory = match env.var("XDG_CONFIG_HOME") {
        Some(directory) => PathBuf::from(directory),
        None => env.home.join(".config"),
    };
    directory
        .is_absolute()
        .then(|| directory.join("token-tracker/tt-status.json"))
}

pub(super) fn cached_limits(
    cache: &Path,
    session_id: &str,
    transcript: &Path,
) -> Option<RateLimits> {
    if !fs::metadata(cache).ok()?.is_file() {
        return None;
    }
    let file = File::open(cache).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(CACHE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > CACHE_BYTES {
        return None;
    }
    let Ok(Value::Object(data)) = serde_json::from_str(&String::from_utf8_lossy(&bytes)) else {
        return None;
    };
    snapshot_limits(&data, session_id, transcript, None)
}

/// v3 `claudeSnapshotLimits`: the five-hour and seven-day windows of a statusLine snapshot that
/// names exactly `session_id` and `transcript`. `observed_at_ms` overrides the snapshot's own
/// `_received_at`.
pub(super) fn snapshot_limits(
    data: &Map<String, Value>,
    session_id: &str,
    transcript: &Path,
    observed_at_ms: Option<i64>,
) -> Option<RateLimits> {
    if data.get("session_id").and_then(Value::as_str) != Some(session_id) {
        return None;
    }
    let reported = Path::new(data.get("transcript_path")?.as_str()?);
    if !reported.is_absolute() || resolve(reported, "") != resolve(transcript, "") {
        return None;
    }
    let at = match observed_at_ms {
        Some(at) => at,
        None => parse_time(data.get("_received_at")?.as_str()?)?,
    };
    let limits = data.get("rate_limits").and_then(Value::as_object);
    let windows: Vec<RateWindow> = [("five_hour", 300), ("seven_day", 10080)]
        .into_iter()
        .filter_map(|(key, window_minutes)| {
            let bucket = limits?.get(key)?.as_object()?;
            let used_percent = bucket
                .get("used_percentage")?
                .as_f64()
                .filter(|used| (0.0..=100.0).contains(used))?;
            let resets_at = safe_integer(bucket.get("resets_at")?)
                .filter(|resets| (1..=MAX_DATE_SECONDS).contains(resets))?;
            Some(RateWindow {
                window_minutes,
                period: None,
                used_percent,
                resets_at,
            })
        })
        .collect();
    (!windows.is_empty()).then(|| RateLimits {
        observed_at: format_time(at),
        source: None,
        windows,
    })
}

fn non_empty_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn effort_from_map(map: &Map<String, Value>) -> Option<ReasoningEffort> {
    for key in [
        "reasoning_effort",
        "reasoningEffort",
        "effort",
        "effort_level",
        "effortLevel",
        "thinking_effort",
    ] {
        if let Some(effort) = non_empty_str(map, key).and_then(parse_reasoning_effort) {
            return Some(effort);
        }
    }
    None
}

fn safe_u64(value: Option<&Value>) -> Option<u64> {
    safe_integer(value?).and_then(|number| u64::try_from(number).ok())
}

/// Extracts optional model, reasoning effort and context window usage from a Claude statusLine
/// snapshot. Missing or unrecognised fields stay `None` rather than guessing.
pub(super) fn snapshot_meta(data: &Map<String, Value>) -> Option<SessionMetadata> {
    let model_obj = data.get("model").and_then(Value::as_object);
    let model = model_obj
        .and_then(|m| non_empty_str(m, "display_name").or_else(|| non_empty_str(m, "id")))
        .or_else(|| non_empty_str(data, "model"))
        .map(str::to_owned);
    let reasoning_effort = effort_from_map(data).or_else(|| model_obj.and_then(effort_from_map));
    let context = data
        .get("context_window")
        .and_then(Value::as_object)
        .and_then(parse_context_window);
    (model.is_some() || reasoning_effort.is_some() || context.is_some()).then_some(
        SessionMetadata {
            model,
            reasoning_effort,
            context,
        },
    )
}

fn parse_context_window(window: &Map<String, Value>) -> Option<ContextUsage> {
    let limit = safe_u64(window.get("context_window_size"))
        .or_else(|| safe_u64(window.get("limit_tokens")))
        .filter(|&limit| limit > 0);
    let used_percent = window
        .get("used_percentage")
        .or_else(|| window.get("used_percent"))
        .and_then(Value::as_f64)
        .filter(|pct| pct.is_finite() && (0.0..=100.0).contains(pct));

    let current_used = window
        .get("current_usage")
        .and_then(Value::as_object)
        .and_then(|usage| {
            let has_any = [
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
            ]
            .iter()
            .any(|key| usage.get(*key).is_some_and(|v| !v.is_null()));
            if !has_any {
                return None;
            }
            let input = safe_u64(usage.get("input_tokens")).unwrap_or(0);
            let cache_write = safe_u64(usage.get("cache_creation_input_tokens")).unwrap_or(0);
            let cache_read = safe_u64(usage.get("cache_read_input_tokens")).unwrap_or(0);
            add(add(input, cache_write).ok()?, cache_read).ok()
        })
        .or_else(|| safe_u64(window.get("used_tokens")));

    let used_tokens = current_used.or_else(|| match (limit, used_percent) {
        (Some(limit), Some(pct)) => Some(((pct / 100.0) * limit as f64).round() as u64),
        _ => None,
    })?;
    Some(context_from_counts(used_tokens, limit, used_percent))
}

/// A JavaScript safe integer (`2000000000.0` included, as JSON numbers are doubles there).
fn safe_integer(value: &Value) -> Option<i64> {
    let number = match value.as_i64() {
        Some(number) => number,
        None => {
            let float = value.as_f64()?;
            if float.fract() != 0.0 || float.abs() > SAFE_INTEGER as f64 {
                return None;
            }
            float as i64
        }
    };
    (number.abs() <= SAFE_INTEGER).then_some(number)
}

/// v3 `ClaudeAccountQuota`: plan quota belongs to the account, not the conversation, so the newest
/// snapshot any session of one configuration directory adopted is offered to the others.
#[derive(Debug, Clone, Default)]
pub struct AccountQuota {
    latest: HashMap<String, RateLimits>,
}

impl AccountQuota {
    /// Keeps `limits` (without its source) when it is newer than the account's snapshot.
    pub fn offer(&mut self, account: &str, limits: &RateLimits) {
        let newer = self.latest.get(account).is_none_or(|current| {
            matches!(
                (parse_time(&limits.observed_at), parse_time(&current.observed_at)),
                (Some(offered), Some(current)) if offered > current
            )
        });
        if newer {
            let limits = RateLimits {
                source: None,
                ..limits.clone()
            };
            self.latest.insert(account.to_owned(), limits);
        }
    }

    pub fn get(&self, account: &str) -> Option<&RateLimits> {
        self.latest.get(account)
    }

    /// The account's snapshot, marked [`RateLimitSource::Shared`], when it is newer than the
    /// session's `own` limits.
    pub fn shared(&self, account: &str, own: Option<&RateLimits>) -> Option<RateLimits> {
        let shared = self.latest.get(account)?;
        let newer = own.is_none_or(|own| {
            matches!(
                (parse_time(&shared.observed_at), parse_time(&own.observed_at)),
                (Some(shared), Some(own)) if shared > own
            )
        });
        newer.then(|| RateLimits {
            source: Some(RateLimitSource::Shared),
            ..shared.clone()
        })
    }
}

/// One main transcript of one conversation in one observed process: assistant responses (not
/// sidechains) summed once per message ID, a later record of a message replacing its streamed
/// usage.
pub(super) struct TranscriptReader {
    tail: JsonlTail,
    agent_run_id: String,
    expected: Option<String>,
    quota_cache: Option<PathBuf>,
    state: State,
}

#[derive(Default)]
struct State {
    session_id: Option<String>,
    messages: HashMap<String, UsageCounts>,
    latest_context_used: Option<u64>,
    latest_model: Option<String>,
    latest_effort: Option<ReasoningEffort>,
    /// Sticky until the file is replaced or truncated.
    failure: Option<String>,
}

impl TranscriptReader {
    pub(super) fn new(
        file: &Path,
        agent_run_id: &str,
        session_id: Option<&str>,
        quota_cache: Option<PathBuf>,
    ) -> Result<Self, UsageError> {
        let expected = session_id.map(str::to_owned);
        Ok(Self {
            tail: JsonlTail::new(file)?,
            agent_run_id: agent_run_id.to_owned(),
            state: State {
                session_id: expected.clone(),
                ..State::default()
            },
            expected,
            quota_cache,
        })
    }
}

impl State {
    fn line(&mut self, line: &[u8]) {
        if self.failure.is_some() || line.is_empty() {
            return;
        }
        if let Err(error) = self.parse(line) {
            self.failure = Some(error);
        }
    }

    fn parse(&mut self, line: &[u8]) -> Result<(), String> {
        let row = serde_json::from_str::<Value>(&String::from_utf8_lossy(line))
            .map_err(|_| "会话记录有一行不是合法 JSON".to_owned())?;
        let Value::Object(row) = row else {
            return Ok(());
        };
        let Some((session, id, counts)) =
            transcript_usage(&row).map_err(|error| error.to_string())?
        else {
            return Ok(());
        };
        self.identify(session)?;
        self.messages.insert(id.to_owned(), counts);
        // Claude Code writes API errors as `<synthetic>` assistant rows with zero usage; they
        // say nothing about the conversation's model, effort or context.
        let message = row.get("message").and_then(Value::as_object);
        let synthetic = row.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true)
            || message.and_then(|m| non_empty_str(m, "model")) == Some(SYNTHETIC_MODEL);
        if synthetic {
            return Ok(());
        }
        self.latest_context_used = Some(counts.input);
        if let Some(message) = message {
            if let Some(model) = non_empty_str(message, "model") {
                self.latest_model = Some(model.to_owned());
            }
            if let Some(effort) = effort_from_map(message).or_else(|| effort_from_map(&row)) {
                self.latest_effort = Some(effort);
            }
        }
        Ok(())
    }

    fn identify(&mut self, id: &str) -> Result<(), String> {
        if self.session_id.as_deref().is_some_and(|known| known != id) {
            return Err("token 记录与当前会话不匹配".into());
        }
        self.session_id = Some(id.to_owned());
        Ok(())
    }
}

/// Input includes cache reads and writes, as Claude reports them separately.
fn message_counts(usage: &Map<String, Value>) -> Result<UsageCounts, UsageError> {
    let optional = |key: &str| match usage.get(key) {
        None | Some(Value::Null) => Ok(0),
        value => count(value),
    };
    let cache_read = optional("cache_read_input_tokens")?;
    let cache_write = optional("cache_creation_input_tokens")?;
    let input = add(
        add(count(usage.get("input_tokens"))?, cache_read)?,
        cache_write,
    )?;
    let output = count(usage.get("output_tokens"))?;
    add(input, output)?;
    Ok(UsageCounts {
        input,
        output,
        cache_read,
        cache_write,
    })
}

const SYNTHETIC_MODEL: &str = "<synthetic>";

type TranscriptUsage<'a> = (&'a str, &'a str, UsageCounts);

pub(crate) fn transcript_usage(
    row: &Map<String, Value>,
) -> Result<Option<TranscriptUsage<'_>>, UsageError> {
    if row.get("type").and_then(Value::as_str) != Some("assistant")
        || row.get("isSidechain") == Some(&Value::Bool(true))
    {
        return Ok(None);
    }
    let message = row.get("message").and_then(Value::as_object);
    let Some(usage) = message
        .and_then(|message| message.get("usage"))
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    let session = row
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| UsageError::Invalid("会话记录缺少 ID".into()))?;
    let id = message
        .and_then(|message| message.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| UsageError::Invalid("token 记录缺少消息 ID".into()))?;
    Ok(Some((session, id, message_counts(usage)?)))
}

/// The model, cache lifetime and speed of a row [`transcript_usage`] accepted. `<synthetic>`
/// rows are API errors written by Claude Code, not a model.
pub(crate) fn usage_details(row: &Map<String, Value>, counts: UsageCounts) -> UsageDetails {
    let message = row.get("message");
    let usage = message.and_then(|message| message.get("usage"));
    let model = message
        .and_then(|message| message.get("model"))
        .and_then(Value::as_str)
        .filter(|model| *model != SYNTHETIC_MODEL);
    UsageDetails {
        cache_write_1h: usage
            .and_then(|usage| usage.get("cache_creation"))
            .and_then(|written| written.get("ephemeral_1h_input_tokens"))
            .and_then(Value::as_u64)
            .filter(|tokens| *tokens <= counts.cache_write)
            .unwrap_or(0),
        fast: usage
            .and_then(|usage| usage.get("speed"))
            .and_then(Value::as_str)
            == Some("fast"),
        ..UsageDetails::of_model(model)
    }
}

impl UsageReader for TranscriptReader {
    fn poll(&mut self) -> Result<Option<TokenUsage>, UsageError> {
        let restarted = Cell::new(false);
        let fresh = || State {
            session_id: self.expected.clone(),
            ..State::default()
        };
        let state = &mut self.state;
        let polled = self.tail.poll(
            || restarted.set(true),
            |line| {
                if restarted.replace(false) {
                    *state = fresh();
                }
                state.line(line);
            },
        );
        if restarted.get() {
            *state = fresh();
        }
        let polled = polled?;
        if let Some(failure) = &state.failure {
            return Err(UsageError::Invalid(failure.clone()));
        }
        let Some(session_id) = state.session_id.clone().filter(|_| polled.caught_up) else {
            return Ok(None);
        };
        if state.messages.is_empty() {
            return Ok(None);
        }
        let mut totals = UsageCounts::default();
        for counts in state.messages.values() {
            totals = UsageCounts {
                input: add(totals.input, counts.input)?,
                output: add(totals.output, counts.output)?,
                cache_read: add(totals.cache_read, counts.cache_read)?,
                cache_write: add(totals.cache_write, counts.cache_write)?,
            };
        }
        let rate_limits = self
            .quota_cache
            .as_deref()
            .and_then(|cache| cached_limits(cache, &session_id, self.tail.file()));
        let context = state
            .latest_context_used
            .map(|used| context_from_counts(used, None, None));
        Ok(Some(TokenUsage {
            provider: Provider::Claude,
            agent_session_id: session_id,
            agent_run_id: self.agent_run_id.clone(),
            input_tokens: totals.input,
            output_tokens: totals.output,
            cache_read_tokens: totals.cache_read,
            cache_write_tokens: totals.cache_write,
            total_tokens: totals.total()?,
            scope: None,
            rate_limits,
            context,
        }))
    }

    fn history_source(&self) -> Option<HistorySource> {
        let session = self.state.session_id.as_deref()?;
        let file = self.tail.file();
        if file.file_stem()?.to_str()? != session {
            return None;
        }
        let root = account_of(file)?;
        HistorySource::new(Provider::Claude, Path::new(&root), file, session)
    }

    fn session_meta(&self) -> SessionMetadata {
        SessionMetadata {
            model: self.state.latest_model.clone(),
            reasoning_effort: self.state.latest_effort,
            context: self
                .state
                .latest_context_used
                .map(|used| context_from_counts(used, None, None)),
        }
    }
}

/// `Date#toISOString()` of milliseconds since the Unix epoch.
pub(super) fn format_time(ms: i64) -> String {
    let (days, ms_of_day) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (year, month, day) = civil_from_days(days);
    let seconds = ms_of_day / 1000;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        ms_of_day % 1000
    )
}

/// The ISO 8601 forms `Date.parse` reads the same everywhere: `YYYY-MM-DD` (UTC), or a date and
/// `THH:MM[:SS[.fraction]]` with `Z` or `±HH:MM`. A time without a zone would be local time and is
/// refused rather than guessed.
pub(super) fn parse_time(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let digits = |at: usize, len: usize| -> Option<i64> {
        let part = bytes.get(at..at + len)?;
        part.iter()
            .all(u8::is_ascii_digit)
            .then(|| part.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0')))
    };
    let separator = |at: usize, byte: u8| bytes.get(at) == Some(&byte);
    let (year, month, day) = (digits(0, 4)?, digits(5, 2)?, digits(8, 2)?);
    if !separator(4, b'-') || !separator(7, b'-') {
        return None;
    }
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    let date = days_from_civil(year, month, day) * 86_400_000;
    if bytes.len() == 10 {
        return Some(date);
    }
    if !separator(10, b'T') || !separator(13, b':') {
        return None;
    }
    let (hour, minute) = (digits(11, 2)?, digits(14, 2)?);
    let mut at = 16;
    let mut second = 0;
    let mut millis = 0;
    if separator(at, b':') {
        second = digits(at + 1, 2)?;
        at += 3;
        if separator(at, b'.') {
            let start = at + 1;
            at = start;
            while bytes.get(at).is_some_and(u8::is_ascii_digit) {
                at += 1;
            }
            if at == start {
                return None;
            }
            let fraction = format!("{:0<3}", &text[start..at.min(start + 3)]);
            millis = fraction.parse::<i64>().ok()?;
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let offset = match bytes.get(at..)? {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (hours, minutes) = (digits(at + 1, 2)?, digits(at + 4, 2)?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            let offset = (hours * 60 + minutes) * 60_000;
            if *sign == b'+' { offset } else { -offset }
        }
        _ => return None,
    };
    Some(date + ((hour * 60 + minute) * 60 + second) * 1000 + millis - offset)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}
