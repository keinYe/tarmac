//! PTY session context: terminal model, output log, owner flow control, foreground probe,
//! hook processing, usage/quota tracking and `remote-*` controls (ported from `session.ts`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use serde_json::{Map, Value};
use tarmac_agents::claude::{AccountQuota, AgentsCommand};
use tarmac_agents::codex::{
    CodexRolloutTracker, HookUsage, RolloutBinding, RolloutFile, RolloutRun, is_rollout_path,
    rollout_activity, rollout_home,
};
use tarmac_agents::http::HttpClient;
use tarmac_agents::kimi::{KimiQuota, kimi_home};
use tarmac_agents::state::{IdleClock, StateTracker, is_subagent_event};
use tarmac_agents::usage::UsageReader;
use tarmac_agents::{
    AgentEnv, Classifier, SessionMetadata, UsageContext, agent, context_from_counts, identify,
};
use tarmac_proto::{
    Activity, ContextUsage, CreateOptions, FOREGROUND_REJECTED, Foreground, HOOK_BYTES,
    HistoryView, HookEnvelope, HookHealth, Provider, RateLimits, RemoteCreated, RemoteKey,
    RemoteScreen, RemoteSession, SESSION_BUSY, STALE_SESSION, ServerEvent, SessionInfo,
    SessionRestore, ShellTakeover, TokenUsage, valid_size,
};
use tarmac_sys::env::home_dir;
use tarmac_sys::process::{
    CLOSE_MASTER_ON_EXIT, ProcessTable, foreground as sys_foreground, foreground_still_active,
    foreground_with_table, hook_agent, open_files_matching,
};
use tarmac_term::{
    Error as TermError, Mode, OutputChunker, OutputLog, Record, SNAPSHOT_FORMAT, Subscriber,
    Terminal, TerminalTheme,
};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};

use crate::history::HistoryStore;
use crate::log::DaemonLog;
use crate::peer::PeerHandle;
use crate::pty::{PtyHandle, spawn_pty};
use crate::registry::{RestoredEntry, SelectedHistory};
use crate::remote::{key_bytes, paste_bytes};
use crate::time::{format_iso, new_uuid_v4, parse_iso};
use crate::uploads::UploadStore;
use crate::usage::UsageCollector;

pub const USAGE_RETRY_MS: u64 = 10_000;
const MAX_OUTPUT_FRAME_BYTES: usize = 1024 * 1024;
const MAX_HISTORY_BYTES: usize = 512 * 1024;
const PREVIEW_CHARS: usize = 60_000;

/// Shared daemon-level services passed to each session.
pub struct DaemonServices {
    pub data_dir: PathBuf,
    pub socket_path: String,
    pub token: Option<String>,
    pub output_retain_bytes: usize,
    pub log: Arc<DaemonLog>,
    pub history: Arc<HistoryStore>,
    pub uploads: Arc<UploadStore>,
    pub(crate) usage_collector: UsageCollector,
    pub codex_rollouts: StdMutex<CodexRolloutTracker>,
    pub kimi_quota: Arc<KimiQuota>,
    pub claude_quota: StdMutex<AccountQuota>,
    pub agy_quota: StdMutex<AccountQuota>,
    pub http_client: Arc<dyn HttpClient + Send + Sync>,
    pub claude_agents_cmd: Arc<dyn AgentsCommand + Send + Sync>,
    pub home_dir_override: Option<PathBuf>,
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub peers: StdMutex<HashMap<u64, Arc<PeerHandle>>>,
    pub sessions: StdMutex<HashMap<String, Arc<SessionContext>>>,
    pub terminal_theme: AtomicU8,
    pub persist_notify: Notify,
}

pub fn proto_to_term_theme(theme: tarmac_proto::TerminalTheme) -> TerminalTheme {
    match theme {
        tarmac_proto::TerminalTheme::Dark => TerminalTheme::Dark,
        tarmac_proto::TerminalTheme::Light => TerminalTheme::Light,
    }
}

impl DaemonServices {
    pub fn terminal_theme(&self) -> TerminalTheme {
        match self.terminal_theme.load(Ordering::Acquire) {
            1 => TerminalTheme::Light,
            _ => TerminalTheme::Dark,
        }
    }

    pub fn set_terminal_theme(&self, theme: tarmac_proto::TerminalTheme) {
        let val = match theme {
            tarmac_proto::TerminalTheme::Dark => 0,
            tarmac_proto::TerminalTheme::Light => 1,
        };
        self.terminal_theme.store(val, Ordering::Release);
        let term_theme = proto_to_term_theme(theme);
        let sessions: Vec<Arc<SessionContext>> = {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect()
        };
        for session in sessions {
            session.set_terminal_theme(term_theme);
        }
    }

    pub fn now(&self) -> u64 {
        (self.now_ms)()
    }

    pub fn resolved_home(&self) -> PathBuf {
        self.home_dir_override
            .clone()
            .or_else(home_dir)
            .unwrap_or_else(|| self.data_dir.clone())
    }

    pub fn trigger_persist(&self) {
        self.persist_notify.notify_one();
    }

    pub fn broadcast(&self, session_info: SessionInfo) {
        let frame = ServerFrame::Event(ServerEvent::Info {
            session: Box::new(session_info),
        });
        let peers: Vec<Arc<PeerHandle>> = {
            self.peers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect()
        };
        for peer in peers {
            peer.send(&frame);
        }
    }

    pub fn peer(&self, id: u64) -> Option<Arc<PeerHandle>> {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
    }

    pub fn allow_usage(
        &self,
        session_id: &str,
        provider: Provider,
        agent_session_id: &str,
    ) -> bool {
        let sessions: Vec<Arc<SessionContext>> = {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect()
        };
        let mut conflicts = false;
        for other in sessions {
            if other.session_id == session_id {
                continue;
            }
            if other.is_alive()
                && other.conversation() == Some((provider, agent_session_id.to_owned()))
            {
                conflicts = true;
                other.hide_conflicting_usage();
            }
        }
        !conflicts
    }

    pub fn has_restore_conflict(
        &self,
        session_id: &str,
        provider: Provider,
        agent_session_id: &str,
    ) -> bool {
        let sessions: Vec<Arc<SessionContext>> = {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect()
        };
        sessions.into_iter().any(|other| {
            if other.session_id == session_id {
                return false;
            }
            if other.is_alive() {
                other.conversation() == Some((provider, agent_session_id.to_owned()))
            } else {
                other.restore_conversation() == Some((provider, agent_session_id.to_owned()))
            }
        })
    }
}

use tarmac_proto::ServerFrame;

struct Owner {
    peer_id: u64,
    app_id: Option<String>,
    sub: Subscriber,
    target: u64,
    ready: bool,
}

struct TerminalState {
    terminal: Terminal,
    chunker: OutputChunker,
    output_log: OutputLog,
    owner: Option<Owner>,
}

#[derive(Clone)]
struct HookTranscript {
    provider: Provider,
    agent_run_id: String,
    agent_session_id: String,
    file: PathBuf,
}

struct ActiveUsageReader {
    provider: Provider,
    agent_run_id: String,
    expected_session_id: Option<String>,
    file: PathBuf,
    reader: Box<dyn UsageReader>,
}

struct SessionMeta {
    info: SessionInfo,
    selected_history: Option<SelectedHistory>,
    registry_extra: Map<String, Value>,
    state: StateTracker,
    idle: IdleClock,
    idle_shown: bool,
    probe_known: bool,
    hook_usage: HookUsage,
    status_limits: Option<(String, PathBuf, RateLimits)>,
    agy_status_limits: Option<(String, RateLimits)>,
    agy_account: Option<String>,
    status_line_meta: Option<(Provider, String, SessionMetadata)>,
    reader_meta: SessionMetadata,
    process_model: Option<String>,
    hook_transcript: Option<HookTranscript>,
    usage_conversation: Option<(Provider, String)>,
    next_usage_poll: u64,
    usage_retry_at: u64,
    usage_logged_reason: Option<String>,
    failure_seen: HashSet<String>,
    launch_env: AgentEnv,
    launch_provider: Option<Provider>,
    launch_args: Vec<String>,
    codex_run: Option<(u32, i64)>,
    codex_enters: Vec<i64>,
    rollout_view: bool,
    disposed: bool,
    pty_alive: bool,
    restore_data: Option<SessionRestore>,
    seen_conversations: HashSet<(Provider, String)>,
    preserve_restore_on_exit: bool,
    explicitly_closed: bool,
}

fn record_restore_binding(
    meta: &mut SessionMeta,
    provider: Provider,
    agent_session_id: &str,
    profile: Option<String>,
) {
    if !agent_session_id.is_empty() {
        meta.seen_conversations
            .insert((provider, agent_session_id.to_owned()));
    }
    meta.restore_data = Some(SessionRestore {
        cwd: meta.info.cwd.clone(),
        provider: Some(provider),
        agent_session_id: (!agent_session_id.is_empty()).then(|| agent_session_id.to_owned()),
        profile,
        ambiguous: meta.seen_conversations.len() > 1,
        restorable: false,
        cwd_exists: None,
    });
}

pub struct SessionContext {
    pub session_id: String,
    pub instance_id: String,
    services: Weak<DaemonServices>,
    pty: StdMutex<Option<PtyHandle>>,
    terminal: StdMutex<Option<TerminalState>>,
    meta: StdMutex<SessionMeta>,
    drain_tx: StdMutex<Option<mpsc::Sender<oneshot::Sender<()>>>>,
    probe_lock: AsyncMutex<()>,
    usage_lock: AsyncMutex<()>,
    usage_reader: StdMutex<Option<ActiveUsageReader>>,
    remote_lock: AsyncMutex<()>,
    ended: Notify,
    is_ended: StdMutex<bool>,
}

