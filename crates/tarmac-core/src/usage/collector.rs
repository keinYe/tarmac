//! A single blocking worker owns each daemon's SQLite writer and history readers.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tarmac_agents::usage::UsageError;
use tarmac_agents::usage::history::{
    ConversationKey, HistoryBatch, HistoryCheckpoint, HistoryReader, HistorySource, UsageRecord,
};
use tarmac_proto::Provider;
use tokio::task::JoinHandle;

use crate::log::DaemonLog;

use super::store::UsageStore;
use super::{CollectionState, UsageStats, UsageStatus};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const BACKFILL_INTERVAL: Duration = Duration::from_millis(10);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// Rereading a failing log means reading all of it, so its retries grow apart up to this.
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const COMMANDS_PER_PASS: usize = 128;

#[derive(Default)]
pub(crate) struct UsageCollector {
    sender: Mutex<Option<mpsc::Sender<Command>>>,
}

enum Command {
    Watch {
        instance: String,
        source: HistorySource,
        project: PathBuf,
    },
    Leave(String),
    Hook {
        home: PathBuf,
        native_id: String,
        record: UsageRecord,
    },
    Stop,
}

impl UsageCollector {
    pub(crate) fn start(
        &self,
        stats: UsageStats,
        log: Arc<DaemonLog>,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> JoinHandle<()> {
        let (sender, receiver) = mpsc::channel();
        *self.sender.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
        tokio::task::spawn_blocking(move || Worker::new(stats, log, clock).run(receiver))
    }

    pub(crate) fn watch(&self, instance: &str, source: HistorySource, project: PathBuf) {
        self.send(Command::Watch {
            instance: instance.to_owned(),
            source,
            project,
        });
    }

    pub(crate) fn leave(&self, instance: &str) {
        self.send(Command::Leave(instance.to_owned()));
    }

    pub(crate) fn hook(&self, home: PathBuf, native_id: String, record: UsageRecord) {
        self.send(Command::Hook {
            home,
            native_id,
            record,
        });
    }

    pub(crate) fn stop(&self) {
        if let Some(sender) = self.sender.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = sender.send(Command::Stop);
        }
    }

    fn send(&self, command: Command) {
        if let Some(sender) = self
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = sender.send(command);
        }
    }
}

struct Worker {
    stats: UsageStats,
    log: Arc<DaemonLog>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    store: Option<UsageStore>,
    store_error: Option<String>,
    open_at: Instant,
    jobs: HashMap<ConversationKey, SourceJob>,
    watches: HashMap<String, ConversationKey>,
    hooks: VecDeque<(ConversationKey, UsageRecord)>,
    hook_error: Option<String>,
    hook_at: Instant,
    has_gaps: bool,
    details: DetailBackfill,
    stop_at: Option<Instant>,
}

impl Worker {
    fn new(
        stats: UsageStats,
        log: Arc<DaemonLog>,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        let now = Instant::now();
        Self {
            stats,
            log,
            clock,
            store: None,
            store_error: None,
            open_at: now,
            jobs: HashMap::new(),
            watches: HashMap::new(),
            hooks: VecDeque::new(),
            hook_error: None,
            hook_at: now,
            has_gaps: false,
            details: DetailBackfill::default(),
            stop_at: None,
        }
    }

