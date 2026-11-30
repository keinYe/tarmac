//! Rollout correlation for the shared `codex app-server` (v3 `codex-rollout.ts`). The server runs
//! threads and hooks outside the PTY, so a TUI client has no hook identity and no open rollout.
//! A PTY is tied to a rollout only on unique evidence; ambiguity never binds
//! (docs/app-hooks-usage.md, "Codex 共享后台的 rollout 关联"). Times are milliseconds since the
//! Unix epoch.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{Map, Value};
use tarmac_proto::{Activity, HOOK_BYTES};
use tarmac_sys::files;

use super::time::{civil_date, parse_iso};

/// Start evidence: a rollout created at most this long before the process started ...
pub const START_BEFORE_MS: i64 = 2000;
/// ... or at most this long after it; the window must have closed before it binds.
pub const START_AFTER_MS: i64 = 60_000;
/// Submit evidence: a user turn that starts within this long after an Enter.
pub const SUBMIT_WINDOW_MS: i64 = 5000;
const RELEVANT_MS: i64 = 90_000;
const ENTER_RETENTION_MS: i64 = 15_000;
const REFRESH_MS: i64 = 900;
const SCAN_DAYS: i64 = 7;
const DAY_MS: i64 = 86_400_000;
/// Session directories are named by the local date, which this crate cannot read; every date a
/// UTC offset up to this size could give is scanned.
const ZONE_MS: i64 = 14 * 3_600_000;
const META_LIMIT: usize = 2 * 1024 * 1024;
const META_CHUNK: usize = 64 * 1024;
const TAIL_BUDGET: u64 = 4 * 1024 * 1024;
const LINE_LIMIT: usize = 8 * 1024 * 1024;
const TURN_LIMIT: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    Started,
    Complete,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutTurn {
    pub id: Option<String>,
    pub kind: TurnKind,
    pub at: i64,
    /// Started by the user (or no trigger recorded), not by the system.
    pub user: bool,
}

/// What the user typed, as the rollout recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutPrompt {
    /// Codex's message id; the same message read twice is one prompt.
    pub id: String,
    pub at: i64,
    pub text: String,
}

/// A candidate rollout: a top-level interactive TUI thread and what was read of it so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutFile {
    /// The Codex home the file was found under.
    pub home: PathBuf,
    pub file: PathBuf,
    /// The thread's `session_meta.id`, the agent session id.
    pub id: String,
    pub cwd: String,
    pub created_at: i64,
    pub turns: Vec<RolloutTurn>,
    pub prompts: Vec<RolloutPrompt>,
}

/// One shared-mode Codex process in front of a Tarmac PTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutRun {
    /// The PTY (terminal instance) key.
    pub key: String,
    pub home: PathBuf,
    pub pid: u32,
    /// The process's working directory, compared exactly with `session_meta.cwd`.
    pub cwd: String,
    /// The process start time (stat starttime plus boot time, never elapsed time).
    pub started_at: i64,
    /// When the PTY received Enter.
    pub enters: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutBinding {
    pub file: PathBuf,
    pub id: String,
    /// Turns before this point are history and never change the state.
    pub from: i64,
    pub pid: u32,
}

/// The state a bound rollout shows (v3 `rolloutActivity`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutActivity {
    pub activity: Activity,
    pub reason: Option<&'static str>,
    pub turn_id: Option<String>,
}

fn parse_object(line: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str(line) {
        Ok(Value::Object(row)) => Some(row),
        _ => None,
    }
}

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn text<'a>(row: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

fn time(row: &Map<String, Value>, key: &str) -> Option<i64> {
    text(row, key).and_then(parse_iso)
}

pub(crate) fn root_thread(meta: &Map<String, Value>) -> bool {
    !meta.contains_key("parent_thread_id")
        && !meta.contains_key("forked_from_id")
        && !object(meta.get("source")).is_some_and(|source| source.contains_key("subagent"))
}

/// The first line of a rollout when it names a top-level interactive TUI thread: review/guardian
/// and other subagent threads carry a subagent source or a parent thread and are never candidates.
pub fn parse_rollout_meta(line: &str, home: &Path, file: &Path) -> Option<RolloutFile> {
    let row = parse_object(line)?;
    let meta = object(row.get("payload"))?;
    if text(&row, "type") != Some("session_meta")
        || text(meta, "originator") != Some("codex-tui")
        || !root_thread(meta)
    {
        return None;
    }
    let id = text(meta, "id").filter(|id| !id.is_empty())?;
    let cwd = text(meta, "cwd").filter(|cwd| Path::new(cwd).is_absolute())?;
    let created_at = time(meta, "timestamp")?;
    Some(RolloutFile {
        home: home.to_owned(),
        file: file.to_owned(),
        id: id.to_owned(),
        cwd: cwd.to_owned(),
        created_at,
        turns: Vec::new(),
        prompts: Vec::new(),
    })
}