impl SessionContext {
    pub fn restore(services: &Arc<DaemonServices>, entry: RestoredEntry) -> Arc<Self> {
        let mut info = entry.session;
        let restore_data = info.restore.take();
        let session_id = info.session_id.clone();
        let instance_id = info.instance_id.clone();
        info.history = match &entry.selected_history {
            Some(sel) => bounded_history(services.history.view(
                sel.provider,
                &sel.id,
                sel.tarmac_session_id.as_deref(),
            )),
            None => HistoryView {
                records: Vec::new(),
                read_seq: 0,
                unread: 0,
                captured_since: None,
                error: services.history.last_error(),
                display_note: None,
            },
        };
        let launch_env = AgentEnv::new(services.resolved_home(), &info.cwd);
        Arc::new(Self {
            session_id,
            instance_id,
            services: Arc::downgrade(services),
            pty: StdMutex::new(None),
            terminal: StdMutex::new(None),
            meta: StdMutex::new(SessionMeta {
                info,
                selected_history: entry.selected_history,
                registry_extra: entry.extra,
                state: StateTracker::new(),
                idle: IdleClock::default(),
                idle_shown: false,
                probe_known: false,
                hook_usage: HookUsage::new(),
                status_limits: None,
                agy_status_limits: None,
                agy_account: None,
                status_line_meta: None,
                reader_meta: SessionMetadata::default(),
                process_model: None,
                hook_transcript: None,
                usage_conversation: None,
                next_usage_poll: 0,
                usage_retry_at: 0,
                usage_logged_reason: None,
                failure_seen: HashSet::new(),
                launch_env,
                launch_provider: None,
                launch_args: Vec::new(),
                codex_run: None,
                codex_enters: Vec::new(),
                rollout_view: false,
                disposed: false,
                pty_alive: false,
                restore_data,
                seen_conversations: HashSet::new(),
                preserve_restore_on_exit: false,
                explicitly_closed: false,
            }),
            drain_tx: StdMutex::new(None),
            probe_lock: AsyncMutex::new(()),
            usage_lock: AsyncMutex::new(()),
            usage_reader: StdMutex::new(None),
            remote_lock: AsyncMutex::new(()),
            ended: Notify::new(),
            is_ended: StdMutex::new(true),
        })
    }

    pub async fn spawn(
        services: &Arc<DaemonServices>,
        options: CreateOptions,
    ) -> Result<Arc<Self>, String> {
        if options.command.is_empty()
            || options.command.contains('\0')
            || options.args.iter().any(|arg| arg.contains('\0'))
            || !Path::new(&options.cwd).is_absolute()
            || !valid_size(options.cols, options.rows)
        {
            return Err("invalid create options".to_owned());
        }
        let cwd_path = PathBuf::from(&options.cwd);
        let cwd_ok = tokio::task::spawn_blocking({
            let cwd_path = cwd_path.clone();
            move || fs::metadata(&cwd_path).map(|m| m.is_dir())
        })
        .await
        .map_err(|e| e.to_string())?;
        match cwd_ok {
            Ok(true) => {}
            Ok(false) => return Err("working directory is not a directory".to_owned()),
            Err(e) => return Err(e.to_string()),
        }

        let session_id = new_uuid_v4();
        let instance_id = new_uuid_v4();
        let mut child_env: BTreeMap<String, String> = std::env::vars().collect();
        if let Some(extra) = &options.env {
            for (k, v) in extra {
                child_env.insert(k.clone(), v.clone());
            }
        }
        child_env.remove("ELECTRON_RUN_AS_NODE");
        child_env.remove("TERM_PROGRAM_VERSION");
        if !options
            .env
            .as_ref()
            .is_some_and(|env| env.contains_key("NO_COLOR"))
        {
            child_env.remove("NO_COLOR");
        }
        child_env.insert("TERM".to_owned(), "xterm-256color".to_owned());
        child_env.insert("COLORTERM".to_owned(), "truecolor".to_owned());
        child_env.insert("TERM_PROGRAM".to_owned(), "Tarmac".to_owned());
        child_env.insert("TARMAC_SOCKET".to_owned(), services.socket_path.clone());
        child_env.insert("TARMAC_SESSION_ID".to_owned(), session_id.clone());
        child_env.insert("TARMAC_INSTANCE_ID".to_owned(), instance_id.clone());
        child_env.insert(
            "TARMAC_HOOK_FAILURE_DIR".to_owned(),
            services
                .data_dir
                .join("hook-failures")
                .display()
                .to_string(),
        );
        if let Some(token) = &services.token {
            child_env.insert("TARMAC_TOKEN".to_owned(), token.clone());
        }

        let agent_env = AgentEnv {
            home: services.resolved_home(),
            cwd: cwd_path.clone(),
            vars: child_env.clone(),
        };
        let inspection = if let Some(provider) = options.provider {
            let env_clone = agent_env.clone();
            let args_clone = options.args.clone();
            tokio::task::spawn_blocking(move || {
                agent(provider)
                    .hooks()
                    .map(|h| h.inspect(&env_clone, &args_clone))
            })
            .await
            .map_err(|e| e.to_string())?
        } else {
            None
        };

        let mut term = Terminal::new(Mode::Authoritative, options.cols, options.rows)
            .map_err(|e| e.to_string())?;
        let _ = term.set_theme(services.terminal_theme());
        let spawned = spawn_pty(
            &options.command,
            &options.args,
            &cwd_path,
            options.cols,
            options.rows,
            &child_env,
        )?;
        let pid = spawned.pid;
        let info = SessionInfo {
            session_id: session_id.clone(),
            instance_id: instance_id.clone(),
            pid,
            command: options.command.clone(),
            args: options.args.clone(),
            cwd: options.cwd.clone(),
            cols: options.cols,
            rows: options.rows,
            alive: true,
            exit_code: None,
            error: None,
            foreground: None,
            shell_takeover: None,
            usage: None,
            usage_error: None,
            agent: None,
            hooks: HookHealth {
                configured: inspection.as_ref().is_some_and(|i| i.configured),
                verified: false,
                source: inspection.as_ref().and_then(|i| i.source.clone()),
                config_error: inspection.and_then(|i| i.error),
                last_success_at: None,
                error: None,
            },
            history: HistoryView {
                records: Vec::new(),
                read_seq: 0,
                unread: 0,
                captured_since: None,
                error: services.history.last_error(),
                display_note: None,
            },
            origin: options.origin,
            title: None,
            restore: None,
        };
        let initial_restore = Some(SessionRestore {
            cwd: options.cwd.clone(),
            provider: options.provider,
            agent_session_id: None,
            profile: None,
            ambiguous: false,
            restorable: false,
            cwd_exists: None,
        });

        let (drain_tx, drain_rx) = mpsc::channel::<oneshot::Sender<()>>(32);
        let ctx = Arc::new(Self {
            session_id,
            instance_id,
            services: Arc::downgrade(services),
            pty: StdMutex::new(Some(spawned.handle)),
            terminal: StdMutex::new(Some(TerminalState {
                terminal: term,
                chunker: OutputChunker::new(),
                output_log: OutputLog::with_retention(services.output_retain_bytes),
                owner: None,
            })),
            meta: StdMutex::new(SessionMeta {
                info,
                selected_history: None,
                registry_extra: Map::new(),
                state: StateTracker::new(),
                idle: IdleClock::default(),
                idle_shown: false,
                probe_known: false,
                hook_usage: HookUsage::new(),
                status_limits: None,
                agy_status_limits: None,
                agy_account: None,
                status_line_meta: None,
                reader_meta: SessionMetadata::default(),
                process_model: None,
                hook_transcript: None,
                usage_conversation: None,
                next_usage_poll: 0,
                usage_retry_at: 0,
                usage_logged_reason: None,
                failure_seen: HashSet::new(),
                launch_env: agent_env,
                launch_provider: options.provider,
                launch_args: options.args,
                codex_run: None,
                codex_enters: Vec::new(),
                rollout_view: false,
                disposed: false,
                pty_alive: true,
                restore_data: initial_restore,
                seen_conversations: HashSet::new(),
                preserve_restore_on_exit: false,
                explicitly_closed: false,
            }),
            drain_tx: StdMutex::new(Some(drain_tx)),
            probe_lock: AsyncMutex::new(()),
            usage_lock: AsyncMutex::new(()),
            usage_reader: StdMutex::new(None),
            remote_lock: AsyncMutex::new(()),
            ended: Notify::new(),
            is_ended: StdMutex::new(false),
        });

        let task_ctx = Arc::clone(&ctx);
        tokio::spawn(async move {
            task_ctx
                .run_pty_loop(spawned.output, spawned.exit, drain_rx)
                .await;
        });

        Ok(ctx)
    }

    fn services(&self) -> Option<Arc<DaemonServices>> {
        self.services.upgrade()
    }

    pub fn is_alive(&self) -> bool {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .info
            .alive
    }

    pub fn conversation(&self) -> Option<(Provider, String)> {
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        meta.info
            .agent
            .as_ref()
            .map(|a| (a.provider, a.agent_session_id.clone()))
            .or_else(|| meta.usage_conversation.clone())
    }

    pub fn restore_conversation(&self) -> Option<(Provider, String)> {
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        let restore = meta.restore_data.as_ref().filter(|r| r.restorable)?;
        Some((restore.provider?, restore.agent_session_id.clone()?))
    }

    pub fn mark_shutdown_restore(&self) {
        let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        if !meta.disposed && meta.info.alive && !meta.explicitly_closed {
            meta.preserve_restore_on_exit = true;
        }
    }

    pub fn close_by_request(&self) {
        {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.explicitly_closed = true;
            meta.preserve_restore_on_exit = false;
            meta.restore_data = None;
        }
        self.close();
    }

    pub fn dismiss_restore(&self) {
        {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.restore_data = None;
        }
        if let Some(services) = self.services() {
            services.trigger_persist();
            services.broadcast(self.view());
        }
    }

