//! Durable prompt journal (`events.jsonl`) and reading positions (`read.json`), ported from
//! `packages/daemon/src/history.ts`.
//!
//! To avoid blocking hook responses on disk fsync contention (spec section 5 / G1 finding),
//! [`SyncMode::Batched`] writes entries to the OS page cache immediately on `accept()` and flushes
//! `sync_all()` asynchronously in batches (and unconditionally on `sync()` / daemon shutdown).

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use serde::{Deserialize, Serialize};
use tarmac_agents::state::{is_prompt_event, is_subagent_event};
use tarmac_proto::{HOOK_BYTES, HistoryView, HookEnvelope, InputRecord, Provider};
use tarmac_sys::files;
use tokio::sync::Mutex as AsyncMutex;

use crate::time::{iso_now, new_uuid_v4, parse_iso};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// Writes synchronously to OS and coalesces `sync_all()` via [`HistoryStore::sync`].
    Batched,
    /// Calls `sync_all()` inside every append (used in durability unit tests).
    Immediate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptOutcome {
    pub duplicate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JournalEntry {
    v: u32,
    event_id: String,
    provider: Provider,
    agent_session_id: String,
    event_name: String,
    at: String,
    seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tarmac_session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadFileEntry {
    provider: Provider,
    session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tarmac_session_id: Option<String>,
    seq: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct ReadFile {
    v: u32,
    read: Vec<ReadFileEntry>,
}

#[derive(Debug, Clone)]
struct Group {
    records: Vec<InputRecord>,
    captured_since: String,
}

#[derive(Debug, Default)]
struct Inner {
    groups: HashMap<(Provider, String), Group>,
    seen: HashSet<String>,
    reads: HashMap<(Provider, String, Option<String>), u64>,
    seq: u64,
    initialized: bool,
    poisoned: bool,
    error: Option<String>,
    dirty: bool,
    #[cfg(test)]
    fail_sync: bool,
}

#[derive(Debug)]
pub struct HistoryStore {
    data_dir: PathBuf,
    journal_path: PathBuf,
    read_path: PathBuf,
    sync_mode: SyncMode,
    inner: StdMutex<Inner>,
    io_lock: AsyncMutex<()>,
}

impl HistoryStore {
    pub fn new(data_dir: PathBuf) -> Arc<Self> {
        Self::with_sync_mode(data_dir, SyncMode::Batched)
    }

    pub fn with_sync_mode(data_dir: PathBuf, sync_mode: SyncMode) -> Arc<Self> {
        let journal_path = data_dir.join("events.jsonl");
        let read_path = data_dir.join("read.json");
        Arc::new(Self {
            data_dir,
            journal_path,
            read_path,
            sync_mode,
            inner: StdMutex::new(Inner::default()),
            io_lock: AsyncMutex::new(()),
        })
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn last_error(&self) -> Option<String> {
        self.lock_inner().error.clone()
    }

    pub fn has_event(&self, event_id: &str) -> bool {
        self.lock_inner().seen.contains(event_id)
    }

    pub fn view(
        &self,
        provider: Provider,
        agent_session_id: &str,
        tarmac_session_id: Option<&str>,
    ) -> HistoryView {
        let inner = self.lock_inner();
        let group = inner.groups.get(&(provider, agent_session_id.to_owned()));
        let read_seq = inner
            .reads
            .get(&(
                provider,
                agent_session_id.to_owned(),
                tarmac_session_id.map(str::to_owned),
            ))
            .copied()
            .unwrap_or(0);
        let records: Vec<InputRecord> = match (group, tarmac_session_id) {
            (Some(group), Some(tid)) => group
                .records
                .iter()
                .filter(|record| record.tarmac_session_id.as_deref() == Some(tid))
                .cloned()
                .collect(),
            (Some(group), None) => group.records.clone(),
            (None, _) => Vec::new(),
        };
        let unread = records.iter().filter(|r| r.seq > read_seq).count() as u64;
        HistoryView {
            records,
            read_seq,
            unread,
            captured_since: group.map(|g| g.captured_since.clone()),
            error: inner.error.clone(),
            display_note: None,
        }
    }

    pub async fn initialize(&self) -> Result<(), String> {
        let _guard = self.io_lock.lock().await;
        {
            self.lock_inner().initialized = false;
        }
        let data_dir = self.data_dir.clone();
        let journal_path = self.journal_path.clone();
        let read_path = self.read_path.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<Inner, String> {
            files::ensure_private_data_dir(&data_dir).map_err(|e| e.to_string())?;
            let data = match fs::read(&journal_path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error.to_string()),
            };
            let usable_bytes = if data.is_empty() {
                0
            } else {
                match data.iter().rposition(|&b| b == b'\n') {
                    Some(pos) => pos + 1,
                    None => 0,
                }
            };
            let truncated = usable_bytes != data.len();
            let text = std::str::from_utf8(&data[..usable_bytes])
                .map_err(|_| "invalid UTF-8 in input journal".to_owned())?;

            let mut groups: HashMap<(Provider, String), Group> = HashMap::new();
            let mut seen = HashSet::new();
            let mut last_seq = 0u64;
            for line in text.split('\n') {
                if line.is_empty() {
                    continue;
                }
                let entry: JournalEntry = serde_json::from_str(line)
                    .map_err(|_| "invalid input journal entry".to_owned())?;
                if entry.v != 1
                    || entry.event_id.is_empty()
                    || entry.agent_session_id.is_empty()
                    || entry.event_name.is_empty()
                    || entry.at.is_empty()
                    || entry.seq <= last_seq
                    || seen.contains(&entry.event_id)
                    || entry
                        .tarmac_session_id
                        .as_deref()
                        .is_some_and(str::is_empty)
                {
                    return Err("invalid input journal entry".to_owned());
                }
                seen.insert(entry.event_id.clone());
                last_seq = entry.seq;
                apply_entry(&mut groups, &entry);
            }

            let mut reads = HashMap::new();
            match fs::read_to_string(&read_path) {
                Ok(raw) => {
                    let saved: ReadFile = serde_json::from_str(&raw)
                        .map_err(|_| "invalid reading positions".to_owned())?;
                    if saved.v != 1 {
                        return Err("invalid reading positions".to_owned());
                    }
                    for item in saved.read {
                        if item.session_id.is_empty()
                            || item.tarmac_session_id.as_deref().is_some_and(str::is_empty)
                        {
                            return Err("invalid reading position".to_owned());
                        }
                        let max_seq = groups
                            .get(&(item.provider, item.session_id.clone()))
                            .and_then(|group| {
                                group
                                    .records
                                    .iter()
                                    .filter(|record| match &item.tarmac_session_id {
                                        Some(tid) => {
                                            record.tarmac_session_id.as_deref() == Some(tid)
                                        }
                                        None => true,
                                    })
                                    .map(|record| record.seq)
                                    .max()
                            })
                            .unwrap_or(0);
                        reads.insert(
                            (item.provider, item.session_id, item.tarmac_session_id),
                            item.seq.min(max_seq),
                        );
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }

            let mut opts = OpenOptions::new();
            opts.create(true).read(true).write(true).append(true);
            let mut file = match opts.open(&journal_path) {
                Ok(f) => f,
                Err(e) => return Err(e.to_string()),
            };
            files::set_private_mode(&journal_path).map_err(|e| e.to_string())?;
            if truncated {
                file.set_len(usable_bytes as u64)
                    .map_err(|e| e.to_string())?;
                file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
            }
            file.sync_all().map_err(|e| e.to_string())?;
            files::sync_directory(&data_dir).map_err(|e| e.to_string())?;

            Ok(Inner {
                groups,
                seen,
                reads,
                seq: last_seq,
                initialized: true,
                poisoned: false,
                error: truncated.then(|| {
                    "日志末尾不完整，已保留此前完整记录；末尾未确认投递可能缺失".to_owned()
                }),
                dirty: false,
                #[cfg(test)]
                fail_sync: false,
            })
        })
        .await
        .map_err(|e| e.to_string())?;

        match result {
            Ok(next) => {
                *self.lock_inner() = next;
                Ok(())
            }
            Err(err) => {
                let msg = format!("输入记录初始化失败：{err}");
                let mut inner = self.lock_inner();
                inner.error = Some(msg.clone());
                inner.poisoned = true;
                Err(msg)
            }
        }
    }

    pub async fn accept(&self, event: &HookEnvelope) -> Result<AcceptOutcome, String> {
        let _guard = self.io_lock.lock().await;
        let next_seq = {
            let inner = self.lock_inner();
            ready_check(&inner)?;
            if event.event_id.is_empty()
                || event.instance_id.is_empty()
                || event.session_id.is_empty()
            {
                return Err("invalid hook envelope".to_owned());
            }
            let session_id = event
                .payload
                .get("session_id")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "hook requires session_id and hook_event_name".to_owned())?;
            let event_name = event
                .payload
                .get("hook_event_name")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "hook requires session_id and hook_event_name".to_owned())?;
            let payload_bytes = serde_json::to_vec(&event.payload).map_err(|e| e.to_string())?;
            if payload_bytes.len() > HOOK_BYTES {
                return Err("hook payload exceeds limit".to_owned());
            }
            if inner.seen.contains(&event.event_id) {
                return Ok(AcceptOutcome { duplicate: true });
            }
            if event_name == "UserPromptSubmit"
                && !event
                    .payload
                    .get("prompt")
                    .is_some_and(serde_json::Value::is_string)
            {
                return Err("prompt event requires prompt text".to_owned());
            }
            let prompt = if is_prompt_event(event.provider, &event.payload)
                && !is_subagent_event(&event.payload)
            {
                event
                    .payload
                    .get("prompt")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            };
            JournalEntry {
                v: 1,
                event_id: event.event_id.clone(),
                provider: event.provider,
                agent_session_id: session_id.to_owned(),
                event_name: event_name.to_owned(),
                at: iso_now(),
                seq: inner.seq + 1,
                prompt,
                tarmac_session_id: Some(event.session_id.clone()),
            }
        };
        self.append_entry(next_seq).await?;
        Ok(AcceptOutcome { duplicate: false })
    }

    pub async fn accept_prompt(
        &self,
        event_id: &str,
        provider: Provider,
        agent_session_id: &str,
        at: &str,
        prompt: &str,
        tarmac_session_id: &str,
    ) -> Result<AcceptOutcome, String> {
        let _guard = self.io_lock.lock().await;
        let entry = {
            let inner = self.lock_inner();
            ready_check(&inner)?;
            if event_id.is_empty()
                || agent_session_id.is_empty()
                || tarmac_session_id.is_empty()
                || at.is_empty()
                || parse_iso(at).is_none()
                || prompt.len() > HOOK_BYTES
            {
                return Err("invalid input record".to_owned());
            }
            if inner.seen.contains(event_id) {
                return Ok(AcceptOutcome { duplicate: true });
            }
            JournalEntry {
                v: 1,
                event_id: event_id.to_owned(),
                provider,
                agent_session_id: agent_session_id.to_owned(),
                event_name: "RolloutUserMessage".to_owned(),
                at: at.to_owned(),
                seq: inner.seq + 1,
                prompt: Some(prompt.to_owned()),
                tarmac_session_id: Some(tarmac_session_id.to_owned()),
            }
        };
        self.append_entry(entry).await?;
        Ok(AcceptOutcome { duplicate: false })
    }

    async fn append_entry(&self, entry: JournalEntry) -> Result<(), String> {
        let mut line = serde_json::to_string(&entry).map_err(|e| e.to_string())?;
        line.push('\n');
        let journal_path = self.journal_path.clone();
        let immediate = self.sync_mode == SyncMode::Immediate;
        #[cfg(test)]
        let fail_sync = self.lock_inner().fail_sync;
        #[cfg(not(test))]
        let fail_sync = false;

        let write_result = tokio::task::spawn_blocking(move || -> io::Result<()> {
            let mut file = files::open_private_append(&journal_path)?;
            file.write_all(line.as_bytes())?;
            if immediate {
                if fail_sync {
                    return Err(io::Error::other("synthetic fsync failure"));
                }
                files::sync_file(&journal_path)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?;

        match write_result {
            Ok(()) => {
                let mut inner = self.lock_inner();
                inner.seq = entry.seq;
                inner.seen.insert(entry.event_id.clone());
                if !immediate {
                    inner.dirty = true;
                }
                apply_entry(&mut inner.groups, &entry);
                Ok(())
            }
            Err(error) => {
                let msg = error.to_string();
                let mut inner = self.lock_inner();
                inner.poisoned = true;
                inner.error = Some(format!("输入记录写入失败，投递未确认：{msg}"));
                Err(msg)
            }
        }
    }

    /// Flushes any pending batched journal writes to disk.
    pub async fn sync(&self) -> Result<(), String> {
        let _guard = self.io_lock.lock().await;
        {
            let inner = self.lock_inner();
            if !inner.initialized || inner.poisoned || !inner.dirty {
                return Ok(());
            }
        }
        let journal_path = self.journal_path.clone();
        let res = tokio::task::spawn_blocking(move || files::sync_file(&journal_path))
            .await
            .map_err(|e| e.to_string())?;
        match res {
            Ok(()) => {
                self.lock_inner().dirty = false;
                Ok(())
            }
            Err(error) => {
                let msg = error.to_string();
                let mut inner = self.lock_inner();
                inner.poisoned = true;
                inner.error = Some(format!("输入记录写入失败，投递未确认：{msg}"));
                Err(msg)
            }
        }
    }

    pub async fn mark_read(
        &self,
        provider: Provider,
        agent_session_id: &str,
        seq: u64,
        tarmac_session_id: Option<&str>,
    ) -> Result<(), String> {
        let _guard = self.io_lock.lock().await;
        let (next_reads, content) = {
            let inner = self.lock_inner();
            ready_check(&inner)?;
            if agent_session_id.is_empty() {
                return Err("invalid reading position".to_owned());
            }
            let maximum = inner
                .groups
                .get(&(provider, agent_session_id.to_owned()))
                .and_then(|group| {
                    group
                        .records
                        .iter()
                        .filter(|record| match tarmac_session_id {
                            Some(tid) => record.tarmac_session_id.as_deref() == Some(tid),
                            None => true,
                        })
                        .map(|record| record.seq)
                        .max()
                })
                .unwrap_or(0);
            let bounded = seq.min(maximum);
            let mut next_reads = inner.reads.clone();
            let key = (
                provider,
                agent_session_id.to_owned(),
                tarmac_session_id.map(str::to_owned),
            );
            let prev = next_reads.get(&key).copied().unwrap_or(0);
            next_reads.insert(key, prev.max(bounded));

            let read_entries: Vec<ReadFileEntry> = next_reads
                .iter()
                .map(|((p, sid, tid), pos)| ReadFileEntry {
                    provider: *p,
                    session_id: sid.clone(),
                    tarmac_session_id: tid.clone(),
                    seq: *pos,
                })
                .collect();
            let mut json = serde_json::to_string(&ReadFile {
                v: 1,
                read: read_entries,
            })
            .map_err(|e| e.to_string())?;
            json.push('\n');
            (next_reads, json)
        };

        let data_dir = self.data_dir.clone();
        let read_path = self.read_path.clone();
        let temp = data_dir.join(format!("read-{}.tmp", new_uuid_v4()));
        let write_result = tokio::task::spawn_blocking(move || -> io::Result<()> {
            let res = (|| -> io::Result<()> {
                let mut file = files::create_new_private(&temp)?;
                file.write_all(content.as_bytes())?;
                file.sync_all()?;
                drop(file);
                fs::rename(&temp, &read_path)?;
                files::sync_directory(&data_dir)?;
                Ok(())
            })();
            if res.is_err() {
                let _ = fs::remove_file(&temp);
            }
            res
        })
        .await
        .map_err(|e| e.to_string())?;

        match write_result {
            Ok(()) => {
                self.lock_inner().reads = next_reads;
                Ok(())
            }
            Err(error) => {
                let msg = format!("阅读位置保存失败：{error}");
                self.lock_inner().error = Some(msg.clone());
                Err(msg)
            }
        }
    }
}

fn ready_check(inner: &Inner) -> Result<(), String> {
    if !inner.initialized || inner.poisoned {
        Err(inner
            .error
            .clone()
            .unwrap_or_else(|| "input history is not initialized".to_owned()))
    } else {
        Ok(())
    }
}

fn apply_entry(groups: &mut HashMap<(Provider, String), Group>, entry: &JournalEntry) {
    let key = (entry.provider, entry.agent_session_id.clone());
    let group = groups.entry(key).or_insert_with(|| Group {
        records: Vec::new(),
        captured_since: entry.at.clone(),
    });
    if let Some(prompt) = &entry.prompt {
        group.records.push(InputRecord {
            event_id: entry.event_id.clone(),
            provider: entry.provider,
            agent_session_id: entry.agent_session_id.clone(),
            seq: entry.seq,
            at: entry.at.clone(),
            prompt: prompt.clone(),
            tarmac_session_id: entry.tarmac_session_id.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value, json};
    use std::path::PathBuf;

    fn temp_dir() -> tempfile::TempDir {
        let base =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/rust-rewrite/g4/history");
        fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new()
            .prefix("h-")
            .tempdir_in(base)
            .unwrap()
    }

    fn event(name: &str, payload: Value, provider: Provider) -> HookEnvelope {
        let mut map = match payload {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        map.entry("session_id".to_owned())
            .or_insert_with(|| json!("agent-session"));
        map.insert("hook_event_name".to_owned(), json!(name));
        HookEnvelope {
            event_id: new_uuid_v4(),
            session_id: "pty".to_owned(),
            instance_id: "instance".to_owned(),
            provider,
            agent_pid: None,
            hook_pid: None,
            hook_started_at: None,
            payload: map,
        }
    }

    // history.test.ts:1
    #[tokio::test]
    async fn durable_journal_deduplicates_events_not_identical_independent_input() {
        let dir = temp_dir();
        let store = HistoryStore::with_sync_mode(dir.path().to_path_buf(), SyncMode::Immediate);
        store.initialize().await.unwrap();
        let start = event("SessionStart", json!({}), Provider::Codex);
        let first = event(
            "UserPromptSubmit",
            json!({"prompt": "same"}),
            Provider::Codex,
        );
        assert_eq!(
            store.accept(&start).await.unwrap(),
            AcceptOutcome { duplicate: false }
        );
        assert_eq!(
            store.accept(&start).await.unwrap(),
            AcceptOutcome { duplicate: true }
        );
        store.accept(&first).await.unwrap();
        assert_eq!(
            store.accept(&first).await.unwrap(),
            AcceptOutcome { duplicate: true }
        );
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "same"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        assert!(store.has_event(&start.event_id));
        let view = store.view(Provider::Codex, "agent-session", None);
        let prompts: Vec<&str> = view.records.iter().map(|r| r.prompt.as_str()).collect();
        let seqs: Vec<u64> = view.records.iter().map(|r| r.seq).collect();
        assert_eq!(prompts, ["same", "same"]);
        assert_eq!(seqs, [2, 3]);
        assert_eq!(view.unread, 2);
        let lines = fs::read_to_string(dir.path().join("events.jsonl")).unwrap();
        assert_eq!(lines.trim().split('\n').count(), 3);

        let restored = HistoryStore::new(dir.path().to_path_buf());
        restored.initialize().await.unwrap();
        assert_eq!(restored.view(Provider::Codex, "agent-session", None), view);
        assert_eq!(
            restored.accept(&first).await.unwrap(),
            AcceptOutcome { duplicate: true }
        );
    }

    // history.test.ts:2
    #[tokio::test]
    async fn rollout_prompts_use_stable_id_and_survive_restart_once() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        let at = "2026-11-20T00:00:00.000Z";
        assert_eq!(
            store
                .accept_prompt(
                    "codex-rollout:m1",
                    Provider::Codex,
                    "thread",
                    at,
                    "看下进度",
                    "pty"
                )
                .await
                .unwrap(),
            AcceptOutcome { duplicate: false }
        );
        assert_eq!(
            store
                .accept_prompt(
                    "codex-rollout:m1",
                    Provider::Codex,
                    "thread",
                    at,
                    "看下进度",
                    "pty"
                )
                .await
                .unwrap(),
            AcceptOutcome { duplicate: true }
        );
        assert!(
            store
                .accept_prompt(
                    "codex-rollout:m2",
                    Provider::Codex,
                    "thread",
                    "not a time",
                    "x",
                    "pty"
                )
                .await
                .is_err()
        );
        let view = store.view(Provider::Codex, "thread", Some("pty"));
        assert_eq!(view.records.len(), 1);
        assert_eq!(view.records[0].prompt, "看下进度");
        assert_eq!(view.records[0].at, at);
        assert_eq!(view.records[0].tarmac_session_id.as_deref(), Some("pty"));
        assert!(
            store
                .view(Provider::Codex, "thread", Some("other-pty"))
                .records
                .is_empty()
        );

        store.sync().await.unwrap();
        let restored = HistoryStore::new(dir.path().to_path_buf());
        restored.initialize().await.unwrap();
        assert_eq!(restored.view(Provider::Codex, "thread", Some("pty")), view);
        assert_eq!(
            restored
                .accept_prompt(
                    "codex-rollout:m1",
                    Provider::Codex,
                    "thread",
                    at,
                    "看下进度",
                    "pty"
                )
                .await
                .unwrap(),
            AcceptOutcome { duplicate: true }
        );
    }

    // history.test.ts:3
    #[tokio::test]
    async fn resume_joins_provider_session_while_other_agent_remains_separate() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "first"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        store
            .accept(&event(
                "SessionStart",
                json!({"source": "resume"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "resumed"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "other", "session_id": "other"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "claude"}),
                Provider::Claude,
            ))
            .await
            .unwrap();
        let p: Vec<_> = store
            .view(Provider::Codex, "agent-session", None)
            .records
            .into_iter()
            .map(|r| r.prompt)
            .collect();
        assert_eq!(p, ["first", "resumed"]);
        assert_eq!(
            store.view(Provider::Codex, "other", None).records[0].prompt,
            "other"
        );
        assert_eq!(
            store.view(Provider::Claude, "agent-session", None).records[0].prompt,
            "claude"
        );
        assert_eq!(store.view(Provider::Codex, "missing", None).unread, 0);
    }

    // history.test.ts:4
    #[tokio::test]
    async fn reading_position_survives_restart_never_goes_backward_and_clamps() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "one"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "two"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        store
            .mark_read(Provider::Codex, "agent-session", 1, None)
            .await
            .unwrap();
        assert_eq!(store.view(Provider::Codex, "agent-session", None).unread, 1);
        store
            .mark_read(Provider::Codex, "agent-session", 0, None)
            .await
            .unwrap();
        assert_eq!(
            store.view(Provider::Codex, "agent-session", None).read_seq,
            1
        );
        let restored = HistoryStore::new(dir.path().to_path_buf());
        restored.initialize().await.unwrap();
        assert_eq!(
            restored.view(Provider::Codex, "agent-session", None).unread,
            1
        );
        restored
            .mark_read(Provider::Codex, "agent-session", 999_999, None)
            .await
            .unwrap();
        assert_eq!(
            restored
                .view(Provider::Codex, "agent-session", None)
                .read_seq,
            2
        );
        restored
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "after reopen"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        assert_eq!(
            restored.view(Provider::Codex, "agent-session", None).unread,
            1
        );
    }

    // history.test.ts:5
    #[tokio::test]
    async fn multiline_and_oversized_prompt_survives_and_tool_payloads_not_logged() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        let prompt = "中文\n".repeat(150_000);
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": prompt}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        store
            .accept(&event(
                "PostToolUse",
                json!({"tool_input": {"token": "TEST_ONLY_SECRET"}, "tool_response": {"token": "TEST_ONLY_SECRET"}}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        let restored = HistoryStore::new(dir.path().to_path_buf());
        restored.initialize().await.unwrap();
        assert_eq!(
            restored
                .view(Provider::Codex, "agent-session", None)
                .records[0]
                .prompt,
            prompt
        );
        let raw = fs::read_to_string(dir.path().join("events.jsonl")).unwrap();
        assert!(!raw.contains("TEST_ONLY_SECRET"));
    }

    // history.test.ts:6
    #[tokio::test]
    async fn partial_unacknowledged_tail_is_repaired_visibly() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        let one = event(
            "UserPromptSubmit",
            json!({"prompt": "durable"}),
            Provider::Codex,
        );
        store.accept(&one).await.unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("events.jsonl"))
            .unwrap()
            .write_all(br#"{"v":1,"eventId":"unconfirmed"#)
            .unwrap();
        let restored = HistoryStore::new(dir.path().to_path_buf());
        restored.initialize().await.unwrap();
        assert!(restored.last_error().unwrap().contains("末尾不完整"));
        assert_eq!(
            restored
                .view(Provider::Codex, "agent-session", None)
                .records
                .len(),
            1
        );
        assert_eq!(
            restored.accept(&one).await.unwrap(),
            AcceptOutcome { duplicate: true }
        );
        restored
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "after repair"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        let next = HistoryStore::new(dir.path().to_path_buf());
        next.initialize().await.unwrap();
        assert_eq!(
            next.view(Provider::Codex, "agent-session", None)
                .records
                .len(),
            2
        );
    }

    // history.test.ts:7
    #[tokio::test]
    async fn complete_malformed_journal_refuses_startup_without_discarding() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "before corruption"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("events.jsonl"))
            .unwrap()
            .write_all(b"corrupted\n")
            .unwrap();
        let before = fs::read(dir.path().join("events.jsonl")).unwrap();
        let restored = HistoryStore::new(dir.path().to_path_buf());
        assert!(restored.initialize().await.is_err());
        assert_eq!(fs::read(dir.path().join("events.jsonl")).unwrap(), before);
        assert!(restored.last_error().unwrap().contains("初始化失败"));
        let err = restored
            .accept(&event("SessionStart", json!({}), Provider::Codex))
            .await
            .unwrap_err();
        assert!(err.contains("初始化失败"));
    }

    // history.test.ts:8
    #[tokio::test]
    async fn concurrent_retries_append_once_and_sequences_stay_unique() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        let shared = event(
            "UserPromptSubmit",
            json!({"prompt": "once"}),
            Provider::Codex,
        );
        let (a, b, c) = tokio::join!(
            store.accept(&shared),
            store.accept(&shared),
            store.accept(&shared)
        );
        let fresh = [a.unwrap(), b.unwrap(), c.unwrap()]
            .into_iter()
            .filter(|o| !o.duplicate)
            .count();
        assert_eq!(fresh, 1);
        for i in 0..12 {
            store
                .accept(&event(
                    "UserPromptSubmit",
                    json!({"prompt": i.to_string()}),
                    Provider::Codex,
                ))
                .await
                .unwrap();
        }
        let records = store.view(Provider::Codex, "agent-session", None).records;
        assert_eq!(records.len(), 13);
        let seqs: HashSet<u64> = records.iter().map(|r| r.seq).collect();
        assert_eq!(seqs.len(), 13);
    }

    // history.test.ts:9
    #[tokio::test]
    async fn write_failure_never_confirms_and_blocks_retry_until_reinitialized() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        let path = dir.path().join("events.jsonl");
        let saved = dir.path().join("events.saved");
        fs::rename(&path, &saved).unwrap();
        fs::create_dir(&path).unwrap();
        let input = event(
            "UserPromptSubmit",
            json!({"prompt": "not acknowledged"}),
            Provider::Codex,
        );
        assert!(store.accept(&input).await.is_err());
        assert!(!store.has_event(&input.event_id));
        let view = store.view(Provider::Codex, "agent-session", None);
        assert!(view.records.is_empty());
        assert!(view.error.unwrap().contains("投递未确认"));
        fs::remove_dir_all(&path).unwrap();
        fs::rename(&saved, &path).unwrap();
        assert!(
            store
                .accept(&input)
                .await
                .unwrap_err()
                .contains("投递未确认")
        );
        store.initialize().await.unwrap();
        assert_eq!(
            store.accept(&input).await.unwrap(),
            AcceptOutcome { duplicate: false }
        );
    }

    // history.test.ts:10
    #[tokio::test]
    async fn reading_position_failure_does_not_mark_inputs_read_in_memory() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "unread"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        fs::create_dir(dir.path().join("read.json")).unwrap();
        assert!(
            store
                .mark_read(Provider::Codex, "agent-session", 1, None)
                .await
                .is_err()
        );
        assert_eq!(store.view(Provider::Codex, "agent-session", None).unread, 1);
        assert!(store.last_error().unwrap().contains("阅读位置保存失败"));
    }

    // history.test.ts:11
    #[tokio::test]
    async fn failed_fsync_is_not_acknowledged_and_reinitialize_recovers() {
        let dir = temp_dir();
        let store = HistoryStore::with_sync_mode(dir.path().to_path_buf(), SyncMode::Immediate);
        store.initialize().await.unwrap();
        let input = event(
            "UserPromptSubmit",
            json!({"prompt": "written but not confirmed"}),
            Provider::Codex,
        );
        store.lock_inner().fail_sync = true;
        let err = store.accept(&input).await.unwrap_err();
        assert!(err.contains("synthetic fsync failure"));
        assert!(!store.has_event(&input.event_id));
        assert!(
            store
                .view(Provider::Codex, "agent-session", None)
                .records
                .is_empty()
        );
        assert!(
            store
                .accept(&input)
                .await
                .unwrap_err()
                .contains("投递未确认")
        );
        store.lock_inner().fail_sync = false;
        store.initialize().await.unwrap();
        assert!(store.has_event(&input.event_id));
        assert_eq!(
            store
                .view(Provider::Codex, "agent-session", None)
                .records
                .len(),
            1
        );
        assert_eq!(
            store.accept(&input).await.unwrap(),
            AcceptOutcome { duplicate: true }
        );
    }

    /// Regression: the daemon's periodic batched flush must not poison the journal. On Windows it
    /// once flushed through a read-only handle, failed with ERROR_ACCESS_DENIED, and every later
    /// hook was rejected, so no agent showed state or token usage.
    #[tokio::test]
    async fn batched_flush_keeps_accepting_hooks() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        for round in 0..3 {
            let input = event(
                "UserPromptSubmit",
                json!({"prompt": format!("round {round}")}),
                Provider::Kimi,
            );
            store.accept(&input).await.unwrap();
            store.sync().await.unwrap();
            assert!(store.has_event(&input.event_id));
        }
        assert_eq!(
            store
                .view(Provider::Kimi, "agent-session", None)
                .records
                .len(),
            3
        );
        assert!(store.lock_inner().error.is_none());
    }

    // history.test.ts:12
    #[tokio::test]
    async fn invalid_input_rejected_and_subagent_prompts_not_shown_as_user_input() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        assert!(
            store
                .accept(&event("UserPromptSubmit", json!({}), Provider::Codex))
                .await
                .unwrap_err()
                .contains("requires prompt")
        );
        assert!(
            store
                .accept(&event("Stop", json!({"session_id": ""}), Provider::Codex))
                .await
                .unwrap_err()
                .contains("requires session_id")
        );
        let too_big = "x".repeat(4 * 1024 * 1024);
        assert!(
            store
                .accept(&event(
                    "UserPromptSubmit",
                    json!({"prompt": too_big}),
                    Provider::Codex
                ))
                .await
                .unwrap_err()
                .contains("exceeds limit")
        );
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": "internal child prompt", "agent_id": "child"}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        assert!(
            store
                .view(Provider::Codex, "agent-session", None)
                .records
                .is_empty()
        );
        store
            .accept(&event(
                "UserPromptSubmit",
                json!({"prompt": ""}),
                Provider::Codex,
            ))
            .await
            .unwrap();
        assert_eq!(
            store.view(Provider::Codex, "agent-session", None).records[0].prompt,
            ""
        );
    }

    // history.test.ts:13
    #[tokio::test]
    async fn invalid_read_position_json_is_visible() {
        let dir = temp_dir();
        fs::write(
            dir.path().join("read.json"),
            r#"{"v":1,"read":[{"provider":"codex","sessionId":"s","seq":-1}]}"#,
        )
        .unwrap();
        let store = HistoryStore::new(dir.path().to_path_buf());
        let err = store.initialize().await.unwrap_err();
        assert!(err.contains("输入记录初始化失败"));
    }

    // history.test.ts:14
    #[tokio::test]
    async fn pty_scoped_history_and_read_positions_stay_separate_after_restart() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        let mut a = event("UserPromptSubmit", json!({"prompt": "A"}), Provider::Codex);
        a.session_id = "pty-a".to_owned();
        let mut b = event("UserPromptSubmit", json!({"prompt": "B"}), Provider::Codex);
        b.session_id = "pty-b".to_owned();
        store.accept(&a).await.unwrap();
        store.accept(&b).await.unwrap();
        assert_eq!(
            store
                .view(Provider::Codex, "agent-session", Some("pty-a"))
                .records[0]
                .prompt,
            "A"
        );
        assert_eq!(
            store
                .view(Provider::Codex, "agent-session", Some("pty-b"))
                .records[0]
                .prompt,
            "B"
        );
        store
            .mark_read(Provider::Codex, "agent-session", 9999, Some("pty-a"))
            .await
            .unwrap();

        let restored = HistoryStore::new(dir.path().to_path_buf());
        restored.initialize().await.unwrap();
        assert_eq!(
            restored
                .view(Provider::Codex, "agent-session", Some("pty-a"))
                .unread,
            0
        );
        assert_eq!(
            restored
                .view(Provider::Codex, "agent-session", Some("pty-b"))
                .unread,
            1
        );
        let legacy: Vec<_> = restored
            .view(Provider::Codex, "agent-session", None)
            .records
            .into_iter()
            .map(|r| r.prompt)
            .collect();
        assert_eq!(legacy, ["A", "B"]);
        assert!(
            restored
                .view(Provider::Codex, "agent-session", Some("new-pty"))
                .records
                .is_empty()
        );
    }

    // history.test.ts:15
    #[tokio::test]
    async fn antigravity_pre_invocation_prompt_is_journaled() {
        let dir = temp_dir();
        let store = HistoryStore::new(dir.path().to_path_buf());
        store.initialize().await.unwrap();
        let first = HookEnvelope {
            event_id: new_uuid_v4(),
            session_id: "pty-1".to_owned(),
            instance_id: "inst-1".to_owned(),
            provider: Provider::Agy,
            agent_pid: None,
            hook_pid: None,
            hook_started_at: None,
            payload: serde_json::from_value(json!({
                "session_id": "agy-conv-1",
                "hook_event_name": "PreInvocation",
                "prompt": "fix test for agy",
                "invocationNum": 0,
            }))
            .unwrap(),
        };
        let second = HookEnvelope {
            event_id: new_uuid_v4(),
            payload: serde_json::from_value(json!({
                "session_id": "agy-conv-1",
                "hook_event_name": "PreInvocation",
                "prompt": "fix test for agy",
                "invocationNum": 1,
            }))
            .unwrap(),
            ..first.clone()
        };
        assert_eq!(
            store.accept(&first).await.unwrap(),
            AcceptOutcome { duplicate: false }
        );
        assert_eq!(
            store.accept(&second).await.unwrap(),
            AcceptOutcome { duplicate: false }
        );
        let view = store.view(Provider::Agy, "agy-conv-1", Some("pty-1"));
        assert_eq!(view.records.len(), 1);
        assert_eq!(view.records[0].prompt, "fix test for agy");
        assert_eq!(view.records[0].provider, Provider::Agy);
    }
}