/// What the user typed: Codex 0.170 marks it with `retained_source`; injected AGENTS.md and
/// environment context carry no such source and are skipped.
pub fn parse_rollout_prompt(line: &str) -> Option<RolloutPrompt> {
    if !line.contains("\"response_item\"") || !line.contains("\"retained_source\"") {
        return None;
    }
    let row = parse_object(line)?;
    let payload = object(row.get("payload"))?;
    let source = object(object(row.get("metadata"))?.get("retained_source"))?;
    let id = object(source.get("id"))
        .and_then(|id| text(id, "message_id"))
        .filter(|id| !id.is_empty())?;
    let at = time(&row, "timestamp")?;
    let content = payload.get("content").and_then(Value::as_array)?;
    if text(&row, "type") != Some("response_item")
        || text(payload, "type") != Some("message")
        || text(payload, "role") != Some("user")
        || source.get("complete") == Some(&Value::Bool(false))
    {
        return None;
    }
    let parts: Vec<&str> = content
        .iter()
        .filter_map(Value::as_object)
        .filter(|part| matches!(text(part, "type"), Some("input_text" | "text")))
        .filter_map(|part| text(part, "text"))
        .filter(|text| !text.is_empty())
        .collect();
    let text = parts.join("\n");
    if text.trim().is_empty() || text.len() > HOOK_BYTES {
        return None;
    }
    Some(RolloutPrompt {
        id: id.to_owned(),
        at,
        text,
    })
}

pub fn parse_rollout_turn(line: &str) -> Option<RolloutTurn> {
    if !line.contains("\"event_msg\"")
        || !["\"task_started\"", "\"task_complete\"", "\"turn_aborted\""]
            .iter()
            .any(|name| line.contains(name))
    {
        return None;
    }
    let row = parse_object(line)?;
    let payload = object(row.get("payload"))?;
    let at = time(&row, "timestamp")?;
    if text(&row, "type") != Some("event_msg") {
        return None;
    }
    let kind = match text(payload, "type")? {
        "task_started" => TurnKind::Started,
        "task_complete" => TurnKind::Complete,
        "turn_aborted" => TurnKind::Aborted,
        _ => return None,
    };
    let trigger = object(payload.get("turn_attribution")).and_then(|attribution| {
        attribution
            .get("turn_trigger")
            .map(|trigger| trigger.as_str() == Some("user"))
    });
    Some(RolloutTurn {
        id: text(payload, "turn_id")
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        kind,
        at,
        user: trigger.unwrap_or(true),
    })
}