    pub fn view(&self) -> SessionInfo {
        let Some(services) = self.services() else {
            return self
                .meta
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .info
                .clone();
        };
        let now = services.now();
        let (mut view, restore_candidate) = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let mut view = meta.info.clone();
            view.agent = meta.idle.present(view.agent, now);
            meta.idle_shown = view
                .agent
                .as_ref()
                .is_some_and(|a| a.activity == Activity::Idle);
            let restore = (!view.alive)
                .then(|| meta.restore_data.clone())
                .flatten()
                .filter(|r| r.restorable);
            (view, restore)
        };
        view.restore = restore_candidate.map(|mut restore| {
            restore.cwd_exists = Some(!restore.cwd.is_empty() && Path::new(&restore.cwd).is_dir());
            if !restore.ambiguous
                && let (Some(provider), Some(sid)) =
                    (restore.provider, restore.agent_session_id.as_deref())
                && !sid.is_empty()
                && services.has_restore_conflict(&self.session_id, provider, sid)
            {
                restore.ambiguous = true;
            }
            restore
        });
        view
    }

    pub fn registry_entry(&self) -> RestoredEntry {
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = meta.info.clone();
        session.restore = meta.restore_data.clone();
        RestoredEntry {
            session,
            selected_history: meta.selected_history.clone(),
            extra: meta.registry_extra.clone(),
        }
    }

    pub fn match_instance(&self, instance_id: &str) -> Result<(), String> {
        if self.instance_id != instance_id {
            return Err(STALE_SESSION.to_owned());
        }
        Ok(())
    }

    pub fn hide_conflicting_usage(&self) {
        let changed = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let changed = meta.info.usage.is_some();
            meta.info.usage = None;
            meta.info.usage_error =
                Some("同一 agent 会话正在多个终端运行，暂不显示无法拆分的用量".to_owned());
            changed
        };
        if changed && let Some(services) = self.services() {
            services.broadcast(self.view());
        }
    }

    fn announce_idle(&self) {
        let Some(services) = self.services() else {
            return;
        };
        let now = services.now();
        let changed = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if meta.disposed {
                return;
            }
            let agent = meta.info.agent.clone();
            let idle = meta
                .idle
                .present(agent, now)
                .is_some_and(|a| a.activity == Activity::Idle);
            idle != meta.idle_shown
        };
        if changed {
            services.broadcast(self.view());
        }
    }

    async fn run_pty_loop(
        self: Arc<Self>,
        mut output: mpsc::Receiver<Vec<u8>>,
        mut exit_rx: oneshot::Receiver<Option<i32>>,
        mut drain_rx: mpsc::Receiver<oneshot::Sender<()>>,
    ) {
        let mut exit_code: Option<i32> = None;
        let mut exit_resolved = false;

        loop {
            let sync_deadline = {
                let guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
                guard.as_ref().and_then(|t| t.terminal.sync_deadline())
            };
            tokio::select! {
                biased;
                maybe_chunk = output.recv() => {
                    match maybe_chunk {
                        Some(chunk) => {
                            self.feed_pty_bytes(&chunk);
                            while let Ok(more) = output.try_recv() {
                                self.feed_pty_bytes(&more);
                            }
                        }
                        None => break,
                    }
                }
                Some(ping) = drain_rx.recv() => {
                    while let Ok(more) = output.try_recv() {
                        self.feed_pty_bytes(&more);
                    }
                    let _ = ping.send(());
                }
                res = &mut exit_rx, if !exit_resolved => {
                    exit_resolved = true;
                    exit_code = res.ok().flatten();
                    if CLOSE_MASTER_ON_EXIT {
                        let pty = self.pty.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(pty) = pty {
                            pty.close_master();
                        }
                    }
                }
                _ = async {
                    match sync_deadline {
                        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let reply = {
                        let mut guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
                        guard.as_mut().map(|t| t.terminal.flush_sync()).unwrap_or_default()
                    };
                    if !reply.is_empty() {
                        self.write_pty_raw(&reply);
                    }
                }
            }
        }

        if !exit_resolved {
            exit_code = exit_rx.await.ok().flatten();
        }
        while let Ok(ping) = drain_rx.try_recv() {
            let _ = ping.send(());
        }

        self.on_pty_exit(exit_code).await;
    }

    fn feed_pty_bytes(&self, bytes: &[u8]) {
        let mut title_changed: Option<Option<String>> = None;
        let mut reply = Vec::new();
        let events_to_send = {
            let mut guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
            let Some(term_state) = guard.as_mut() else {
                return;
            };
            if let Some(record_bytes) = term_state.chunker.push(bytes) {
                let prev_title = term_state.terminal.title().map(str::to_owned);
                reply = term_state.terminal.advance(&record_bytes);
                let next_title = term_state.terminal.title().map(str::to_owned);
                if next_title != prev_title {
                    title_changed = Some(next_title);
                }
                term_state.output_log.push_output(record_bytes);
                self.collect_pump_events(term_state)
            } else {
                None
            }
        };
        if !reply.is_empty() {
            self.write_pty_raw(&reply);
        }
        if let Some(new_title) = title_changed {
            {
                let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                meta.info.title = new_title;
            }
            if let Some(services) = self.services() {
                services.broadcast(self.view());
            }
        }
        if let Some((peer_id, events)) = events_to_send {
            self.deliver_events(peer_id, events);
        }
    }

    pub fn set_terminal_theme(&self, theme: TerminalTheme) {
        let reply = {
            let mut guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_mut()
                .map(|term_state| term_state.terminal.set_theme(theme))
                .unwrap_or_default()
        };
        if !reply.is_empty() {
            self.write_pty_raw(&reply);
        }
    }

    fn write_pty_raw(&self, data: &[u8]) {
        let pty = self.pty.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(pty) = pty {
            let _ = pty.write(data);
        }
    }

    async fn on_pty_exit(&self, exit_code: Option<i32>) {
        // Flush any remaining partial UTF-8 bytes from OutputChunker.
        let mut reply = Vec::new();
        let events_to_send = {
            let mut guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(term_state) = guard.as_mut() {
                let had_pending = !term_state.chunker.pending().is_empty();
                if let Some(rest) = term_state.chunker.flush() {
                    reply = term_state.terminal.advance(&rest);
                    term_state.output_log.push_output(rest);
                }
                let ev = self.collect_pump_events(term_state);
                if had_pending {
                    let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                    meta.info.error =
                        Some("process exited with an incomplete terminal sequence".to_owned());
                }
                ev
            } else {
                None
            }
        };
        if !reply.is_empty() {
            self.write_pty_raw(&reply);
        }
        if let Some((peer_id, events)) = events_to_send {
            self.deliver_events(peer_id, events);
        }

        let services = self.services();
        if let Some(services) = &services {
            services
                .codex_rollouts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.instance_id);
        }
        {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.info.alive = false;
            if let Some(services) = &services {
                services.usage_collector.leave(&self.instance_id);
            }
            meta.info.exit_code = exit_code;
            meta.info.usage = None;
            meta.info.usage_error = None;
            meta.usage_conversation = None;
            meta.hook_transcript = None;
            meta.hook_usage.reset();
            meta.status_limits = None;
            meta.agy_status_limits = None;
            meta.agy_account = None;
            meta.codex_run = None;
            meta.rollout_view = false;
            meta.state.exit();
            meta.info.agent = meta.state.view();
            meta.state.reset();
            meta.launch_env.vars.clear();
            meta.launch_args.clear();
            meta.launch_provider = None;
            meta.failure_seen.clear();
            meta.pty_alive = false;
            if meta.preserve_restore_on_exit && !meta.explicitly_closed {
                if let Some(r) = meta.restore_data.as_mut() {
                    r.restorable = true;
                }
            } else {
                meta.restore_data = None;
            }
            meta.preserve_restore_on_exit = false;
        }
        *self.usage_reader.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.pty.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.drain_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.terminal.lock().unwrap_or_else(|e| e.into_inner()) = None;

        if let Some(services) = &services {
            services.uploads.clear_session(&self.session_id).await;
            services.trigger_persist();
            services.broadcast(self.view());
        }
        *self.is_ended.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.ended.notify_waiters();
    }

    pub async fn wait_ended(&self) {
        loop {
            let notified = self.ended.notified();
            if *self.is_ended.lock().unwrap_or_else(|e| e.into_inner()) {
                return;
            }
            notified.await;
        }
    }

    fn collect_pump_events(
        &self,
        term_state: &mut TerminalState,
    ) -> Option<(u64, Vec<ServerEvent>)> {
        let owner = term_state.owner.as_mut()?;
        let peer_id = owner.peer_id;
        let records = match owner.sub.pull(&term_state.output_log) {
            Ok(records) => records,
            Err(TermError::Behind) => {
                term_state.owner = None;
                return Some((
                    peer_id,
                    vec![ServerEvent::Resync {
                        session_id: self.session_id.clone(),
                        instance_id: self.instance_id.clone(),
                        reason: "replay log was compacted past this connection".to_owned(),
                    }],
                ));
            }
            Err(_) => return None,
        };
        if records.is_empty() {
            return None;
        }
        let mut events = Vec::new();
        let mut chunk_first: Option<u64> = None;
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        let mut chunk_bytes = 0usize;

        let flush_chunks = |events: &mut Vec<ServerEvent>,
                            chunk_first: &mut Option<u64>,
                            chunks: &mut Vec<Vec<u8>>,
                            chunk_bytes: &mut usize| {
            if let Some(first) = chunk_first.take() {
                events.push(ServerEvent::Output {
                    session_id: self.session_id.clone(),
                    instance_id: self.instance_id.clone(),
                    first,
                    chunks: std::mem::take(chunks),
                });
                *chunk_bytes = 0;
            }
        };

        for (seq, record) in records {
            match record {
                Record::Output(data) => {
                    if chunk_first.is_some() && chunk_bytes + data.len() > MAX_OUTPUT_FRAME_BYTES {
                        flush_chunks(&mut events, &mut chunk_first, &mut chunks, &mut chunk_bytes);
                    }
                    if chunk_first.is_none() {
                        chunk_first = Some(seq);
                    }
                    chunk_bytes += data.len();
                    chunks.push(data.clone());
                }
                Record::Resize { cols, rows } => {
                    flush_chunks(&mut events, &mut chunk_first, &mut chunks, &mut chunk_bytes);
                    events.push(ServerEvent::Resize {
                        session_id: self.session_id.clone(),
                        instance_id: self.instance_id.clone(),
                        seq,
                        cols: *cols,
                        rows: *rows,
                    });
                }
            }
        }
        flush_chunks(&mut events, &mut chunk_first, &mut chunks, &mut chunk_bytes);
        Some((peer_id, events))
    }

    fn deliver_events(&self, peer_id: u64, events: Vec<ServerEvent>) {
        let Some(services) = self.services() else {
            return;
        };
        let Some(peer) = services.peer(peer_id) else {
            return;
        };
        for event in events {
            peer.send(&ServerFrame::Event(event));
        }
    }

    pub fn release_owner_for_peer(&self, peer_id: u64) {
        let mut guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(term_state) = guard.as_mut()
            && term_state
                .owner
                .as_ref()
                .is_some_and(|o| o.peer_id == peer_id)
        {
            term_state.owner = None;
        }
    }

    pub fn attach(&self, peer: &Arc<PeerHandle>, if_free: bool) -> Result<SessionInfo, String> {
        let services = self.services().ok_or_else(|| STALE_SESSION.to_owned())?;
        let app_id = peer.app_id();
        let (old_owner_id, snapshot_event, pump_events) = {
            let mut guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
            let Some(term_state) = guard.as_mut() else {
                return Err(
                    "process ended with daemon; only persisted input records are available"
                        .to_owned(),
                );
            };
            if if_free
                && let Some(existing) = &term_state.owner
                && existing.peer_id != peer.id
            {
                let existing_alive = services
                    .peer(existing.peer_id)
                    .is_some_and(|p| !p.is_closed());
                let same_app = app_id.is_some() && existing.app_id == app_id;
                if existing_alive && !same_app {
                    return Err(SESSION_BUSY.to_owned());
                }
            }
            let prev_owner = term_state
                .owner
                .as_ref()
                .filter(|o| o.peer_id != peer.id)
                .map(|o| o.peer_id);
            let seq = term_state.output_log.last_seq();
            let cols = term_state.terminal.cols();
            let rows = term_state.terminal.rows();
            let data = term_state.terminal.snapshot();
            term_state.owner = Some(Owner {
                peer_id: peer.id,
                app_id,
                sub: Subscriber::new(seq),
                target: seq,
                ready: false,
            });
            let snapshot_event = ServerEvent::Snapshot {
                session_id: self.session_id.clone(),
                instance_id: self.instance_id.clone(),
                seq,
                cols,
                rows,
                format: SNAPSHOT_FORMAT,
                data,
            };
            let pump_events = self.collect_pump_events(term_state);
            (prev_owner, snapshot_event, pump_events)
        };

        if let Some(old_id) = old_owner_id
            && let Some(old_peer) = services.peer(old_id)
        {
            old_peer.send(&ServerFrame::Event(ServerEvent::Resync {
                session_id: self.session_id.clone(),
                instance_id: self.instance_id.clone(),
                reason: "control transferred to another connection".to_owned(),
            }));
        }
        peer.send(&ServerFrame::Event(snapshot_event));
        if let Some((pid, events)) = pump_events {
            self.deliver_events(pid, events);
        }
        Ok(self.view())
    }

    pub fn detach(&self, peer_id: u64) {
        self.release_owner_for_peer(peer_id);
    }

    pub fn ack(&self, peer_id: u64, seq: u64) -> Result<(), String> {
        let pump_events = {
            let mut guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
            let Some(term_state) = guard.as_mut() else {
                return Err("not controlling connection".to_owned());
            };
            let Some(owner) = term_state.owner.as_mut() else {
                return Err("not controlling connection".to_owned());
            };
            if owner.peer_id != peer_id {
                return Err("not controlling connection".to_owned());
            }
            if owner.sub.ack(seq).is_err() {
                return Err("invalid output acknowledgement".to_owned());
            }
            owner.ready = owner.sub.acked() >= owner.target;
            self.collect_pump_events(term_state)
        };
        if let Some((pid, events)) = pump_events {
            self.deliver_events(pid, events);
        }
        Ok(())
    }

    pub fn input(&self, peer_id: u64, data: &str, binary: Option<bool>) -> Result<(), String> {
        if data.len() > 1024 * 1024 {
            return Err("invalid input".to_owned());
        }
        {
            let guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
            let Some(term_state) = guard.as_ref() else {
                return Err("process has exited".to_owned());
            };
            let Some(owner) = term_state.owner.as_ref() else {
                return Err("terminal is not ready for input".to_owned());
            };
            if owner.peer_id != peer_id || !owner.ready {
                return Err("terminal is not ready for input".to_owned());
            }
        }
        let pty = self
            .pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "process has exited".to_owned())?;
        let bytes = if binary == Some(true) {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(data.as_bytes())
                .map_err(|_| "invalid input".to_owned())?
        } else {
            data.as_bytes().to_vec()
        };
        pty.write(&bytes).map_err(|e| e.to_string())?;
        if input_contains_enter(&bytes) {
            self.note_enter();
        }
        Ok(())
    }

    fn note_enter(&self) {
        let Some(services) = self.services() else {
            return;
        };
        let now = services.now();
        let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        if meta.info.foreground.as_ref().and_then(|fg| fg.provider) != Some(Provider::Codex) {
            return;
        }
        let now_i64 = now as i64;
        meta.codex_enters
            .retain(|&at| at >= now_i64.saturating_sub(15_000));
        meta.codex_enters.push(now_i64);
        if meta.codex_enters.len() > 16 {
            let excess = meta.codex_enters.len() - 16;
            meta.codex_enters.drain(..excess);
        }
        meta.next_usage_poll = meta.next_usage_poll.min(now.saturating_add(500));
    }

    pub fn resize(&self, peer_id: u64, cols: u16, rows: u16) -> Result<(), String> {
        if !valid_size(cols, rows) {
            return Err("invalid terminal size".to_owned());
        }
        let pty = self
            .pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "process has exited".to_owned())?;
        let pump_events = {
            let mut guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
            let Some(term_state) = guard.as_mut() else {
                return Err("process has exited".to_owned());
            };
            let Some(owner) = term_state.owner.as_ref() else {
                return Err("terminal is not ready for input".to_owned());
            };
            if owner.peer_id != peer_id || !owner.ready {
                return Err("terminal is not ready for input".to_owned());
            }
            pty.resize(cols, rows)?;
            term_state
                .terminal
                .resize(cols, rows)
                .map_err(|e| e.to_string())?;
            term_state.output_log.push_resize(cols, rows);
            self.collect_pump_events(term_state)
        };
        if let Some((pid, events)) = pump_events {
            self.deliver_events(pid, events);
        }
        {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.info.cols = cols;
            meta.info.rows = rows;
        }
        if let Some(services) = self.services() {
            services.trigger_persist();
            services.broadcast(self.view());
        }
        Ok(())
    }

    pub fn close(&self) {
        let pty = self.pty.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(pty) = pty {
            pty.kill();
        }
    }

    pub async fn force_kill_after(&self, timeout: Duration) {
        if self.pty.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return;
        }
        if tokio::time::timeout(timeout, self.wait_ended())
            .await
            .is_err()
        {
            let pty = self.pty.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(pty) = pty {
                pty.kill_tree();
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), self.wait_ended()).await;
        }
    }

    pub async fn teardown(&self) {
        {
            self.meta.lock().unwrap_or_else(|e| e.into_inner()).disposed = true;
        }
        let _probe = self.probe_lock.lock().await;
        let _usage = self.usage_lock.lock().await;
        *self.terminal.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub async fn mark_read(&self, seq: u64) -> Result<(), String> {
        let services = self.services().ok_or_else(|| STALE_SESSION.to_owned())?;
        let selected = self
            .meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .selected_history
            .clone();
        let Some(selected) = selected else {
            return Ok(());
        };
        let res = services
            .history
            .mark_read(
                selected.provider,
                &selected.id,
                seq,
                selected.tarmac_session_id.as_deref(),
            )
            .await;
        self.refresh_history();
        services.broadcast(self.view());
        res
    }

    fn refresh_history(&self) {
        let Some(services) = self.services() else {
            return;
        };
        let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        let raw = match &meta.selected_history {
            Some(sel) => {
                services
                    .history
                    .view(sel.provider, &sel.id, sel.tarmac_session_id.as_deref())
            }
            None => HistoryView {
                records: Vec::new(),
                read_seq: 0,
                unread: 0,
                captured_since: None,
                error: services.history.last_error(),
                display_note: None,
            },
        };
        meta.info.history = bounded_history(raw);
    }

    // ---- External control (`tarmac ctl`) ------------------------------------

    async fn drain_terminal(&self) -> Result<(), String> {
        let tx = self
            .drain_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| STALE_SESSION.to_owned())?;
        let (ping_tx, ping_rx) = oneshot::channel();
        tx.send(ping_tx)
            .await
            .map_err(|_| STALE_SESSION.to_owned())?;
        ping_rx.await.map_err(|_| STALE_SESSION.to_owned())
    }

    pub async fn remote_summary(&self) -> RemoteSession {
        let (pid, alive, cwd, origin) = {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            (
                meta.info.pid,
                meta.info.alive && meta.pty_alive,
                meta.info.cwd.clone(),
                meta.info.origin.clone(),
            )
        };
        let fg_cwd = cwd.clone();
        let foreground = if alive {
            tokio::task::spawn_blocking(move || compute_foreground(pid, &fg_cwd).map(|(fg, _)| fg))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        RemoteSession {
            session_id: self.session_id.clone(),
            instance_id: self.instance_id.clone(),
            pid,
            alive,
            cwd,
            origin,
            foreground,
        }
    }

    pub async fn remote_screen(&self, lines: u32, join: bool) -> Result<RemoteScreen, String> {
        if !self.is_alive() {
            return Err(STALE_SESSION.to_owned());
        }
        self.drain_terminal().await?;
        let guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
        let Some(term_state) = guard.as_ref() else {
            return Err(STALE_SESSION.to_owned());
        };
        let screen = term_state.terminal.screen_text(lines as usize, join);
        Ok(RemoteScreen {
            text: screen.text,
            alternate: screen.alternate,
        })
    }

    pub async fn remote_text(&self, expect_pid: u32, text: String) -> Result<(), String> {
        self.remote_write(expect_pid, move |pty, term_state| {
            let bracketed = term_state
                .terminal
                .term_mode()
                .contains(tarmac_term::alacritty_terminal::term::TermMode::BRACKETED_PASTE);
            let encoded = paste_bytes(&text, bracketed);
            pty.write(encoded.as_bytes()).map_err(|e| e.to_string())
        })
        .await
    }

    pub async fn remote_key(&self, expect_pid: u32, keys: Vec<RemoteKey>) -> Result<(), String> {
        let has_enter = keys.contains(&RemoteKey::Enter);
        self.remote_write(expect_pid, move |pty, term_state| {
            let app_cursor = term_state
                .terminal
                .term_mode()
                .contains(tarmac_term::alacritty_terminal::term::TermMode::APP_CURSOR);
            let encoded = key_bytes(&keys, app_cursor);
            pty.write(encoded.as_bytes()).map_err(|e| e.to_string())
        })
        .await?;
        if has_enter {
            self.note_enter();
        }
        Ok(())
    }

    pub async fn remote_close(&self, expect_pid: u32) -> Result<(), String> {
        self.remote_write(expect_pid, |pty, _| {
            pty.kill();
            Ok(())
        })
        .await
    }

    async fn remote_write<F>(&self, expect_pid: u32, write: F) -> Result<(), String>
    where
        F: FnOnce(&PtyHandle, &TerminalState) -> Result<(), String>,
    {
        let _guard = self.remote_lock.lock().await;
        let (pid, cwd) = {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if !meta.info.alive || !meta.pty_alive {
                return Err(STALE_SESSION.to_owned());
            }
            (meta.info.pid, meta.info.cwd.clone())
        };
        self.drain_terminal().await?;
        let found =
            tokio::task::spawn_blocking(move || compute_foreground(pid, &cwd).map(|(fg, _)| fg))
                .await
                .map_err(|e| e.to_string())?;
        if found.as_ref().map(|fg| fg.pid) != Some(expect_pid) {
            return Err(FOREGROUND_REJECTED.to_owned());
        }
        let pty = self
            .pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| STALE_SESSION.to_owned())?;
        let term_guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
        let Some(term_state) = term_guard.as_ref() else {
            return Err(STALE_SESSION.to_owned());
        };
        if !self.is_alive() {
            return Err(STALE_SESSION.to_owned());
        }
        write(&pty, term_state)
    }

    pub fn remote_created_view(&self) -> RemoteCreated {
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        RemoteCreated {
            session_id: self.session_id.clone(),
            instance_id: self.instance_id.clone(),
            pid: meta.info.pid,
        }
    }

    // ---- Hooks & probes -----------------------------------------------------

    pub async fn receive_hook(self: &Arc<Self>, mut event: HookEnvelope) -> Result<bool, String> {
        let services = self.services().ok_or_else(|| STALE_SESSION.to_owned())?;
        let payload_len = serde_json::to_vec(&event.payload)
            .map_err(|_| "invalid hook event".to_owned())?
            .len();
        if payload_len > HOOK_BYTES {
            return Err("hook payload exceeds limit".to_owned());
        }
        self.match_instance(&event.instance_id)?;
        if !self.is_alive() {
            return Err("agent is no longer running".to_owned());
        }

        // Fast-path foreground check on Linux when the previously observed foreground agent is
        // still in the terminal's foreground group; otherwise run full probe().
        let fast_ok = {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if meta.probe_known
                && let Some(fg) = &meta.info.foreground
                && fg.provider == Some(event.provider)
                && foreground_still_active(meta.info.pid, fg.pid)
            {
                Some(fg.clone())
            } else {
                None
            }
        };
        if fast_ok.is_none() {
            self.probe(None).await;
        }

        let (probe_known, current) = {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if !meta.info.alive || meta.info.instance_id != event.instance_id {
                return Err(STALE_SESSION.to_owned());
            }
            (meta.probe_known, meta.info.foreground.clone())
        };

        if event.agent_pid.is_none()
            && let Some(hook_pid) = event.hook_pid.filter(|&p| p > 0)
        {
            let provider = event.provider;
            event.agent_pid = tokio::task::spawn_blocking(move || {
                hook_agent(hook_pid, |entry| agent(provider).is_hook_ancestor(entry))
            })
            .await
            .ok()
            .flatten();
        }

        let Some(current) = current else {
            return Err("hook does not belong to current foreground agent".to_owned());
        };
        if !probe_known
            || current.provider != Some(event.provider)
            || event.agent_pid.is_some_and(|pid| pid != current.pid)
        {
            return Err("hook does not belong to current foreground agent".to_owned());
        }

        if event.payload.get("hook_event_name").and_then(Value::as_str) == Some("StatusLine") {
            return self.handle_status_line(&services, event, &current).await;
        }

        let accepted = match services.history.accept(&event).await {
            Ok(outcome) => outcome,
            Err(error) => {
                if self.is_alive() {
                    self.refresh_history();
                    services.broadcast(self.view());
                }
                return Err(error);
            }
        };

        // Re-verify the foreground agent did not change while writing the journal.
        let still_same = {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.info.alive
                && meta.info.instance_id == event.instance_id
                && meta
                    .info
                    .foreground
                    .as_ref()
                    .map(|fg| (fg.pid, fg.provider))
                    == Some((current.pid, current.provider))
        };
        if !still_same {
            return Err("agent changed before hook confirmation".to_owned());
        }

        let now = services.now();
        let agent_run_id = current.pid.to_string();
        let (agent_session_for_conflict, need_reader_reset, should_poll_usage_now) = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let prev_agent = meta.info.agent.clone();
            if !accepted.duplicate {
                meta.state.apply(&event, &agent_run_id, now);
            }
            meta.info.agent = meta.state.view();
            let switched = prev_agent
                .as_ref()
                .map(|a| (a.provider, a.agent_session_id.as_str()))
                != meta
                    .info
                    .agent
                    .as_ref()
                    .map(|a| (a.provider, a.agent_session_id.as_str()));
            if switched {
                services.usage_collector.leave(&self.instance_id);
                meta.hook_transcript = None;
                meta.usage_conversation = None;
                meta.next_usage_poll = 0;
                meta.info.usage = None;
                meta.info.usage_error = None;
                meta.hook_usage.reset();
                meta.status_limits = None;
                meta.reader_meta = SessionMetadata::default();
                if let Some((_, sl_sid, _)) = &meta.status_line_meta
                    && meta
                        .info
                        .agent
                        .as_ref()
                        .is_some_and(|a| !sl_sid.is_empty() && a.agent_session_id != *sl_sid)
                {
                    meta.status_line_meta = None;
                }
                if let Some((agy_sid, _)) = &meta.agy_status_limits
                    && meta
                        .info
                        .agent
                        .as_ref()
                        .is_some_and(|a| a.agent_session_id != *agy_sid)
                {
                    meta.agy_status_limits = None;
                }
            }
            apply_agent_meta(&mut meta);
            let payload_sid = event.payload.get("session_id").and_then(Value::as_str);
            if !accepted.duplicate
                && !is_subagent_event(&event.payload)
                && let Some(agent_view) = &meta.info.agent
                && agent_view.provider == event.provider
                && Some(agent_view.agent_session_id.as_str()) == payload_sid
                && agent_view.agent_run_id == agent_run_id
                && let Some(tp) = event.payload.get("transcript_path").and_then(Value::as_str)
                && Path::new(tp).is_absolute()
            {
                meta.hook_transcript = Some(HookTranscript {
                    provider: event.provider,
                    agent_run_id: agent_run_id.clone(),
                    agent_session_id: agent_view.agent_session_id.clone(),
                    file: PathBuf::from(tp),
                });
                meta.next_usage_poll = 0;
            }
            if !accepted.duplicate
                && !is_subagent_event(&event.payload)
                && let Some(agent_view) = &meta.info.agent
                && agent_view.provider == event.provider
                && Some(agent_view.agent_session_id.as_str()) == payload_sid
            {
                if agent_view.agent_run_id == agent_run_id
                    && let Ok(observed_at) = i64::try_from(now)
                    && let Some(record) = HookUsage::history_entry(
                        &event,
                        &agent_view.agent_session_id,
                        Some(Path::new(&current.cwd)),
                        observed_at,
                    )
                {
                    let mut env = meta.launch_env.clone();
                    env.cwd = PathBuf::from(&current.cwd);
                    services.usage_collector.hook(
                        rollout_home(&env),
                        agent_view.agent_session_id.clone(),
                        record,
                    );
                }
                meta.hook_usage.apply(&event, &agent_run_id);
                meta.next_usage_poll = 0;
            }
            meta.info.hooks.verified = true;
            meta.info.hooks.configured = true;
            meta.info.hooks.last_success_at = Some(format_iso(now));
            if let Some(agent_view) = meta.info.agent.clone() {
                meta.selected_history = Some(SelectedHistory {
                    provider: agent_view.provider,
                    id: agent_view.agent_session_id.clone(),
                    tarmac_session_id: Some(self.session_id.clone()),
                });
                let profile = meta
                    .info
                    .foreground
                    .as_ref()
                    .and_then(|f| f.profile.clone());
                record_restore_binding(
                    &mut meta,
                    agent_view.provider,
                    &agent_view.agent_session_id,
                    profile,
                );
            }
            let has_fast_usage_source = meta.hook_transcript.is_some()
                || matches!(event.provider, Provider::Kimi | Provider::Agy)
                || meta.hook_usage.view().is_some();
            let conflict = meta
                .info
                .agent
                .as_ref()
                .map(|a| (a.provider, a.agent_session_id.clone()));
            (conflict, switched, has_fast_usage_source)
        };

        if need_reader_reset {
            *self.usage_reader.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        if let Some((provider, sid)) = agent_session_for_conflict
            && !services.allow_usage(&self.session_id, provider, &sid)
        {
            self.hide_conflicting_usage();
        }
        self.refresh_history();
        if should_poll_usage_now {
            self.refresh_usage(false).await;
        }
        services.trigger_persist();
        if !self.is_alive() || self.instance_id != event.instance_id {
            return Err(STALE_SESSION.to_owned());
        }
        services.broadcast(self.view());
        Ok(accepted.duplicate)
    }

    async fn handle_status_line(
        self: &Arc<Self>,
        services: &Arc<DaemonServices>,
        event: HookEnvelope,
        current: &Foreground,
    ) -> Result<bool, String> {
        let now = services.now();
        let at = event
            .hook_started_at
            .filter(|&at| at > 0 && at <= now)
            .unwrap_or(now);
        let id = event
            .payload
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "statusLine does not match current conversation".to_owned())?;

        if event.provider == Provider::Agy {
            {
                let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                if !id.is_empty()
                    && let Some(agent_view) = &meta.info.agent
                    && agent_view.agent_session_id != id
                {
                    return Err("statusLine does not match current conversation".to_owned());
                }
            }
            let agy_adapter = agent(Provider::Agy);
            let limits = agy_adapter.status_line_limits(&event.payload, at);
            let sl_meta = agy_adapter.status_line_meta(&event.payload);
            let account = {
                let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                let ctx = UsageContext {
                    env: &meta.launch_env,
                    pid: current.pid,
                    agent_run_id: &current.pid.to_string(),
                    agent_session_id: (!id.is_empty()).then_some(id),
                    record: None,
                };
                agy_adapter.account_key(&ctx, Some(&event.payload))
            };
            if let (Some(acc), Some(lim)) = (&account, &limits) {
                services
                    .agy_quota
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .offer(acc, lim);
            }
            {
                let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(acc) = account {
                    meta.agy_account = Some(acc);
                }
                if !id.is_empty()
                    && meta
                        .agy_status_limits
                        .as_ref()
                        .is_some_and(|(sid, _)| !sid.is_empty() && sid != id)
                {
                    meta.agy_status_limits = None;
                }
                if let Some(lim) = limits {
                    let newer = meta.agy_status_limits.as_ref().is_none_or(|(_, prev)| {
                        parse_iso(&prev.observed_at).is_none_or(|prev_ms| at as i64 >= prev_ms)
                    });
                    if newer {
                        meta.agy_status_limits = Some((id.to_owned(), lim));
                    }
                }
                if let Some(sl_meta) = sl_meta {
                    meta.status_line_meta = Some((Provider::Agy, id.to_owned(), sl_meta));
                }
                if !id.is_empty() && meta.hook_transcript.is_none() {
                    if meta
                        .usage_conversation
                        .as_ref()
                        .is_some_and(|(_, sid)| sid != id)
                    {
                        services.usage_collector.leave(&self.instance_id);
                    }
                    meta.usage_conversation = Some((Provider::Agy, id.to_owned()));
                }
                apply_agent_meta(&mut meta);
                meta.next_usage_poll = 0;
            }
            self.refresh_usage(false).await;
            services.broadcast(self.view());
            return Ok(false);
        }

        // Claude statusLine
        if event.provider != Provider::Claude || id.is_empty() {
            return Err("statusLine does not match current conversation".to_owned());
        }
        let file = event
            .payload
            .get("transcript_path")
            .and_then(Value::as_str)
            .filter(|f| !f.is_empty() && Path::new(f).is_absolute())
            .ok_or_else(|| "statusLine does not match current conversation".to_owned())?;
        {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(agent_view) = &meta.info.agent
                && agent_view.agent_session_id != id
            {
                return Err("statusLine does not match current conversation".to_owned());
            }
        }
        let claude_adapter = agent(Provider::Claude);
        let limits = claude_adapter.status_line_limits(&event.payload, at);
        let sl_meta = claude_adapter.status_line_meta(&event.payload);
        let reset_reader = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let changed = meta
                .hook_transcript
                .as_ref()
                .is_some_and(|ht| ht.agent_session_id != id);
            if changed {
                services.usage_collector.leave(&self.instance_id);
                meta.status_limits = None;
                meta.status_line_meta = None;
                meta.reader_meta = SessionMetadata::default();
                meta.info.usage = None;
            }
            if let Some(lim) = limits {
                let newer = meta.status_limits.as_ref().is_none_or(|(_, _, prev)| {
                    parse_iso(&prev.observed_at).is_none_or(|prev_ms| at as i64 >= prev_ms)
                });
                if newer {
                    meta.status_limits = Some((id.to_owned(), PathBuf::from(file), lim));
                }
            }
            if let Some(sl_meta) = sl_meta {
                meta.status_line_meta = Some((Provider::Claude, id.to_owned(), sl_meta));
            }
            meta.hook_transcript = Some(HookTranscript {
                provider: Provider::Claude,
                agent_run_id: current.pid.to_string(),
                agent_session_id: id.to_owned(),
                file: PathBuf::from(file),
            });
            meta.usage_conversation = Some((Provider::Claude, id.to_owned()));
            apply_agent_meta(&mut meta);
            meta.next_usage_poll = 0;
            changed
        };
        if reset_reader {
            *self.usage_reader.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        self.refresh_usage(false).await;
        services.broadcast(self.view());
        Ok(false)
    }

    pub async fn probe(self: &Arc<Self>, shared_table: Option<Arc<ProcessTable>>) {
        let _guard = self.probe_lock.lock().await;
        let Some(services) = self.services() else {
            return;
        };
        let (disposed, alive, pid, fallback_cwd) = {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            (
                meta.disposed,
                meta.info.alive && meta.pty_alive,
                meta.info.pid,
                meta.info.cwd.clone(),
            )
        };
        if disposed || !alive {
            self.announce_idle();
            return;
        }

        let found = tokio::task::spawn_blocking(move || match shared_table {
            Some(table) => compute_foreground_with_table(&table, pid, &fallback_cwd),
            None => compute_foreground(pid, &fallback_cwd),
        })
        .await
        .ok()
        .flatten();

        {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if meta.disposed || !meta.info.alive {
                return;
            }
        }
        let Some((found, found_model)) = found else {
            {
                let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                meta.probe_known = false;
                services.usage_collector.leave(&self.instance_id);
            }
            self.announce_idle();
            return;
        };

        let (
            before_fg,
            before_usage,
            before_history,
            fg_changed,
            launch_env,
            launch_provider,
            launch_args,
        ) = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.probe_known = true;
            let before_fg = meta.info.foreground.clone();
            let before_usage = (
                meta.info.usage.clone(),
                meta.info.usage_error.clone(),
                meta.info.agent.clone(),
            );
            let before_history = (
                meta.selected_history.clone(),
                meta.info.history.records.last().map(|r| r.seq),
                meta.info.history.error.clone(),
            );
            let fg_changed = before_fg.as_ref().map(|fg| (fg.pid, fg.provider))
                != Some((found.pid, found.provider));
            if fg_changed || before_fg.as_ref().is_some_and(|fg| fg.cwd != found.cwd) {
                services.usage_collector.leave(&self.instance_id);
            }
            meta.info.foreground = Some(found.clone());
            meta.info.shell_takeover = (found.pid == meta.info.pid
                && found.provider.is_none()
                && (found.name == "tmux"
                    || found.name.starts_with("tmux:")
                    || found.name.starts_with("tmux ")))
            .then_some(ShellTakeover::Tmux);
            if !found.cwd.is_empty() {
                meta.info.cwd = found.cwd.clone();
                if let Some(r) = meta.restore_data.as_mut() {
                    r.cwd = found.cwd.clone();
                }
            }
            if fg_changed {
                meta.next_usage_poll = 0;
                meta.info.usage = None;
                meta.info.usage_error = None;
                meta.usage_conversation = None;
                meta.hook_transcript = None;
                meta.hook_usage.reset();
                meta.status_limits = None;
                meta.agy_status_limits = None;
                meta.agy_account = None;
                meta.status_line_meta = None;
                meta.reader_meta = SessionMetadata::default();
                meta.process_model = found_model;
                meta.codex_run = None;
                meta.rollout_view = false;
                if found.provider.is_some() {
                    let _ = meta.state.bind(&self.instance_id, &found.pid.to_string());
                } else {
                    meta.state.reset();
                }
                meta.info.agent = meta.state.view();
                meta.info.hooks.verified = false;
                meta.info.hooks.last_success_at = None;
                if found.provider.is_none() {
                    meta.info.hooks.configured = false;
                    meta.info.hooks.source = None;
                    meta.info.hooks.config_error = None;
                }
                meta.selected_history = None;
                if let Some(r) = meta.restore_data.as_mut() {
                    if r.provider != found.provider || found.provider.is_none() {
                        r.provider = found.provider;
                        r.agent_session_id = None;
                    }
                    r.profile = found.profile.clone();
                }
            }
            (
                before_fg,
                before_usage,
                before_history,
                fg_changed,
                meta.launch_env.clone(),
                meta.launch_provider,
                meta.launch_args.clone(),
            )
        };

        if fg_changed {
            *self.usage_reader.lock().unwrap_or_else(|e| e.into_inner()) = None;
            services
                .codex_rollouts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.instance_id);
            if let Some(provider) = found.provider {
                let mut env = launch_env;
                env.cwd = PathBuf::from(&found.cwd);
                let args = if launch_provider == Some(provider) {
                    launch_args
                } else {
                    Vec::new()
                };
                let inspection = tokio::task::spawn_blocking(move || {
                    agent(provider).hooks().map(|h| h.inspect(&env, &args))
                })
                .await
                .ok()
                .flatten();
                let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                if meta.disposed || !meta.info.alive {
                    return;
                }
                if let Some(insp) = inspection {
                    meta.info.hooks.configured = insp.configured;
                    meta.info.hooks.source = insp.source;
                    meta.info.hooks.config_error = insp.error;
                }
            }
            self.refresh_history();
        }

        self.scan_hook_failures(&services).await;
        self.refresh_usage(true).await;

        let changed = {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if meta.disposed || !meta.info.alive {
                return;
            }
            before_fg.as_ref() != Some(&found)
                || before_usage
                    != (
                        meta.info.usage.clone(),
                        meta.info.usage_error.clone(),
                        meta.info.agent.clone(),
                    )
                || before_history
                    != (
                        meta.selected_history.clone(),
                        meta.info.history.records.last().map(|r| r.seq),
                        meta.info.history.error.clone(),
                    )
                || meta.info.hooks.error.is_some()
        };
        if changed {
            services.trigger_persist();
            services.broadcast(self.view());
        }
        self.announce_idle();
    }

    async fn scan_hook_failures(&self, services: &DaemonServices) {
        let dir = services.data_dir.join("hook-failures");
        let already_seen: HashSet<String> = self
            .meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failure_seen
            .clone();
        let dir_clone = dir.clone();
        let outcomes = tokio::task::spawn_blocking(move || {
            let Ok(entries) = fs::read_dir(&dir_clone) else {
                return Vec::new();
            };
            let mut results = Vec::new();
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().into_string().ok() else {
                    continue;
                };
                if !is_failure_marker_name(&name) || already_seen.contains(&name) {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > 1024 {
                    results.push((name, None));
                    continue;
                }
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                results.push((name, Some(parsed)));
            }
            results
        })
        .await
        .unwrap_or_default();

        if outcomes.is_empty() {
            return;
        }
        let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        for (name, parsed) in outcomes {
            meta.failure_seen.insert(name);
            if let Some(val) = parsed
                && val.get("instanceId").and_then(Value::as_str) == Some(&self.instance_id)
                && val.get("sessionId").and_then(Value::as_str) == Some(&self.session_id)
                && let Some(reason) = val.get("reason").and_then(Value::as_str)
            {
                let clipped: String = reason.chars().take(40).collect();
                meta.info.hooks.error = Some(format!("已知输入采集缺失：{clipped}"));
            }
        }
    }

    async fn refresh_usage(self: &Arc<Self>, allow_claude_cli_discovery: bool) {
        let _usage_guard = self.usage_lock.lock().await;
        let Some(services) = self.services() else {
            return;
        };
        let now = services.now();
        let (
            current,
            provider,
            expected_id,
            hook_transcript,
            launch_env,
            hooks_verified,
            hook_usage_view,
            usage_retry_at,
        ) = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let Some(current) = meta.info.foreground.clone() else {
                return;
            };
            let Some(provider) = current.provider else {
                return;
            };
            if now < meta.next_usage_poll {
                return;
            }
            meta.next_usage_poll = now.saturating_add(if provider == Provider::Claude {
                2000
            } else {
                1000
            });
            let expected_id = meta
                .info
                .agent
                .as_ref()
                .map(|a| a.agent_session_id.clone())
                .or_else(|| {
                    meta.hook_transcript
                        .as_ref()
                        .map(|ht| ht.agent_session_id.clone())
                })
                .or_else(|| {
                    meta.usage_conversation
                        .as_ref()
                        .filter(|(p, _)| *p == provider)
                        .map(|(_, id)| id.clone())
                });
            (
                current,
                provider,
                expected_id,
                meta.hook_transcript.clone(),
                meta.launch_env.clone(),
                meta.info.hooks.verified,
                meta.hook_usage.view(),
                meta.usage_retry_at,
            )
        };

        let agent_run_id = current.pid.to_string();
        let mut expected_id = expected_id;
        let mut record_file: Option<PathBuf> = hook_transcript
            .filter(|ht| {
                ht.provider == provider
                    && ht.agent_run_id == agent_run_id
                    && expected_id.as_deref() == Some(ht.agent_session_id.as_str())
            })
            .map(|ht| ht.file);

        if record_file.is_none() && matches!(provider, Provider::Claude | Provider::Codex) {
            let pid = current.pid;
            let matches = tokio::task::spawn_blocking(move || {
                open_files_matching(pid, |path| match provider {
                    Provider::Codex => is_rollout_path(path),
                    Provider::Claude => is_claude_transcript_path(path),
                    _ => false,
                })
            })
            .await
            .unwrap_or_default();
            if matches.len() == 1 {
                record_file = Some(matches[0].clone());
            }
        }

        // Shared-mode Codex rollout correlation when no hook and no open rollout file exist.
        if provider == Provider::Codex && record_file.is_none() && !hooks_verified {
            if let Some((binding, file)) = self.resolve_codex_rollout(&services, &current).await {
                record_file = Some(file.file.clone());
                expected_id = Some(file.id.clone());
                self.apply_codex_rollout(&services, &current, &binding, &file)
                    .await;
            }
        } else {
            self.leave_codex_rollout(&services);
        }

        // Check foreground didn't change.
        {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if meta.disposed || !meta.info.alive || meta.info.foreground.as_ref() != Some(&current)
            {
                return;
            }
        }

        // If no file yet and Claude CLI discovery is disallowed on this fast hook path, handle fallback.
        if record_file.is_none() && provider == Provider::Claude && !allow_claude_cli_discovery {
            return;
        }

        // Build or reuse UsageReader off the async runtime thread.
        let mut active_reader = self
            .usage_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        let retry_due = usage_retry_at > 0 && now >= usage_retry_at;
        let need_rebuild = active_reader.as_ref().is_none_or(|reader| {
            reader.provider != provider
                || reader.agent_run_id != agent_run_id
                || reader.expected_session_id != expected_id
                || record_file.as_ref().is_some_and(|f| f != &reader.file)
                || retry_due
        });

        let claude_cmd = Arc::clone(&services.claude_agents_cmd);
        let mut env_for_ctx = launch_env.clone();
        env_for_ctx.cwd = PathBuf::from(&current.cwd);
        let expected_clone = expected_id.clone();
        let record_clone = record_file.clone();
        let run_id_clone = agent_run_id.clone();

        let poll_outcome = tokio::task::spawn_blocking(move || {
            if need_rebuild {
                let ctx = UsageContext {
                    env: &env_for_ctx,
                    pid: current.pid,
                    agent_run_id: &run_id_clone,
                    agent_session_id: expected_clone.as_deref(),
                    record: record_clone.as_deref(),
                };
                let created = if provider == Provider::Claude {
                    tarmac_agents::claude::Claude.usage_reader_with(&ctx, &*claude_cmd)
                } else {
                    agent(provider).usage_reader(&ctx)
                };
                active_reader = created.map(|reader| ActiveUsageReader {
                    provider,
                    agent_run_id: run_id_clone,
                    expected_session_id: expected_clone,
                    file: record_clone.unwrap_or_default(),
                    reader,
                });
            }
            let Some(mut active) = active_reader else {
                return (None, Ok(None), None, SessionMetadata::default());
            };
            let res = active.reader.poll();
            let kimi_turn_end = if provider == Provider::Kimi {
                Some(active.reader.turn_end(0)) // will query exact open turn if needed below
            } else {
                None
            };
            let _ = kimi_turn_end;
            let history = active.reader.history_source();
            let reader_meta = active.reader.session_meta();
            (Some(active), res, history, reader_meta)
        })
        .await;

        let Ok((mut active_opt, poll_res, history, reader_meta)) = poll_outcome else {
            return;
        };

        // For Kimi: check open turn end if applicable.
        let open_kimi_turn = if provider == Provider::Kimi {
            self.meta
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .state
                .open_kimi_turn()
        } else {
            None
        };
        let kimi_turn_end = open_kimi_turn.and_then(|turn| {
            active_opt
                .as_ref()
                .and_then(|active| active.reader.turn_end(turn))
        });

        let account_file = if let Some(active) = active_opt.take() {
            let f = active.file.clone();
            *self.usage_reader.lock().unwrap_or_else(|e| e.into_inner()) = Some(active);
            Some(f)
        } else {
            None
        };

        // Re-check liveness before applying result.
        {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if meta.disposed || !meta.info.alive || meta.info.foreground.as_ref() != Some(&current)
            {
                return;
            }
            if meta.probe_known
                && let Some(source) = history
                && source.conversation.provider == provider
                && expected_id
                    .as_ref()
                    .is_none_or(|id| id == &source.conversation.native_id)
                && meta.info.agent.as_ref().is_none_or(|agent| {
                    agent.provider == provider
                        && agent.agent_session_id == source.conversation.native_id
                })
            {
                services.usage_collector.watch(
                    &self.instance_id,
                    source,
                    PathBuf::from(&current.cwd),
                );
            }
        }

        match poll_res {
            Ok(polled_usage) => {
                let mut usage = polled_usage.or(hook_usage_view);
                if let Some(usage_mut) = usage.as_mut() {
                    self.merge_rate_limits(
                        &services,
                        usage_mut,
                        &agent_run_id,
                        account_file.as_deref(),
                    );
                }

                let mut conflict_conv: Option<(Provider, String)> = None;
                let mut trigger_kimi_quota_poll: Option<PathBuf> = None;
                {
                    let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                    if meta.disposed || !meta.info.alive {
                        return;
                    }
                    if let (Some(turn), Some(ended), Some(sid)) =
                        (open_kimi_turn, kimi_turn_end, expected_id.as_deref())
                        && meta.state.kimi_turn_ended(
                            sid,
                            &agent_run_id,
                            turn,
                            &ended.reason,
                            ended.time,
                        )
                    {
                        meta.info.agent = meta.state.view();
                    }
                    meta.usage_conversation = usage
                        .as_ref()
                        .map(|u| (u.provider, u.agent_session_id.clone()));
                    if let Some(u) = &usage {
                        conflict_conv = Some((u.provider, u.agent_session_id.clone()));
                    }
                    meta.info.usage_error = None;
                    meta.usage_logged_reason = None;
                    meta.usage_retry_at = 0;
                    meta.reader_meta = reader_meta;
                    if let Some(mut u) = usage {
                        if u.provider == Provider::Kimi {
                            let mut env = meta.launch_env.clone();
                            env.cwd = PathBuf::from(&current.cwd);
                            let khome = kimi_home(&env);
                            if let Some(limits) = services.kimi_quota.limits(&khome, now) {
                                u.rate_limits = Some(limits);
                            }
                            trigger_kimi_quota_poll = Some(khome);
                        }
                        meta.info.usage = Some(u);
                    } else {
                        meta.info.usage = None;
                    }
                    apply_agent_meta(&mut meta);
                }
                if let Some((prov, sid)) = conflict_conv
                    && !services.allow_usage(&self.session_id, prov, &sid)
                {
                    self.hide_conflicting_usage();
                }
                if let Some(khome) = trigger_kimi_quota_poll {
                    let weak_self = Arc::downgrade(self);
                    let services_clone = Arc::clone(&services);
                    tokio::task::spawn_blocking(move || {
                        services_clone.kimi_quota.poll(
                            &khome,
                            &*services_clone.http_client,
                            services_clone.now(),
                        );
                        if let Some(ctx) = weak_self.upgrade()
                            && ctx.apply_kimi_quota(&services_clone, &khome)
                        {
                            services_clone.broadcast(ctx.view());
                        }
                    });
                }
            }
            Err(error) => {
                let reason = error.to_string();
                let mut should_log = false;
                {
                    let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                    if meta.disposed || !meta.info.alive {
                        return;
                    }
                    meta.info.usage = None;
                    meta.info.usage_error = Some(format!("暂时无法读取当前会话用量：{reason}"));
                    meta.usage_retry_at = now.saturating_add(USAGE_RETRY_MS);
                    if meta.usage_logged_reason.as_deref() != Some(&reason) {
                        meta.usage_logged_reason = Some(reason.clone());
                        should_log = true;
                    }
                }
                if should_log {
                    let pname = match provider {
                        Provider::Claude => "claude",
                        Provider::Codex => "codex",
                        Provider::Kimi => "kimi",
                        Provider::Agy => "agy",
                    };
                    services.log.write(&format!(
                        "usage read failed ({pname}) session {}: {reason}",
                        self.session_id
                    ));
                }
            }
        }
    }

    fn apply_kimi_quota(&self, services: &DaemonServices, khome: &Path) -> bool {
        let limits = services.kimi_quota.limits(khome, services.now());
        let Some(limits) = limits else {
            return false;
        };
        let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        let Some(usage) = meta.info.usage.as_mut() else {
            return false;
        };
        if usage.provider != Provider::Kimi {
            return false;
        }
        let changed = usage.rate_limits.as_ref() != Some(&limits);
        usage.rate_limits = Some(limits);
        changed
    }

    fn merge_rate_limits(
        &self,
        services: &DaemonServices,
        usage: &mut TokenUsage,
        agent_run_id: &str,
        transcript_file: Option<&Path>,
    ) {
        let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        match usage.provider {
            Provider::Claude => {
                let cache = usage.rate_limits.take();
                let snapshot = meta
                    .status_limits
                    .as_ref()
                    .filter(|(sid, file, _)| {
                        sid == &usage.agent_session_id
                            && transcript_file.is_some_and(|tf| tf == file.as_path())
                    })
                    .map(|(_, _, lim)| lim.clone());
                let limits = pick_newer_limits(snapshot, cache);
                let previous = meta
                    .info
                    .usage
                    .as_ref()
                    .filter(|u| {
                        u.agent_session_id == usage.agent_session_id
                            && u.agent_run_id == agent_run_id
                    })
                    .and_then(|u| u.rate_limits.clone());
                let own = pick_newer_limits(limits.clone(), previous);
                let account = transcript_file.and_then(tarmac_agents::claude::account_of);
                if let (Some(acc), Some(lim)) = (&account, &limits) {
                    services
                        .claude_quota
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .offer(acc, lim);
                }
                let shared = account.and_then(|acc| {
                    services
                        .claude_quota
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .shared(&acc, own.as_ref())
                });
                usage.rate_limits = shared.or(own);
            }
            Provider::Agy => {
                let snapshot = meta
                    .agy_status_limits
                    .as_ref()
                    .filter(|(sid, _)| sid.is_empty() || sid == &usage.agent_session_id)
                    .map(|(_, lim)| lim.clone());
                let previous = meta
                    .info
                    .usage
                    .as_ref()
                    .filter(|u| {
                        u.agent_session_id == usage.agent_session_id
                            && u.agent_run_id == agent_run_id
                    })
                    .and_then(|u| u.rate_limits.clone());
                let own = pick_newer_limits(snapshot, previous);
                let shared = meta.agy_account.as_deref().and_then(|acc| {
                    services
                        .agy_quota
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .shared(acc, own.as_ref())
                });
                usage.rate_limits = shared.or(own);
            }
            _ => {}
        }
    }

    async fn resolve_codex_rollout(
        &self,
        services: &Arc<DaemonServices>,
        current: &Foreground,
    ) -> Option<(RolloutBinding, RolloutFile)> {
        let cached_pid = self
            .meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .codex_run;
        let started_at = match cached_pid {
            Some((pid, started)) if pid == current.pid => started,
            _ => {
                let pid = current.pid;
                let started = tokio::task::spawn_blocking(move || {
                    tarmac_sys::process::process_started_at(pid)
                })
                .await
                .ok()
                .flatten()?;
                let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                if meta.info.foreground.as_ref() != Some(current) {
                    return None;
                }
                meta.codex_run = Some((current.pid, started as i64));
                started as i64
            }
        };

        let (home, enters) = {
            let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let mut env = meta.launch_env.clone();
            env.cwd = PathBuf::from(&current.cwd);
            (rollout_home(&env), meta.codex_enters.clone())
        };
        let key = self.instance_id.clone();
        let pid = current.pid;
        let cwd = current.cwd.clone();
        let now = services.now() as i64;
        let services_clone = Arc::clone(services);
        tokio::task::spawn_blocking(move || {
            let mut tracker = services_clone
                .codex_rollouts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            tracker.report(RolloutRun {
                key: key.clone(),
                home,
                pid,
                cwd,
                started_at,
                enters,
            });
            tracker
                .resolve(&key, now)
                .map(|(b, f)| (b.clone(), f.clone()))
        })
        .await
        .ok()
        .flatten()
    }

    async fn apply_codex_rollout(
        &self,
        services: &Arc<DaemonServices>,
        current: &Foreground,
        binding: &RolloutBinding,
        file: &RolloutFile,
    ) {
        let activity = rollout_activity(file, binding.from);
        let approval = if activity.activity == Activity::Working {
            let guard = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().is_some_and(|term_state| {
                let screen = term_state.terminal.screen_text(0, false);
                let lines: Vec<&str> = screen.text.lines().collect();
                agent(Provider::Codex).approval_on_screen(&lines)
            })
        } else {
            false
        };
        let view = tarmac_proto::AgentView {
            provider: Provider::Codex,
            agent_session_id: file.id.clone(),
            agent_run_id: current.pid.to_string(),
            activity: if approval {
                Activity::Permission
            } else {
                activity.activity
            },
            reason: if approval {
                Some("screen_approval_prompt".to_owned())
            } else {
                activity.reason.map(str::to_owned)
            },
            turn_id: activity.turn_id,
            pending_tools: Vec::new(),
            model: None,
            reasoning_effort: None,
        };
        {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.info.agent = Some(view);
            apply_agent_meta(&mut meta);
            meta.rollout_view = true;
            meta.selected_history = Some(SelectedHistory {
                provider: Provider::Codex,
                id: file.id.clone(),
                tarmac_session_id: Some(self.session_id.clone()),
            });
            let profile = meta
                .info
                .foreground
                .as_ref()
                .and_then(|f| f.profile.clone());
            record_restore_binding(&mut meta, Provider::Codex, &file.id, profile);
        }
        let mut changed = false;
        for prompt in &file.prompts {
            let event_id = format!("codex-rollout:{}", prompt.id);
            if prompt.at < binding.from || services.history.has_event(&event_id) {
                continue;
            }
            let at_iso = format_iso(prompt.at.max(0) as u64);
            match services
                .history
                .accept_prompt(
                    &event_id,
                    Provider::Codex,
                    &file.id,
                    &at_iso,
                    &prompt.text,
                    &self.session_id,
                )
                .await
            {
                Ok(outcome) if !outcome.duplicate => changed = true,
                Ok(_) => {}
                Err(_) => {
                    changed = true;
                    break;
                }
            }
            let same_fg = {
                let meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                !meta.disposed && meta.info.alive && meta.info.foreground.as_ref() == Some(current)
            };
            if !same_fg {
                return;
            }
        }
        if changed {
            self.refresh_history();
        }
    }

    fn leave_codex_rollout(&self, services: &DaemonServices) {
        let should_remove = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let had = meta.codex_run.is_some() || meta.rollout_view;
            meta.codex_run = None;
            if meta.rollout_view {
                meta.info.agent = meta.state.view();
                meta.rollout_view = false;
            }
            had
        };
        if should_remove {
            services
                .codex_rollouts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.instance_id);
        }
    }
}