    fn run(mut self, receiver: mpsc::Receiver<Command>) {
        loop {
            for command in receiver.try_iter().take(COMMANDS_PER_PASS) {
                self.handle(command);
            }
            self.advance();
            self.publish_status();
            if let Some(deadline) = self.stop_at {
                if (self.jobs.is_empty() && self.hooks.is_empty()) || Instant::now() >= deadline {
                    if !self.hooks.is_empty() {
                        self.log.write("用量采集停止时仍有未提交的 Codex hook 记录");
                    }
                    break;
                }
                // Stop follows all accepted commands. The sending side has closed.
                std::thread::sleep(BACKFILL_INTERVAL);
            } else {
                let backfilling =
                    self.store.is_some() && (self.collecting() || self.details.is_due());
                let interval = if backfilling {
                    BACKFILL_INTERVAL
                } else {
                    POLL_INTERVAL
                };
                match receiver.recv_timeout(interval) {
                    Ok(command) => self.handle(command),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => self.handle(Command::Stop),
                }
            }
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Watch {
                instance,
                source,
                project,
            } => {
                let key = source.conversation.clone();
                if let Some(previous) = self.watches.insert(instance.clone(), key.clone())
                    && previous != key
                    && let Some(job) = self.jobs.get_mut(&previous)
                {
                    job.leave(&instance);
                }
                self.jobs
                    .entry(key)
                    .or_insert_with(|| SourceJob::new(source.clone(), false))
                    .watch(instance, source, project);
            }
            Command::Leave(instance) => {
                if let Some(key) = self.watches.remove(&instance)
                    && let Some(job) = self.jobs.get_mut(&key)
                {
                    job.leave(&instance);
                }
            }
            Command::Hook {
                home,
                native_id,
                record,
            } => {
                // Without the real data root there is no shared identity with its rollout.
                if let Some(key) = ConversationKey::new(Provider::Codex, &home, &native_id) {
                    self.hooks.push_back((key, record));
                }
            }
            Command::Stop => {
                if self.stop_at.is_none() {
                    self.stop_at = Some(Instant::now() + SHUTDOWN_GRACE);
                    self.watches.clear();
                    for job in self.jobs.values_mut() {
                        job.finish();
                    }
                }
            }
        }
    }

    fn advance(&mut self) {
        let now = Instant::now();
        if self.store.is_none() && self.open_at <= now {
            match UsageStore::open(&self.stats.path).and_then(|store| {
                let pending = store.pending_sources()?;
                let has_gaps = store.has_gaps()?;
                Ok((store, pending, has_gaps))
            }) {
                Ok((store, pending, has_gaps)) => {
                    // Failing to list what to reread must not make the statistics unavailable.
                    match store.detail_sources() {
                        Ok(sources) => self.details.sources = sources,
                        Err(error) => self.log.write(&format!("用量模型信息补录：{error}")),
                    }
                    self.store = Some(store);
                    self.has_gaps = has_gaps;
                    self.store_error = None;
                    for source in pending {
                        self.jobs
                            .entry(source.conversation.clone())
                            .or_insert_with(|| SourceJob::new(source, true));
                    }
                }
                Err(error) => {
                    self.store_error = Some(error);
                    self.open_at = now + RETRY_INTERVAL;
                }
            }
        }
        let Some(store) = &mut self.store else {
            return;
        };
        if !self.hooks.is_empty() && self.hook_at <= now {
            let end = self.hooks.len().min(COMMANDS_PER_PASS);
            match store.commit_hooks(&self.hooks.make_contiguous()[..end]) {
                Ok(()) => {
                    self.hooks.drain(..end);
                    self.hook_error = None;
                }
                Err(error) => {
                    self.hook_error = Some(error);
                    self.hook_at = now + RETRY_INTERVAL;
                }
            }
        }
        let observed_at = i64::try_from((self.clock)()).unwrap_or(i64::MAX);
        self.jobs.retain(|_, job| {
            if self
                .stop_at
                .is_some_and(|deadline| Instant::now() >= deadline)
                || job.due > now
            {
                return true;
            }
            let result = job.collect(store, observed_at);
            self.has_gaps |= job
                .checkpoint
                .as_ref()
                .is_some_and(|checkpoint| checkpoint.has_gap);
            match result {
                Ok(finished) => !finished,
                Err(error) => {
                    job.fail(error);
                    true
                }
            }
        });
        if self.stop_at.is_none()
            && !self.collecting()
            && self.details.is_due()
            && let Some(store) = &mut self.store
            && let Err(error) = self.details.advance(store)
            && self.details.reported.as_ref() != Some(&error)
        {
            self.log.write(&format!("用量模型信息补录：{error}"));
            self.details.reported = Some(error);
        }
    }