/// The pure association step. Previous bindings survive while their process lives; a user submit
/// can rebind (resume, `/new`); start evidence applies only after its window closes, so a rollout
/// that appears late cannot be confused with another. Any ambiguity leaves a run unbound.
pub fn bind_rollouts(
    runs: &[RolloutRun],
    files: &[RolloutFile],
    previous: &HashMap<String, RolloutBinding>,
    now: i64,
) -> HashMap<String, RolloutBinding> {
    let mut next: HashMap<String, RolloutBinding> = HashMap::new();
    for run in runs {
        if let Some(kept) = previous.get(&run.key)
            && kept.pid == run.pid
            && files
                .iter()
                .any(|f| f.file == kept.file && f.home == run.home && f.cwd == run.cwd)
        {
            next.insert(run.key.clone(), kept.clone());
        }
    }
    let claimed_by_other = |next: &HashMap<String, RolloutBinding>, file: &Path, key: &str| {
        next.iter()
            .any(|(other, binding)| other != key && binding.file == file)
    };
    let local = |run: &RolloutRun| {
        files
            .iter()
            .filter(|f| f.home == run.home && f.cwd == run.cwd)
            .collect::<Vec<_>>()
    };

    for run in runs {
        let mut enters = run.enters.clone();
        enters.sort_unstable();
        for enter in enters {
            // An Enter inside the bound thread's open turn answers a menu or adds input; it never
            // starts another thread, so it cannot move the binding.
            if let Some(current) = next.get(&run.key)
                && let Some(current_file) = files.iter().find(|f| f.file == current.file)
                && open_turn_at(current_file, current.from, enter)
            {
                continue;
            }
            let window_end = enter.saturating_add(SUBMIT_WINDOW_MS);
            let starts: Vec<(&RolloutFile, &RolloutTurn)> = local(run)
                .into_iter()
                .filter(|f| !claimed_by_other(&next, &f.file, &run.key))
                .flat_map(|f| {
                    f.turns
                        .iter()
                        .filter(|t| {
                            t.kind == TurnKind::Started
                                && t.user
                                && t.at >= enter
                                && t.at <= window_end
                        })
                        .map(move |t| (f, t))
                })
                .collect();
            let owners: HashSet<&Path> = starts.iter().map(|(f, _)| f.file.as_path()).collect();
            if owners.len() != 1 {
                continue;
            }
            let competing = runs.iter().any(|other| {
                other.key != run.key
                    && other.home == run.home
                    && other.cwd == run.cwd
                    && other.enters.iter().any(|&x| {
                        starts
                            .iter()
                            .any(|(_, t)| x <= t.at && t.at.saturating_sub(x) <= SUBMIT_WINDOW_MS)
                    })
            });
            if competing {
                continue;
            }
            let file = starts[0].0;
            if next.get(&run.key).map(|binding| &binding.file) != Some(&file.file) {
                next.insert(
                    run.key.clone(),
                    RolloutBinding {
                        file: file.file.clone(),
                        id: file.id.clone(),
                        from: enter,
                        pid: run.pid,
                    },
                );
            }
        }
    }

    let in_window = |f: &RolloutFile, r: &RolloutRun| {
        f.created_at >= r.started_at.saturating_sub(START_BEFORE_MS)
            && f.created_at <= r.started_at.saturating_add(START_AFTER_MS)
    };
    for run in runs {
        if next.contains_key(&run.key) || now <= run.started_at.saturating_add(START_AFTER_MS) {
            continue;
        }
        let candidates: Vec<&RolloutFile> = local(run)
            .into_iter()
            .filter(|f| !claimed_by_other(&next, &f.file, &run.key) && in_window(f, run))
            .collect();
        let [candidate] = candidates[..] else {
            continue;
        };
        let rivals = runs.iter().any(|other| {
            other.key != run.key
                && !next.contains_key(&other.key)
                && other.home == run.home
                && other.cwd == run.cwd
                && in_window(candidate, other)
        });
        if rivals {
            continue;
        }
        next.insert(
            run.key.clone(),
            RolloutBinding {
                file: candidate.file.clone(),
                id: candidate.id.clone(),
                from: run.started_at.saturating_sub(START_BEFORE_MS),
                pid: run.pid,
            },
        );
    }
    next
}

fn open_turn_at(file: &RolloutFile, from: i64, at: i64) -> bool {
    let mut open = false;
    let mut id: Option<&str> = None;
    for turn in &file.turns {
        if turn.at < from || turn.at > at {
            continue;
        }
        if turn.kind == TurnKind::Started {
            open = true;
            id = turn.id.as_deref();
        } else if id.is_none() || turn.id.is_none() || turn.id.as_deref() == id {
            open = false;
        }
    }
    open
}

/// The state of a bound rollout: turns before `from` are history and never change it; an end
/// closes the turn it names (or any turn when either side has no id).
pub fn rollout_activity(file: &RolloutFile, from: i64) -> RolloutActivity {
    let mut open: Option<&str> = None;
    let mut result = RolloutActivity {
        activity: Activity::Running,
        reason: Some("awaiting_activity_evidence"),
        turn_id: None,
    };
    for turn in &file.turns {
        if turn.at < from {
            continue;
        }
        if turn.kind == TurnKind::Started {
            open = turn.id.as_deref();
            result = RolloutActivity {
                activity: Activity::Working,
                reason: None,
                turn_id: turn.id.clone(),
            };
        } else if open.is_none() || turn.id.is_none() || turn.id.as_deref() == open {
            result = if turn.kind == TurnKind::Complete {
                RolloutActivity {
                    activity: Activity::Waiting,
                    reason: None,
                    turn_id: turn.id.clone(),
                }
            } else {
                RolloutActivity {
                    activity: Activity::Running,
                    reason: Some("turn_interrupted"),
                    turn_id: turn.id.clone(),
                }
            };
            open = None;
        }
    }
    result
}

/// Whether `path`, a file the Codex process holds open, is its rollout (v3 `openTranscript`):
/// `…/rollout-<anything>-<36 hex digits or dashes>.jsonl`, case-insensitive.
pub fn is_rollout_path(path: &str) -> bool {
    if !Path::new(path).is_absolute() {
        return false;
    }
    let Some((_, name)) = path.rsplit_once('/') else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let Some(stem) = name
        .strip_prefix("rollout-")
        .and_then(|rest| rest.strip_suffix(".jsonl"))
    else {
        return false;
    };
    let stem = stem.as_bytes();
    let Some(split) = stem.len().checked_sub(37) else {
        return false;
    };
    let (head, id) = stem.split_at(split);
    !head.is_empty()
        && id[0] == b'-'
        && id[1..]
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() || *byte == b'-')
}

