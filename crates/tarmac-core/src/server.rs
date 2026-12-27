//! Daemon server: data directory lease, socket/pipe listener, request routing and lifecycle
//! (ported from `packages/daemon/src/server.ts`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{Value, json};
use tarmac_agents::claude::{AccountQuota, AgentsCommand, ClaudeCli};
use tarmac_agents::codex::CodexRolloutTracker;
use tarmac_agents::http::HttpClient;
use tarmac_agents::kimi::KimiQuota;
use tarmac_proto::{
    AUTHENTICATION_FAILED, CreateOptions, DAEMON_INITIALIZING, DAEMON_SHUTTING_DOWN,
    DesktopExitResult, DesktopRegistered, FRAME_BYTES, FrameDecoder, INVALID_REMOTE_REQUEST,
    Platform, REMOTE_SCREEN_LINES, REMOTE_TEXT_BYTES, Request, RequestFrame, ResultFrame,
    ServerFrame, SessionInfo, endpoint_path, new_token, same_token, token_required, valid_origin,
};
use tarmac_sys::env::current_user;
use tarmac_sys::files;
use tarmac_sys::lease::{DataDirLease, claim_runtime};
use tarmac_sys::process::ProcessTable;
use tarmac_sys::system::sample_system;
use tarmac_sys::transport::{LocalListener, LocalStream};
use tarmac_term::RETAIN_BYTES;
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;

use crate::history::{HistoryStore, SyncMode};
use crate::hook_failures;
use crate::http::ReqwestHttpClient;
use crate::log::DaemonLog;
use crate::peer::PeerHandle;
use crate::registry::{RegistryStore, load_registry};
use crate::session::{DaemonServices, SessionContext};
use crate::time::now_ms;
use crate::uploads::UploadStore;
use crate::usage::{UsageCollector, UsageStats};
use crate::workspace::inspect_directories;

const MAX_IN_FLIGHT_REQUESTS: usize = 32;
const READ_CHUNK_BYTES: usize = 64 * 1024;
const PROBE_INTERVAL: Duration = Duration::from_millis(500);
const SYNC_INTERVAL: Duration = Duration::from_millis(50);

pub struct DaemonOptions {
    /// Overrides [`token_required`] (tests enable it on POSIX to cover auth).
    pub require_token: Option<bool>,
    /// Overrides [`RETAIN_BYTES`] (tests shrink it to exercise resync).
    pub output_retain_bytes: Option<usize>,
    pub history_sync_mode: SyncMode,
    pub http_client: Arc<dyn HttpClient + Send + Sync>,
    pub claude_agents_cmd: Arc<dyn AgentsCommand + Send + Sync>,
    pub home_dir: Option<PathBuf>,
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            require_token: None,
            output_retain_bytes: None,
            history_sync_mode: SyncMode::Batched,
            http_client: Arc::new(ReqwestHttpClient),
            claude_agents_cmd: Arc::new(ClaudeCli),
            home_dir: None,
            now_ms: Arc::new(now_ms),
        }
    }
}

pub struct Daemon {
    data_dir: PathBuf,
    socket_path: String,
    token: Option<String>,
    services: Arc<DaemonServices>,
    usage_stats: UsageStats,
    registry: Arc<RegistryStore>,
    state: StdMutex<DaemonLifecycle>,
    in_flight_creates: StdMutex<HashSet<u64>>,
    next_create_id: AtomicU64,
    next_peer_id: AtomicU64,
    creates_drained: Notify,
    stop_lock: AsyncMutex<()>,
    stopped: Notify,
    files: crate::files::FileService,
}

#[derive(Default)]
struct DaemonLifecycle {
    started: bool,
    ready: bool,
    closing: bool,
    shutdown_requested: bool,
    stopped: bool,
    lease: Option<DataDirLease>,
    accept_task: Option<JoinHandle<()>>,
    probe_task: Option<JoinHandle<()>>,
    persist_task: Option<JoinHandle<()>>,
    sync_task: Option<JoinHandle<()>>,
    usage_task: Option<JoinHandle<()>>,
}