    /// Whether a source still has unread records and is not waiting for a retry.
    fn collecting(&self) -> bool {
        self.jobs
            .values()
            .any(|job| !job.caught_up && job.error.is_none())
    }

    fn publish_status(&self) {
        let error = self
            .store_error
            .as_ref()
            .or(self.hook_error.as_ref())
            .or_else(|| {
                self.jobs
                    .values()
                    .filter_map(|job| job.error.as_ref())
                    .min()
            })
            .cloned()
            .or_else(|| {
                self.has_gaps
                    .then(|| "部分用量日志无法解析，已跳过损坏记录".to_owned())
            });
        let state = if error.is_some() {
            CollectionState::Degraded
        } else if self.store.is_none() || self.jobs.values().any(|job| !job.caught_up) {
            CollectionState::Backfilling
        } else {
            CollectionState::Ready
        };
        let next = UsageStatus {
            store_available: self.store.is_some(),
            state,
            error,
        };
        let mut status = self.stats.status.lock().unwrap_or_else(|e| e.into_inner());
        let changed = (next.error != status.error)
            .then(|| next.error.clone())
            .flatten();
        *status = next;
        drop(status);
        if let Some(error) = changed {
            self.log.write(&format!("用量采集：{error}"));
        }
    }
}

/// Rereads the logs of conversations collected before details were stored, one poll at a time.
/// It only fills in stored records, so regular collection neither waits for it nor reports it.
#[derive(Default)]
struct DetailBackfill {
    sources: Vec<HistorySource>,
    reader: Option<HistoryReader>,
    retry_at: Option<Instant>,
    reported: Option<String>,
}

impl DetailBackfill {
    fn is_due(&self) -> bool {
        !self.sources.is_empty() && self.retry_at.is_none_or(|at| at <= Instant::now())
    }

    fn advance(&mut self, store: &mut UsageStore) -> Result<(), String> {
        let Some(source) = self.sources.last() else {
            return Ok(());
        };
        let polled = match &mut self.reader {
            Some(reader) => reader.poll(0, None),
            None => source
                .open(None)
                .and_then(|reader| self.reader.insert(reader).poll(0, None)),
        };
        let (records, finished) = match polled {
            Ok(batch) => (batch.records, batch.caught_up),
            Err(UsageError::Io(error)) if error.kind() != io::ErrorKind::NotFound => {
                // Perhaps readable later: keep it marked for the next daemon start.
                self.next_source();
                return Err(source_error(UsageError::Io(error)));
            }
            // The log is gone or cannot be verified, so its records keep an unknown model.
            Err(_) => (Vec::new(), true),
        };
        if let Err(error) = store.put_details(&source.conversation, &records, finished) {
            // The reader has moved past these records. Reread the log from the start.
            self.reader = None;
            self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
            return Err(error);
        }
        self.retry_at = None;
        if finished {
            self.next_source();
        }
        Ok(())
    }

    fn next_source(&mut self) {
        self.sources.pop();
        self.reader = None;
    }
}

struct SourceJob {
    source: HistorySource,
    visits: HashMap<String, (HistorySource, PathBuf)>,
    registered: bool,
    reader: Option<HistoryReader>,
    checkpoint: Option<HistoryCheckpoint>,
    batch: Option<HistoryBatch>,
    caught_up: bool,
    /// Kept until the log has been read to its end again.
    error: Option<String>,
    failures: u32,
    due: Instant,
}

impl SourceJob {
    fn new(source: HistorySource, registered: bool) -> Self {
        Self {
            source,
            visits: HashMap::new(),
            registered,
            reader: None,
            checkpoint: None,
            batch: None,
            caught_up: false,
            error: None,
            failures: 0,
            due: Instant::now(),
        }
    }

    fn watch(&mut self, instance: String, source: HistorySource, project: PathBuf) {
        let visit = (source, project);
        if self.visits.get(&instance) != Some(&visit) {
            self.visits.insert(instance, visit);
            self.rebind();
        }
    }