fn pick_newer_limits(a: Option<RateLimits>, b: Option<RateLimits>) -> Option<RateLimits> {
    match (a, b) {
        (Some(x), Some(y)) => {
            let xm = parse_iso(&x.observed_at).unwrap_or(i64::MIN);
            let ym = parse_iso(&y.observed_at).unwrap_or(i64::MIN);
            if xm >= ym { Some(x) } else { Some(y) }
        }
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn bounded_history(mut full: HistoryView) -> HistoryView {
    let total = full.records.len();
    let mut budget = MAX_HISTORY_BYTES;
    let mut visible = Vec::new();
    let mut preview = false;
    for record in full.records.into_iter().rev() {
        let bytes = serde_json::to_vec(&record).map_or(0, |v| v.len());
        if bytes <= budget {
            budget -= bytes;
            visible.push(record);
            continue;
        }
        if visible.is_empty() {
            let clipped: String = record.prompt.chars().take(PREVIEW_CHARS).collect();
            let mut preview_rec = record;
            preview_rec.prompt = clipped;
            visible.push(preview_rec);
            preview = true;
        }
        break;
    }
    visible.reverse();
    if visible.len() != total || preview {
        full.display_note = Some(format!(
            "显示最近 {}／{total} 条{}；完整记录保存在本机。",
            visible.len(),
            if preview {
                "，超长输入仅显示预览"
            } else {
                ""
            }
        ));
    }
    full.records = visible;
    full
}

fn merge_context(
    primary: Option<&ContextUsage>,
    fallback: Option<&ContextUsage>,
) -> Option<ContextUsage> {
    match (primary, fallback) {
        (Some(p), Some(f)) => {
            let limit = p.limit_tokens.or(f.limit_tokens);
            Some(context_from_counts(p.used_tokens, limit, p.used_percent))
        }
        (Some(p), None) => Some(p.clone()),
        (None, Some(f)) => Some(f.clone()),
        (None, None) => None,
    }
}

fn apply_agent_meta(meta: &mut SessionMeta) {
    let sl_match = |provider: Provider, sid: &str| {
        meta.status_line_meta
            .as_ref()
            .filter(|(p, sl_sid, _)| *p == provider && (sl_sid.is_empty() || sl_sid == sid))
            .map(|(_, _, m)| m)
    };

    let reader_model = meta.reader_meta.model.clone();
    let reader_effort = meta.reader_meta.reasoning_effort;
    let reader_context = meta.reader_meta.context.clone();
    let process_model = meta.process_model.clone();

    if let Some(usage) = meta.info.usage.as_ref() {
        let sl_ctx = sl_match(usage.provider, &usage.agent_session_id)
            .and_then(|sl| sl.context.as_ref())
            .cloned();
        let fallback_ctx = usage.context.as_ref().or(reader_context.as_ref()).cloned();
        let merged_ctx = merge_context(sl_ctx.as_ref(), fallback_ctx.as_ref());
        if let Some(usage_mut) = meta.info.usage.as_mut() {
            usage_mut.context = merged_ctx;
        }
    }

    if let Some(agent_view) = meta.info.agent.as_ref() {
        let provider = agent_view.provider;
        let sid = agent_view.agent_session_id.clone();
        let sl = sl_match(provider, &sid).cloned();
        let (model, effort) = match provider {
            Provider::Claude | Provider::Agy => (
                sl.as_ref().and_then(|m| m.model.clone()).or(reader_model),
                sl.as_ref()
                    .and_then(|m| m.reasoning_effort)
                    .or(reader_effort),
            ),
            Provider::Codex => (reader_model.or(process_model), reader_effort),
            Provider::Kimi => (reader_model, reader_effort),
        };
        if let Some(agent_mut) = meta.info.agent.as_mut() {
            agent_mut.model = model;
            agent_mut.reasoning_effort = effort;
        }
    }
}

fn compute_foreground(root_pid: u32, fallback_cwd: &str) -> Option<(Foreground, Option<String>)> {
    let sys_fg = sys_foreground(root_pid, &Classifier)?;
    Some(describe_foreground(sys_fg, fallback_cwd))
}

fn compute_foreground_with_table(
    table: &ProcessTable,
    root_pid: u32,
    fallback_cwd: &str,
) -> Option<(Foreground, Option<String>)> {
    let sys_fg = foreground_with_table(table, root_pid, &Classifier)?;
    Some(describe_foreground(sys_fg, fallback_cwd))
}

fn describe_foreground(
    sys_fg: tarmac_sys::process::Foreground,
    fallback_cwd: &str,
) -> (Foreground, Option<String>) {
    let id = identify(&sys_fg.process);
    let mut profile = id.as_ref().and_then(|i| i.profile.clone());
    let mut process_model = id
        .as_ref()
        .and_then(|i| agent(i.provider).process_model(&sys_fg.process));
    // An unwrapped native Codex child inherits `-p`/`--profile` and `--model` from its npm launcher parent.
    if id.as_ref().map(|i| i.provider) == Some(Provider::Codex)
        && let Some(parent) = sys_fg.tree.iter().find(|p| p.pid == sys_fg.process.ppid)
        && agent(Provider::Codex).unwraps_to(parent, &sys_fg.process)
    {
        if profile.is_none() {
            profile = identify(parent).and_then(|p| p.profile);
        }
        if process_model.is_none() {
            process_model = agent(Provider::Codex).process_model(parent);
        }
    }
    let name = match &id {
        Some(i) => match i.provider {
            Provider::Claude => "claude".to_owned(),
            Provider::Codex => "codex".to_owned(),
            Provider::Kimi => "kimi".to_owned(),
            Provider::Agy => "agy".to_owned(),
        },
        None => sys_fg
            .process
            .command
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&sys_fg.process.command)
            .to_owned(),
    };
    (
        Foreground {
            pid: sys_fg.process.pid,
            name,
            cwd: sys_fg.cwd.unwrap_or_else(|| fallback_cwd.to_owned()),
            provider: id.map(|i| i.provider),
            profile,
        },
        process_model,
    )
}

fn is_failure_marker_name(name: &str) -> bool {
    name.len() == 41
        && name.ends_with(".json")
        && name[..36]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn input_contains_enter(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"\x1b[200~") || bytes.starts_with(b"\x1b[M") || bytes == b"\x1b\r" {
        return false;
    }
    bytes.contains(&b'\r')
}

fn is_claude_transcript_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let Some((_, rest)) = normalized.rsplit_once("/projects/") else {
        return false;
    };
    let Some((project, file)) = rest.split_once('/') else {
        return false;
    };
    if project.is_empty() || file.contains('/') {
        return false;
    }
    let lower = file.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".jsonl") else {
        return false;
    };
    stem.len() == 36
        && stem.bytes().enumerate().all(|(idx, b)| match idx {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

#[cfg(test)]
mod tests {
    use super::input_contains_enter;

    #[test]
    fn input_contains_enter_detects_submit_and_ignores_paste_mouse_and_modified_enter() {
        assert!(input_contains_enter(b"\r"));
        assert!(input_contains_enter(b"hello\r"));
        assert!(!input_contains_enter(b"hello"));
        assert!(!input_contains_enter(b"\x1b\r"));
        assert!(!input_contains_enter(b"\x1b[13;2u"));
        assert!(!input_contains_enter(b"\x1b[200~line1\rline2\x1b[201~"));
        assert!(!input_contains_enter(b"\x1b[M \r "));
    }
}