impl Daemon {
    pub fn new(data_dir: impl AsRef<Path>, options: DaemonOptions) -> Result<Arc<Self>, String> {
        let raw_dir = data_dir.as_ref();
        let data_dir = if raw_dir.is_absolute() {
            raw_dir.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(raw_dir)
        };
        let platform = Platform::current();
        let user = current_user();
        let socket_path = endpoint_path(&data_dir.to_string_lossy(), platform, &user)
            .map_err(|e| e.to_string())?;
        let require_token = options
            .require_token
            .unwrap_or_else(|| token_required(platform));
        let token = if require_token {
            Some(new_token().map_err(|e| e.to_string())?)
        } else {
            None
        };

        let log = Arc::new(DaemonLog::new(&data_dir));
        let history = HistoryStore::with_sync_mode(data_dir.clone(), options.history_sync_mode);
        let uploads = Arc::new(UploadStore::new(data_dir.join("uploads")));
        let usage_stats = UsageStats::new(&data_dir);
        let services = Arc::new(DaemonServices {
            data_dir: data_dir.clone(),
            socket_path: socket_path.clone(),
            token: token.clone(),
            output_retain_bytes: options.output_retain_bytes.unwrap_or(RETAIN_BYTES),
            log,
            history,
            uploads,
            usage_collector: UsageCollector::default(),
            codex_rollouts: StdMutex::new(CodexRolloutTracker::new()),
            kimi_quota: Arc::new(KimiQuota::new()),
            claude_quota: StdMutex::new(AccountQuota::default()),
            agy_quota: StdMutex::new(AccountQuota::default()),
            http_client: options.http_client,
            claude_agents_cmd: options.claude_agents_cmd,
            home_dir_override: options.home_dir,
            now_ms: options.now_ms,
            peers: StdMutex::new(HashMap::new()),
            sessions: StdMutex::new(HashMap::new()),
            terminal_theme: AtomicU8::new(0),
            persist_notify: Notify::new(),
        });
        let registry = RegistryStore::new(data_dir.clone(), serde_json::Map::new());

        Ok(Arc::new(Self {
            data_dir,
            socket_path,
            token,
            services,
            usage_stats,
            registry,
            state: StdMutex::new(DaemonLifecycle::default()),
            in_flight_creates: StdMutex::new(HashSet::new()),
            next_create_id: AtomicU64::new(1),
            next_peer_id: AtomicU64::new(1),
            creates_drained: Notify::new(),
            stop_lock: AsyncMutex::new(()),
            stopped: Notify::new(),
            files: crate::files::FileService::new(),
        }))
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn socket_path(&self) -> &str {
        &self.socket_path
    }

    pub fn usage_stats(&self) -> &UsageStats {
        &self.usage_stats
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        let sessions: Vec<Arc<SessionContext>> = {
            self.services
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect()
        };
        sessions.into_iter().map(|s| s.view()).collect()
    }

    pub async fn start(self: &Arc<Self>) -> Result<(), String> {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.started || state.closing || state.stopped {
                return Err("daemon is already started".to_owned());
            }
            state.started = true;
        }

        let start_res = async {
            files::ensure_private_data_dir(&self.data_dir).map_err(|e| e.to_string())?;
            files::create_private_dir_all(&self.data_dir.join("hook-failures"))
                .map_err(|e| e.to_string())?;
            let mut lease = claim_runtime(&self.data_dir, &self.socket_path)
                .await
                .map_err(|e| e.to_string())?;
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.closing {
                    drop(state);
                    let _ = lease.release();
                    return Err("daemon shutting down".to_owned());
                }
                state.lease = Some(lease);
            }

            let listener = LocalListener::bind(&self.socket_path)
                .await
                .map_err(|e| e.to_string())?;
            if let Some(token) = &self.token {
                files::write_token(&self.data_dir, token).map_err(|e| e.to_string())?;
            }

            // Start accepting connections while initialization finishes; unready requests fail
            // cleanly with DAEMON_INITIALIZING until `ready = true`.
            let accept_daemon = Arc::clone(self);
            let accept_task = tokio::spawn(async move {
                accept_daemon.run_accept(listener).await;
            });
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.closing {
                    accept_task.abort();
                    return Err("daemon shutting down".to_owned());
                }
                state.accept_task = Some(accept_task);
            }

            let _ = self.services.history.initialize().await;
            self.services.uploads.clear_all().await;