#[derive(Debug)]
enum Meta {
    /// Idle since first sight: metadata not read yet.
    Unread,
    NotCandidate,
    Candidate(RolloutFile),
}

#[derive(Debug)]
struct Tracked {
    identity: Option<(u64, u64)>,
    meta: Meta,
    /// `None` until metadata decides whether a file active at first sight is read from the start.
    offset: Option<u64>,
    pending: Vec<u8>,
}

/// The candidate rollouts under one Codex home, read incrementally across refreshes.
#[derive(Debug)]
pub struct RolloutIndex {
    home: PathBuf,
    tracked: HashMap<PathBuf, Tracked>,
}

impl RolloutIndex {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            tracked: HashMap::new(),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Scans `sessions/<date>` of the last 7 days; only files written within 90 seconds of
    /// `now`, or listed in `keep` (bound ones), are read and returned.
    pub fn refresh(&mut self, now: i64, keep: &HashSet<PathBuf>) -> Vec<RolloutFile> {
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for directory in day_directories(&self.home, now) {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            let mut names: Vec<String> = entries
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| {
                    name.len() > "rollout-.jsonl".len()
                        && name.starts_with("rollout-")
                        && name.ends_with(".jsonl")
                })
                .collect();
            names.sort();
            for name in names {
                let file = directory.join(&name);
                let Ok(info) = fs::metadata(&file) else {
                    continue;
                };
                if !info.is_file() {
                    continue;
                }
                seen.insert(file.clone());
                let modified = info
                    .modified()
                    .ok()
                    .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                    .and_then(|at| i64::try_from(at.as_millis()).ok());
                let relevant = modified.is_some_and(|at| at >= now.saturating_sub(RELEVANT_MS))
                    || keep.contains(&file);
                let identity = files::identity(&info);
                let size = info.len();
                let fresh = self.tracked.get(&file).is_none_or(|entry| {
                    entry.identity != identity || entry.offset.is_some_and(|offset| size < offset)
                });
                if fresh {
                    // An idle file remembers its size, so the first rows a later resume appends
                    // (the user's task_started among them) are read rather than skipped.
                    self.tracked.insert(
                        file.clone(),
                        Tracked {
                            identity,
                            meta: Meta::Unread,
                            offset: if relevant { None } else { Some(size) },
                            pending: Vec::new(),
                        },
                    );
                }
                if !relevant {
                    continue;
                }
                let Some(entry) = self.tracked.get_mut(&file) else {
                    continue;
                };
                if matches!(entry.meta, Meta::Unread) {
                    let meta = read_meta(&file, &self.home);
                    // A file already active at first sight: an older resumed file only contributes
                    // what is appended from now on.
                    if entry.offset.is_none() {
                        entry.offset = Some(match &meta {
                            Some(meta)
                                if meta.created_at >= now.saturating_sub(2 * RELEVANT_MS) =>
                            {
                                0
                            }
                            _ => size,
                        });
                    }
                    entry.meta = meta.map_or(Meta::NotCandidate, Meta::Candidate);
                }
                if let Tracked {
                    meta: Meta::Candidate(meta),
                    offset: Some(offset),
                    pending,
                    ..
                } = entry
                {
                    tail(&file, meta, offset, pending, size);
                    result.push(meta.clone());
                }
            }
        }
        self.tracked.retain(|file, _| seen.contains(file));
        result
    }
}

/// `sessions/YYYY/MM/DD` for the last [`SCAN_DAYS`] local dates, whatever the local zone is.
fn day_directories(home: &Path, now: i64) -> BTreeSet<PathBuf> {
    let mut directories = BTreeSet::new();
    for day in 0..SCAN_DAYS {
        for shift in [-ZONE_MS, 0, ZONE_MS] {
            let (year, month, date) = civil_date(now - day * DAY_MS + shift);
            directories.insert(
                home.join("sessions")
                    .join(year.to_string())
                    .join(format!("{month:02}"))
                    .join(format!("{date:02}")),
            );
        }
    }
    directories
}