    fn leave(&mut self, instance: &str) {
        if self.visits.remove(instance).is_some() {
            self.rebind();
        }
    }

    fn finish(&mut self) {
        if !self.visits.is_empty() {
            self.visits.clear();
            self.rebind();
        }
    }

    fn rebind(&mut self) {
        // An existing reader can drain after the last session closes. When a new active
        // interval begins, reopen so unread bytes are attributed only by native evidence.
        if let Some((source, _)) = self.visits.values().next() {
            if self
                .visits
                .values()
                .all(|(candidate, _)| candidate == source)
                && &self.source != source
            {
                self.source = source.clone();
                self.registered = false;
            }
            self.reader = None;
        }
        self.caught_up = false;
        self.failures = 0;
        self.due = Instant::now();
    }

    fn collect(&mut self, store: &mut UsageStore, observed_at: i64) -> Result<bool, String> {
        if self.batch.is_some() {
            // A retry may follow new bytes or a just-closed PTY. Poll again before retiring it.
            self.commit(store, false)?;
        }
        if self
            .visits
            .values()
            .any(|(source, _)| source != &self.source)
        {
            return Err("同一用量对话有多个候选日志".to_owned());
        }
        if !self.registered {
            store.register(&self.source)?;
            self.registered = true;
        }
        let key = &self.source.conversation;
        if self.reader.is_none() {
            self.checkpoint = store.checkpoint(key)?;
            self.reader = Some(
                self.source
                    .open(self.checkpoint.clone())
                    .map_err(source_error)?,
            );
        }
        let project = (self.visits.len() == 1)
            .then(|| self.visits.values().next().map(|(_, path)| path.as_path()))
            .flatten();
        let reader = self.reader.as_mut().expect("reader opened above");
        match reader.poll(observed_at, project) {
            Ok(batch) => {
                let finished = self.visits.is_empty() && batch.caught_up;
                self.batch = Some(batch);
                self.commit(store, finished)?;
                Ok(finished)
            }
            Err(UsageError::Io(error))
                if self.visits.is_empty() && error.kind() == io::ErrorKind::NotFound =>
            {
                store.complete_missing(key)?;
                Ok(true)
            }
            Err(error) => {
                self.reader = None;
                Err(source_error(error))
            }
        }
    }

    fn commit(&mut self, store: &mut UsageStore, finished: bool) -> Result<(), String> {
        let batch = self.batch.as_ref().expect("batch is ready");
        if finished
            || !batch.records.is_empty()
            || (batch.checkpoint.is_some() && batch.checkpoint != self.checkpoint)
        {
            store.commit_batch(&self.source.conversation, batch, finished)?;
        }
        let batch = self.batch.take().expect("batch is committed");
        if batch.checkpoint.is_some() {
            self.checkpoint = batch.checkpoint;
        }
        self.caught_up = batch.caught_up;
        if self.caught_up {
            self.error = None;
            self.failures = 0;
        }
        self.due = Instant::now()
            + if self.caught_up {
                POLL_INTERVAL
            } else {
                BACKFILL_INTERVAL
            };
        Ok(())
    }

    fn fail(&mut self, error: String) {
        self.error = Some(error);
        self.due = Instant::now() + retry_after(self.failures);
        self.failures = self.failures.saturating_add(1);
    }
}

fn retry_after(failures: u32) -> Duration {
    RETRY_INTERVAL
        .saturating_mul(2u32.saturating_pow(failures))
        .min(MAX_RETRY_INTERVAL)
}

fn source_error(error: UsageError) -> String {
    match error {
        UsageError::Io(err) => format!("无法读取用量来源 ({:?})", err.kind()),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_of_a_failing_log_grow_apart_up_to_a_limit() {
        let waits: Vec<u64> = [0, 1, 2, 8, 9, 40, u32::MAX]
            .into_iter()
            .map(|failures| retry_after(failures).as_secs())
            .collect();
        assert_eq!(waits, [1, 2, 4, 256, 300, 300, 300]);
    }
}