            let dir = self.data_dir.clone();
            let snapshot = tokio::task::spawn_blocking(move || load_registry(&dir))
                .await
                .map_err(|e| e.to_string())??;
            self.registry.set_root_extra(snapshot.root_extra);
            {
                let mut sessions = self
                    .services
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for entry in snapshot.entries {
                    let ctx = SessionContext::restore(&self.services, entry);
                    sessions.insert(ctx.session_id.clone(), ctx);
                }
            }
            if snapshot.migrated_v1 {
                self.persist().await?;
            }

            let probe_daemon = Arc::clone(self);
            let probe_task = tokio::spawn(async move {
                probe_daemon.run_probe_loop().await;
            });
            let persist_daemon = Arc::clone(self);
            let persist_task = tokio::spawn(async move {
                persist_daemon.run_persist_loop().await;
            });
            let sync_daemon = Arc::clone(self);
            let sync_task = tokio::spawn(async move {
                sync_daemon.run_sync_loop().await;
            });

            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closing {
                probe_task.abort();
                persist_task.abort();
                sync_task.abort();
                return Err("daemon shutting down".to_owned());
            }
            state.probe_task = Some(probe_task);
            state.persist_task = Some(persist_task);
            state.sync_task = Some(sync_task);
            state.usage_task = Some(self.services.usage_collector.start(
                self.usage_stats.clone(),
                Arc::clone(&self.services.log),
                Arc::clone(&self.services.now_ms),
            ));
            state.ready = true;
            Ok(())
        }
        .await;

        if let Err(err) = start_res {
            self.stop().await;
            return Err(err);
        }
        Ok(())
    }

    pub async fn persist(&self) -> Result<(), String> {
        let services = &self.services;
        self.registry
            .persist_with(|| {
                let sessions = services.sessions.lock().unwrap_or_else(|e| e.into_inner());
                sessions.values().map(|ctx| ctx.registry_entry()).collect()
            })
            .await
    }

    pub async fn stop(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closing = true;
            state.ready = false;
            if state.stopped {
                return;
            }
        }
        let _guard = self.stop_lock.lock().await;
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.stopped {
                return;
            }
        }

        let (accept_task, probe_task, persist_task, sync_task, usage_task) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                state.accept_task.take(),
                state.probe_task.take(),
                state.persist_task.take(),
                state.sync_task.take(),
                state.usage_task.take(),
            )
        };

        if let Some(t) = accept_task {
            t.abort();
            let _ = t.await;
        }
        if let Some(t) = probe_task {
            t.abort();
            let _ = t.await;
        }
        if let Some(t) = persist_task {
            t.abort();
            let _ = t.await;
        }
        if let Some(t) = sync_task {
            t.abort();
            let _ = t.await;
        }

        // Wait for any in-flight `create` calls to finish spawning/cancelling.
        loop {
            let notified = self.creates_drained.notified();
            if self
                .in_flight_creates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
            {
                break;
            }
            notified.await;
        }

        let sessions: Vec<Arc<SessionContext>> = {
            self.services
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect()
        };
        for session in &sessions {
            session.mark_shutdown_restore();
            session.close();
        }
        for session in &sessions {
            session.force_kill_after(Duration::from_millis(1500)).await;
        }
        for session in &sessions {
            session.teardown().await;
        }
        self.services.usage_collector.stop();
        if let Some(task) = usage_task {
            let _ = task.await;
        }

        let _ = self.services.history.sync().await;
        let _ = self.persist().await;

        let peers: Vec<Arc<PeerHandle>> = {
            self.services
                .peers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
                .map(|(_, p)| p)
                .collect()
        };
        for peer in peers {
            peer.close();
            self.files.peer_closed(peer.id);
        }

        let lease = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.stopped = true;
            state.lease.take()
        };
        if let Some(mut lease) = lease {
            let _ = lease.release();
        }
        self.stopped.notify_waiters();
    }

    pub async fn wait_stopped(&self) {
        loop {
            let notified = self.stopped.notified();
            if self.state.lock().unwrap_or_else(|e| e.into_inner()).stopped {
                return;
            }
            notified.await;
        }
    }

    async fn run_accept(self: Arc<Self>, mut listener: LocalListener) {
        while let Ok(stream) = listener.accept().await {
            let daemon = Arc::clone(&self);
            tokio::spawn(async move {
                daemon.serve_connection(stream).await;
            });
        }
    }

    async fn run_probe_loop(self: Arc<Self>) {
        let mut interval = tokio::time::interval(PROBE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let live_sessions: Vec<Arc<SessionContext>> = {
                self.services
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .filter(|s| s.is_alive())
                    .cloned()
                    .collect()
            };
            if live_sessions.is_empty() {
                continue;
            }
            // Share one OS process-table snapshot across every session in this tick.
            let failure_dir = self.data_dir.join("hook-failures");
            let (table, failures) = tokio::task::spawn_blocking(move || {
                (
                    ProcessTable::snapshot().ok().map(Arc::new),
                    hook_failures::take(&failure_dir),
                )
            })
            .await
            .unwrap_or_default();
            for session in live_sessions {
                if let Some(failure) = failures.iter().find(|failure| {
                    failure.session_id == session.session_id
                        && failure.instance_id == session.instance_id
                }) {
                    session.hook_failed(&failure.reason);
                }
                session.probe(table.clone()).await;
            }
        }
    }

    async fn run_persist_loop(self: Arc<Self>) {
        loop {
            self.services.persist_notify.notified().await;
            let _ = self.persist().await;
        }
    }

    async fn run_sync_loop(self: Arc<Self>) {
        let mut interval = tokio::time::interval(SYNC_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let _ = self.services.history.sync().await;
        }
    }

    async fn serve_connection(self: Arc<Self>, stream: LocalStream) {
        let peer_id = self.next_peer_id.fetch_add(1, Ordering::Relaxed);
        let peer = PeerHandle::new(
            peer_id,
            self.token.is_none(),
            Arc::clone(&self.services.log),
        );
        {
            self.services
                .peers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(peer_id, Arc::clone(&peer));
        }
        let (mut reader, writer) = tokio::io::split(stream);
        let writer_peer = Arc::clone(&peer);
        let writer_task = tokio::spawn(async move {
            writer_peer.run_writer(writer).await;
        });

        let mut decoder = FrameDecoder::<RequestFrame>::new();
        let mut buf = vec![0u8; READ_CHUNK_BYTES];
        let in_flight = Arc::new(AtomicU64::new(0));
        let stop_reading = Arc::new(AtomicBool::new(false));

        'read: loop {
            if peer.is_closed() || stop_reading.load(Ordering::Acquire) {
                break;
            }
            let n = match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            decoder.feed(&buf[..n]);
            while let Some(frame_res) = decoder.next_frame() {
                let req_frame = match frame_res {
                    Ok(frame) => frame,
                    Err(error) => {
                        self.services
                            .log
                            .write(&format!("closed connection: {error}"));
                        if let Some(reply) = error.reply() {
                            peer.send(&ServerFrame::Result(reply));
                        }
                        break 'read;
                    }
                };
                if !peer.is_authenticated() && !matches!(req_frame.request, Request::Auth { .. }) {
                    self.services
                        .log
                        .write("closed connection: request before authentication");
                    break 'read;
                }
                let current_in_flight = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                if current_in_flight > MAX_IN_FLIGHT_REQUESTS as u64 {
                    self.services
                        .log
                        .write("closed connection: more than 32 requests in flight");
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    break 'read;
                }
                // Handle `auth` synchronously before parsing subsequent frames in the same chunk.
                if let Request::Auth { token } = req_frame.request {
                    let result = match &self.token {
                        None => ResultFrame::success(req_frame.id, Value::Null),
                        Some(expected) if same_token(expected, &token) => {
                            peer.set_authenticated(true);
                            ResultFrame::success(req_frame.id, Value::Null)
                        }
                        Some(_) => {
                            stop_reading.store(true, Ordering::Release);
                            ResultFrame::failure(req_frame.id, AUTHENTICATION_FAILED)
                        }
                    };
                    peer.send(&ServerFrame::Result(result));
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    if stop_reading.load(Ordering::Acquire) {
                        break 'read;
                    }
                    continue;
                }

                let daemon = Arc::clone(&self);
                let peer_clone = Arc::clone(&peer);
                let in_flight_clone = Arc::clone(&in_flight);
                tokio::spawn(async move {
                    let id = req_frame.id;
                    if req_frame.request.is_file_request() {
                        let frame = daemon
                            .handle_file_request(&peer_clone, id, req_frame.request)
                            .await;
                        peer_clone.send(&ServerFrame::Result(frame));
                        in_flight_clone.fetch_sub(1, Ordering::AcqRel);
                        return;
                    }
                    let is_hook = matches!(req_frame.request, Request::Hook { .. });
                    let hook_provider = match &req_frame.request {
                        Request::Hook { event } => Some(format!("{:?}", event.provider)),
                        _ => None,
                    };
                    let res = daemon.handle_request(&peer_clone, req_frame.request).await;
                    let frame = match res {
                        Ok(value) => ResultFrame::success(id, value),
                        Err(error) => {
                            if is_hook {
                                let pname = hook_provider.unwrap_or_default().to_lowercase();
                                daemon
                                    .services
                                    .log
                                    .write(&format!("hook rejected ({pname}): {error}"));
                            }
                            ResultFrame::failure(id, error)
                        }
                    };
                    peer_clone.send(&ServerFrame::Result(frame));
                    in_flight_clone.fetch_sub(1, Ordering::AcqRel);
                });
            }
            if decoder.buffered() >= FRAME_BYTES {
                self.services
                    .log
                    .write("closed connection: request exceeds frame limit");
                break;
            }
        }

        // Wait briefly for queued auth rejection / error reply to flush before closing writer.
        tokio::task::yield_now().await;
        peer.close();
        self.files.peer_closed(peer_id);
        let _ = writer_task.await;

        self.services
            .peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&peer_id);
        let sessions: Vec<Arc<SessionContext>> = {
            self.services
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect()
        };
        for session in sessions {
            session.release_owner_for_peer(peer_id);
        }
    }

    fn session_of(
        &self,
        session_id: &str,
        instance_id: &str,
    ) -> Result<Arc<SessionContext>, String> {
        let session = self
            .services
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
            .ok_or_else(|| tarmac_proto::STALE_SESSION.to_owned())?;
        session.match_instance(instance_id)?;
        Ok(session)
    }

    /// Project file requests (spec section 14) answer with an error code and a message.
    async fn handle_file_request(
        self: &Arc<Self>,
        peer: &Arc<PeerHandle>,
        id: String,
        request: Request,
    ) -> ResultFrame {
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closing || state.shutdown_requested {
                return ResultFrame::failure(id, DAEMON_SHUTTING_DOWN);
            }
            if !state.ready {
                return ResultFrame::failure(id, DAEMON_INITIALIZING);
            }
        }
        let sessions = self.list();
        match self.files.handle(peer, request, sessions).await {
            Ok(value) => ResultFrame::success(id, value),
            Err(failure) => {
                ResultFrame::failure_with_message(id, failure.code.as_str(), failure.message)
            }
        }
    }

    async fn handle_request(
        self: &Arc<Self>,
        peer: &Arc<PeerHandle>,
        request: Request,
    ) -> Result<Value, String> {
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closing || state.shutdown_requested {
                return Err(DAEMON_SHUTTING_DOWN.to_owned());
            }
            if !state.ready {
                return Err(DAEMON_INITIALIZING.to_owned());
            }
        }

        match request {
            Request::Auth { .. } => Ok(Value::Null),
            Request::List => {
                let list = self.list();
                serde_json::to_value(list).map_err(|e| e.to_string())
            }
            Request::DesktopRegister { app_id, theme } => {
                peer.set_desktop(true);
                if let Some(id) = app_id.filter(|s| s.len() <= 64) {
                    peer.set_app_id(Some(id));
                }
                if let Some(theme) = theme {
                    self.services.set_terminal_theme(theme);
                }
                let desktops = self
                    .services
                    .peers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .filter(|p| p.is_desktop() && !p.is_closed())
                    .count() as u32;
                serde_json::to_value(DesktopRegistered {
                    desktops,
                    usage_stats_version: Some(tarmac_proto::USAGE_STATS_VERSION),
                    git_history_version: Some(tarmac_proto::GIT_HISTORY_VERSION),
                    terminal_theme_version: Some(tarmac_proto::TERMINAL_THEME_VERSION),
                })
                .map_err(|e| e.to_string())
            }
            Request::SetTheme { theme } => {
                self.services.set_terminal_theme(theme);
                Ok(Value::Null)
            }
            Request::DesktopExit { confirmed } => {
                if !peer.is_desktop() {
                    return Err("desktop is not registered".to_owned());
                }
                let other_desktops = self
                    .services
                    .peers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .any(|other| other.id != peer.id && other.is_desktop() && !other.is_closed());
                if other_desktops {
                    peer.set_desktop(false);
                    return serde_json::to_value(DesktopExitResult::Detached)
                        .map_err(|e| e.to_string());
                }
                let has_live = !self
                    .in_flight_creates
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty()
                    || self
                        .services
                        .sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .values()
                        .any(|s| s.is_alive());
                if confirmed != Some(true) && has_live {
                    return serde_json::to_value(DesktopExitResult::ConfirmationRequired)
                        .map_err(|e| e.to_string());
                }
                peer.set_desktop(false);
                {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.shutdown_requested = true;
                }
                let daemon = Arc::clone(self);
                tokio::spawn(async move {
                    daemon.stop().await;
                });
                serde_json::to_value(DesktopExitResult::Shutdown).map_err(|e| e.to_string())
            }
            Request::Create { options } => {
                let info = self.create_session(options).await?;
                serde_json::to_value(info).map_err(|e| e.to_string())
            }
            Request::Attach {
                session_id,
                instance_id,
                if_free,
            } => {
                let session = self.session_of(&session_id, &instance_id)?;
                let info = session.attach(peer, if_free == Some(true))?;
                serde_json::to_value(info).map_err(|e| e.to_string())
            }
            Request::Detach {
                session_id,
                instance_id,
            } => {
                let session = self.session_of(&session_id, &instance_id)?;
                session.detach(peer.id);
                Ok(Value::Null)
            }
            Request::Ack {
                session_id,
                instance_id,
                seq,
            } => {
                let session = self.session_of(&session_id, &instance_id)?;
                session.ack(peer.id, seq)?;
                Ok(Value::Null)
            }
            Request::Input {
                session_id,
                instance_id,
                data,
                binary,
            } => {
                let session = self.session_of(&session_id, &instance_id)?;
                session.input(peer.id, &data, binary)?;
                Ok(Value::Null)
            }
            Request::Resize {
                session_id,
                instance_id,
                cols,
                rows,
            } => {
                let session = self.session_of(&session_id, &instance_id)?;
                session.resize(peer.id, cols, rows)?;
                Ok(Value::Null)
            }
            Request::Close {
                session_id,
                instance_id,
            } => {
                let session = self.session_of(&session_id, &instance_id)?;
                if session.is_alive() {
                    session.close_by_request();
                } else {
                    session.dismiss_restore();
                }
                Ok(Value::Null)
            }
            Request::Read {
                session_id,
                instance_id,
                seq,
            } => {
                let session = self.session_of(&session_id, &instance_id)?;
                session.mark_read(seq).await?;
                Ok(Value::Null)
            }
            Request::Hook { event } => {
                let session = self.session_of(&event.session_id, &event.instance_id)?;
                let duplicate = session.receive_hook(event).await?;
                Ok(json!({ "duplicate": duplicate }))
            }
            Request::Shutdown => {
                {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.shutdown_requested = true;
                }
                let daemon = Arc::clone(self);
                tokio::spawn(async move {
                    daemon.stop().await;
                });
                Ok(Value::Null)
            }
            Request::Workspace { paths } => {
                let facts = tokio::task::spawn_blocking(move || inspect_directories(&paths))
                    .await
                    .map_err(|e| e.to_string())??;
                serde_json::to_value(facts).map_err(|e| e.to_string())
            }
            Request::System => {
                let sample = tokio::task::spawn_blocking(sample_system)
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
                let proto_sample = tarmac_proto::SystemSample {
                    at: sample.at,
                    utc_offset: Some(sample.utc_offset),
                    cores: sample.cores,
                    cpu_idle: sample.cpu_idle,
                    cpu_total: sample.cpu_total,
                    mem_total: sample.mem_total,
                    mem_available: sample.mem_available,
                    net: sample
                        .net
                        .map(|n| tarmac_proto::NetCounters { rx: n.rx, tx: n.tx }),
                };
                serde_json::to_value(proto_sample).map_err(|e| e.to_string())
            }
            Request::UsageProjects { after } => {
                let stats = self.usage_stats.clone();
                let page = tokio::task::spawn_blocking(move || stats.projects(after.as_deref()))
                    .await
                    .map_err(|_| "USAGE_STORE_UNAVAILABLE")?
                    .map_err(|_| "USAGE_STORE_UNAVAILABLE")?;
                let value = serde_json::to_value(page).map_err(|e| e.to_string())?;
                bounded_usage_result(value)
            }
            Request::UsageSummary { request } => {
                let stats = self.usage_stats.clone();
                let result = tokio::task::spawn_blocking(move || {
                    stats.summary(
                        &request.boundaries_utc_ms,
                        request.project_path,
                        request.provider,
                    )
                })
                .await
                .map_err(|_| "USAGE_STORE_UNAVAILABLE")?
                .map_err(|error| {
                    if error == "USAGE_BAD_REQUEST" {
                        error
                    } else {
                        "USAGE_STORE_UNAVAILABLE".to_owned()
                    }
                })?;
                let value = serde_json::to_value(result).map_err(|e| e.to_string())?;
                bounded_usage_result(value)
            }
            Request::UsageDay { request } => {
                let stats = self.usage_stats.clone();
                let result = tokio::task::spawn_blocking(move || stats.day(request))
                    .await
                    .map_err(|_| tarmac_proto::USAGE_STORE_UNAVAILABLE)?
                    .map_err(|error| {
                        if error == tarmac_proto::USAGE_BAD_REQUEST {
                            error
                        } else {
                            tarmac_proto::USAGE_STORE_UNAVAILABLE.to_owned()
                        }
                    })?;
                let value = serde_json::to_value(result).map_err(|e| e.to_string())?;
                bounded_usage_result(value)
            }
            Request::Upload {
                session_id,
                instance_id,
                upload_id,
                kind,
                part,
                parts,
                data,
            } => {
                let session = self.session_of(&session_id, &instance_id)?;
                if !session.is_alive() {
                    return Err("process has exited".to_owned());
                }
                let saved = self
                    .services
                    .uploads
                    .write(&session.session_id, &upload_id, kind, part, parts, &data)
                    .await?;
                serde_json::to_value(saved).map_err(|e| e.to_string())
            }
            // Routed to `handle_file_request` before this point.
            Request::FsProject { .. }
            | Request::FsList { .. }
            | Request::FsStat { .. }
            | Request::FsRead { .. }
            | Request::FsWrite { .. }
            | Request::FsCreate { .. }
            | Request::FsRename { .. }
            | Request::FsDelete { .. }
            | Request::FsWatch { .. }
            | Request::GitStatus { .. }
            | Request::GitDiff { .. }
            | Request::GitLog { .. }
            | Request::GitShow { .. }
            | Request::FsSearch { .. }
            | Request::FsSearchCancel { .. }
            | Request::FsIndex { .. } => Err("file request reached the session handler".to_owned()),
            Request::RemoteList => {
                let sessions: Vec<Arc<SessionContext>> = {
                    self.services
                        .sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .values()
                        .cloned()
                        .collect()
                };
                let mut out = Vec::with_capacity(sessions.len());
                for session in sessions {
                    out.push(session.remote_summary().await);
                }
                serde_json::to_value(out).map_err(|e| e.to_string())
            }
            Request::RemoteScreen {
                session_id,
                instance_id,
                lines,
                join,
            } => {
                if !(1..=REMOTE_SCREEN_LINES).contains(&lines) {
                    return Err(INVALID_REMOTE_REQUEST.to_owned());
                }
                let session = self.session_of(&session_id, &instance_id)?;
                let screen = session.remote_screen(lines, join).await?;
                serde_json::to_value(screen).map_err(|e| e.to_string())
            }
            Request::RemoteText {
                session_id,
                instance_id,
                expect_pid,
                text,
            } => {
                if expect_pid <= 1 || text.is_empty() || text.len() > REMOTE_TEXT_BYTES {
                    return Err(INVALID_REMOTE_REQUEST.to_owned());
                }
                let session = self.session_of(&session_id, &instance_id)?;
                session.remote_text(expect_pid, text).await?;
                Ok(Value::Null)
            }
            Request::RemoteKey {
                session_id,
                instance_id,
                expect_pid,
                keys,
            } => {
                if expect_pid <= 1 || keys.is_empty() || keys.len() > 64 {
                    return Err(INVALID_REMOTE_REQUEST.to_owned());
                }
                let session = self.session_of(&session_id, &instance_id)?;
                session.remote_key(expect_pid, keys).await?;
                Ok(Value::Null)
            }
            Request::RemoteClose {
                session_id,
                instance_id,
                expect_pid,
            } => {
                if expect_pid <= 1 {
                    return Err(INVALID_REMOTE_REQUEST.to_owned());
                }
                let session = self.session_of(&session_id, &instance_id)?;
                session.remote_close(expect_pid).await?;
                Ok(Value::Null)
            }
            Request::RemoteCreate {
                cwd,
                command,
                args,
                origin,
            } => {
                if !Path::new(&cwd).is_absolute()
                    || command.is_empty()
                    || origin.as_deref().is_some_and(|o| !valid_origin(o))
                {
                    return Err(INVALID_REMOTE_REQUEST.to_owned());
                }
                let cwd_ok = tokio::task::spawn_blocking({
                    let cwd = cwd.clone();
                    move || fs::metadata(&cwd).is_ok_and(|m| m.is_dir())
                })
                .await
                .unwrap_or(false);
                if !cwd_ok {
                    return Err(INVALID_REMOTE_REQUEST.to_owned());
                }
                let options = CreateOptions {
                    command,
                    args,
                    cwd,
                    cols: 120,
                    rows: 40,
                    env: None,
                    provider: None,
                    origin,
                };
                let info = self.create_session(options).await.map_err(|err| {
                    if err == "invalid create options" {
                        INVALID_REMOTE_REQUEST.to_owned()
                    } else {
                        err
                    }
                })?;
                serde_json::to_value(tarmac_proto::RemoteCreated {
                    session_id: info.session_id,
                    instance_id: info.instance_id,
                    pid: info.pid,
                })
                .map_err(|e| e.to_string())
            }
        }
    }

    async fn create_session(
        self: &Arc<Self>,
        options: CreateOptions,
    ) -> Result<SessionInfo, String> {
        let create_id = self.next_create_id.fetch_add(1, Ordering::Relaxed);
        {
            self.in_flight_creates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(create_id);
        }
        let result = SessionContext::spawn(&self.services, options).await;
        let outcome = match result {
            Ok(ctx) => {
                let closing = {
                    let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.closing || state.shutdown_requested
                };
                if closing {
                    ctx.close();
                    ctx.force_kill_after(Duration::from_millis(1500)).await;
                    ctx.teardown().await;
                    Err(DAEMON_SHUTTING_DOWN.to_owned())
                } else {
                    {
                        self.services
                            .sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(ctx.session_id.clone(), Arc::clone(&ctx));
                    }
                    let _ = self.persist().await;
                    let view = ctx.view();
                    self.services.broadcast(view.clone());
                    Ok(view)
                }
            }
            Err(e) => Err(e),
        };
        {
            let mut set = self
                .in_flight_creates
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            set.remove(&create_id);
            if set.is_empty() {
                self.creates_drained.notify_waiters();
            }
        }
        outcome
    }
}

fn bounded_usage_result(value: Value) -> Result<Value, String> {
    if serde_json::to_vec(&value).is_ok_and(|bytes| bytes.len() <= 1024 * 1024) {
        Ok(value)
    } else {
        Err(tarmac_proto::USAGE_BAD_REQUEST.to_owned())
    }
}

#[cfg(test)]
mod usage_response_tests {
    use super::bounded_usage_result;
    use serde_json::json;

    #[test]
    fn usage_responses_enforce_the_one_mib_encoded_limit() {
        assert!(bounded_usage_result(json!({"items": ["ok"]})).is_ok());
        let oversized = json!({"items": ["x".repeat(1024 * 1024)]});
        assert_eq!(
            bounded_usage_result(oversized),
            Err(tarmac_proto::USAGE_BAD_REQUEST.to_owned())
        );
    }
}