fn read_meta(file: &Path, home: &Path) -> Option<RolloutFile> {
    let mut handle = File::open(file).ok()?;
    let mut data = Vec::new();
    let mut buffer = vec![0; META_CHUNK];
    while data.len() < META_LIMIT {
        let read = handle.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        data.extend_from_slice(&buffer[..read]);
        if let Some(end) = data.iter().position(|&byte| byte == b'\n') {
            return parse_rollout_meta(&String::from_utf8_lossy(&data[..end]), home, file);
        }
    }
    None
}

/// Reads what was appended since `offset` (at most [`TAIL_BUDGET`]); a vanished or unreadable
/// file is retried on the next refresh.
fn tail(file: &Path, meta: &mut RolloutFile, offset: &mut u64, pending: &mut Vec<u8>, size: u64) {
    if *offset >= size {
        return;
    }
    let Ok(mut handle) = File::open(file) else {
        return;
    };
    let mut chunk = Vec::new();
    if handle.seek(SeekFrom::Start(*offset)).is_err()
        || handle
            .take((size - *offset).min(TAIL_BUDGET))
            .read_to_end(&mut chunk)
            .is_err()
    {
        return;
    }
    *offset += chunk.len() as u64;
    pending.extend_from_slice(&chunk);
    let mut start = 0;
    while let Some(end) = pending[start..].iter().position(|&byte| byte == b'\n') {
        let line = String::from_utf8_lossy(&pending[start..start + end]);
        if let Some(turn) = parse_rollout_turn(&line) {
            meta.turns.push(turn);
        }
        if let Some(prompt) = parse_rollout_prompt(&line)
            && !meta.prompts.iter().any(|known| known.id == prompt.id)
        {
            meta.prompts.push(prompt);
        }
        start += end + 1;
    }
    pending.drain(..start);
    if pending.len() > LINE_LIMIT {
        pending.clear();
    }
    let excess = meta.turns.len().saturating_sub(TURN_LIMIT);
    meta.turns.drain(..excess);
    let excess = meta.prompts.len().saturating_sub(TURN_LIMIT);
    meta.prompts.drain(..excess);
}

/// Host-wide correlation: uniqueness is decided across every shared-mode Codex PTY at once.
#[derive(Debug, Default)]
pub struct CodexRolloutTracker {
    /// In report order, which decides who claims a file first.
    runs: Vec<RolloutRun>,
    indexes: HashMap<PathBuf, RolloutIndex>,
    bindings: HashMap<String, RolloutBinding>,
    files: HashMap<PathBuf, RolloutFile>,
    refreshed_at: Option<i64>,
}

impl CodexRolloutTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reports (or replaces) the PTY's current Codex process and its recent Enter times.
    pub fn report(&mut self, run: RolloutRun) {
        match self.runs.iter_mut().find(|known| known.key == run.key) {
            Some(known) => *known = run,
            None => self.runs.push(run),
        }
    }

    /// The PTY left shared mode (exit, another foreground, hooks or an open rollout appeared).
    pub fn remove(&mut self, key: &str) {
        self.runs.retain(|run| run.key != key);
        self.bindings.remove(key);
    }

    /// The PTY's binding and its file, refreshing the scan at most every 900 ms.
    pub fn resolve(&mut self, key: &str, now: i64) -> Option<(&RolloutBinding, &RolloutFile)> {
        if !self.runs.iter().any(|run| run.key == key) {
            return None;
        }
        if self
            .refreshed_at
            .is_none_or(|at| now.saturating_sub(at) >= REFRESH_MS)
        {
            self.refresh(now);
        }
        let binding = self.bindings.get(key)?;
        let file = self.files.get(&binding.file)?;
        Some((binding, file))
    }

    fn refresh(&mut self, now: i64) {
        let cutoff = now.saturating_sub(ENTER_RETENTION_MS);
        for run in &mut self.runs {
            run.enters.retain(|&at| at >= cutoff);
        }
        let keep: HashSet<PathBuf> = self
            .bindings
            .values()
            .map(|binding| binding.file.clone())
            .collect();
        let mut homes: Vec<PathBuf> = Vec::new();
        for run in &self.runs {
            if !homes.contains(&run.home) {
                homes.push(run.home.clone());
            }
        }
        let mut files = Vec::new();
        for home in &homes {
            let index = self
                .indexes
                .entry(home.clone())
                .or_insert_with(|| RolloutIndex::new(home.clone()));
            files.extend(index.refresh(now, &keep));
        }
        self.indexes.retain(|home, _| homes.contains(home));
        self.bindings = bind_rollouts(&self.runs, &files, &self.bindings, now);
        self.files = files
            .into_iter()
            .map(|file| (file.file.clone(), file))
            .collect();
        self.refreshed_at = Some(now);
    }
}

#[cfg(test)]
mod tests;
