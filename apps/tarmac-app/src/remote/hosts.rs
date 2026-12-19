//! Remote host connection manager: per-host async tunnels, exponential backoff reconnection,
//! checklist probing (`check_host`), one-time first-connect & single-file push actions
//! (`docs/app-remote-spec.md` & `apps/desktop/src/hosts.ts`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tarmac_proto::{
    AsyncClient, ClientError, CreateOptions, DirectoryFacts, Platform, Request, SESSION_BUSY,
    ServerEvent, SessionInfo, SystemSample, result_as,
};
use tokio::sync::mpsc;

use super::bridge::{BridgeShell, ConnectOptions, FailureKind, connect_remote, until_ready};
use super::config::{HostConfig, HostDraft, SshFiles, remote_event, remote_id, remote_session};
use super::first_connect::{
    HostKeyInfo, ProbeResult, deploy_key, probe_host, resolved_known_name, revoke_key, trust_host,
};
use super::push::{PushPlan, prepare_push_plan, push_remote_binary, resolve_linux_tarmac_bin};
use super::upload::upload_image_with;
use crate::daemon::FILE_REQUEST_TIMEOUT;
use crate::files::client::{FileError, FileResult};

const BACKOFF_MS: [u64; 6] = [1_000, 2_000, 4_000, 8_000, 16_000, 30_000];
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostState {
    Connecting,
    Connected,
    Waiting,
    VersionMismatch,
    LegacyDaemon,
    MissingBinary,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostView {
    pub config: HostConfig,
    pub state: HostState,
    pub error: Option<String>,
    pub retry_at_ms: Option<i64>,
    pub remote_version: Option<String>,
    pub shell_command: Option<String>,
    pub shell_args: Vec<String>,
    pub remote_home: Option<String>,
    pub usage_stats_version: Option<u32>,
    pub git_history_version: Option<u32>,
    pub terminal_theme_version: Option<u32>,
}

impl HostView {
    pub fn from_config(config: HostConfig) -> Self {
        Self {
            config,
            state: HostState::Stopped,
            error: None,
            retry_at_ms: None,
            remote_version: None,
            shell_command: None,
            shell_args: Vec::new(),
            remote_home: None,
            usage_stats_version: None,
            git_history_version: None,
            terminal_theme_version: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckStep {
    pub label: String,
    pub ok: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub ok: bool,
    pub steps: Vec<CheckStep>,
    pub first_connect: bool,
    pub can_push: bool,
    pub remote_version: Option<String>,
}

pub async fn check_host(draft: &HostDraft, options: &ConnectOptions) -> CheckResult {
    let login = CheckStep {
        label: "SSH 登录".to_owned(),
        ok: true,
        detail: Some("使用本机 ssh 的密钥或 ssh-agent".to_owned()),
    };
    let mut conn = match connect_remote(draft, options).await {
        Ok(c) => c,
        Err(err) => {
            return match err.kind {
                FailureKind::Unreachable => CheckResult {
                    ok: false,
                    steps: vec![CheckStep {
                        label: "SSH 连接".to_owned(),
                        ok: false,
                        detail: Some(err.message),
                    }],
                    first_connect: false,
                    can_push: false,
                    remote_version: None,
                },
                FailureKind::HostKey => CheckResult {
                    ok: false,
                    steps: vec![CheckStep {
                        label: "主机指纹".to_owned(),
                        ok: false,
                        detail: Some(err.message),
                    }],
                    first_connect: true,
                    can_push: false,
                    remote_version: None,
                },
                FailureKind::Auth => CheckResult {
                    ok: false,
                    steps: vec![CheckStep {
                        label: "SSH 登录".to_owned(),
                        ok: false,
                        detail: Some(err.message),
                    }],
                    first_connect: true,
                    can_push: false,
                    remote_version: None,
                },
                FailureKind::Missing => CheckResult {
                    ok: false,
                    steps: vec![
                        login,
                        CheckStep {
                            label: "找到 Tarmac".to_owned(),
                            ok: false,
                            detail: Some(err.message),
                        },
                    ],
                    first_connect: false,
                    can_push: true,
                    remote_version: None,
                },
                FailureKind::Version => CheckResult {
                    ok: false,
                    steps: vec![
                        login,
                        CheckStep {
                            label: format!(
                                "找到 Tarmac {}",
                                err.remote_version.as_deref().unwrap_or("")
                            )
                            .trim()
                            .to_owned(),
                            ok: true,
                            detail: None,
                        },
                        CheckStep {
                            label: "版本与本机一致".to_owned(),
                            ok: false,
                            detail: Some(err.message),
                        },
                    ],
                    first_connect: false,
                    can_push: true,
                    remote_version: err.remote_version,
                },
                FailureKind::LegacyDaemon => CheckResult {
                    ok: false,
                    steps: vec![
                        login,
                        CheckStep {
                            label: "协议版本".to_owned(),
                            ok: false,
                            detail: Some(err.message),
                        },
                    ],
                    first_connect: false,
                    can_push: false,
                    remote_version: err.remote_version,
                },
                FailureKind::Bridge => CheckResult {
                    ok: false,
                    steps: vec![
                        login,
                        CheckStep {
                            label: "daemon 可用".to_owned(),
                            ok: false,
                            detail: Some(err.message),
                        },
                    ],
                    first_connect: false,
                    can_push: false,
                    remote_version: None,
                },
            };
        }
    };

    let header = conn.header.clone();
    let ready = until_ready(&conn.client).await;
    conn.close().await;

    match ready {
        Ok(_) => CheckResult {
            ok: true,
            steps: vec![
                login,
                CheckStep {
                    label: format!("找到 Tarmac {}", header.version),
                    ok: true,
                    detail: Some(header.hostname),
                },
                CheckStep {
                    label: "版本与本机一致".to_owned(),
                    ok: true,
                    detail: None,
                },
                CheckStep {
                    label: if header.daemon == "started" {
                        "daemon 已启动".to_owned()
                    } else {
                        "daemon 运行中".to_owned()
                    },
                    ok: true,
                    detail: (header.daemon == "started")
                        .then(|| "原先没有运行，已在这台主机上启动".to_owned()),
                },
            ],
            first_connect: false,
            can_push: false,
            remote_version: None,
        },
        Err(err) => CheckResult {
            ok: false,
            steps: vec![
                login,
                CheckStep {
                    label: if err.kind == FailureKind::LegacyDaemon {
                        "旧版协议".to_owned()
                    } else {
                        "daemon 可用".to_owned()
                    },
                    ok: false,
                    detail: Some(err.message),
                },
            ],
            first_connect: false,
            can_push: false,
            remote_version: err.remote_version,
        },
    }
}

#[derive(Debug, Clone)]
pub enum RemoteCommand {
    SyncHosts(Vec<HostConfig>),
    ReconnectHost(String),
    DisconnectHost(String),
    CreateSession {
        host_id: String,
        cwd: String,
    },
    CreateWith {
        host_id: String,
        options: CreateOptions,
    },
    CloseSession {
        host_id: String,
        session_id: String,
        instance_id: String,
    },
    Attach {
        host_id: String,
        session_id: String,
        instance_id: String,
        if_free: bool,
    },
    Ack {
        host_id: String,
        session_id: String,
        instance_id: String,
        seq: u64,
    },
    Input {
        host_id: String,
        session_id: String,
        instance_id: String,
        data: String,
        binary: bool,
    },
    Resize {
        host_id: String,
        session_id: String,
        instance_id: String,
        cols: u16,
        rows: u16,
    },
    Read {
        host_id: String,
        session_id: String,
        instance_id: String,
        seq: u64,
    },
    Workspace {
        host_id: String,
        paths: Vec<String>,
    },
    System {
        host_id: String,
    },
    UsageRequest {
        host_id: String,
        ticket: u64,
        request: Request,
    },
    /// A project file request (spec section 14); answered with `RemoteUpdate::FileResult`.
    File {
        host_id: String,
        ticket: u64,
        request: Request,
    },
    /// A read-only Git history request (`git-log` / `git-show`); guarded by `gitHistoryVersion`.
    GitHistory {
        host_id: String,
        ticket: u64,
        request: Request,
    },
    UploadImage {
        host_id: String,
        session_id: String,
        instance_id: String,
        bytes: Vec<u8>,
    },
    CheckDraft {
        draft: HostDraft,
    },
    ProbeHostKey {
        draft: HostDraft,
    },
    TrustAndDeploy {
        draft: HostDraft,
        known_name: String,
        key: HostKeyInfo,
        password: String,
    },
    PreparePush {
        host_id: String,
    },
    ExecutePush {
        host_id: String,
        draft: HostDraft,
        plan: PushPlan,
        cancel: Arc<AtomicBool>,
    },
    RevokeKey {
        draft: HostDraft,
    },
    SetTheme(tarmac_proto::TerminalTheme),
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum RemoteUpdate {
    HostChanged(HostView),
    HostRemoved(String),
    SessionList {
        host_id: String,
        sessions: Vec<SessionInfo>,
    },
    SessionCreated(Box<SessionInfo>),
    ServerEvent {
        host_id: String,
        event: ServerEvent,
    },
    WorkspaceFacts {
        host_id: String,
        facts: Vec<DirectoryFacts>,
    },
    SystemSample {
        host_id: String,
        sample: SystemSample,
    },
    UsageResult {
        host_id: String,
        ticket: u64,
        result: Result<Value, ClientError>,
    },
    FileResult {
        ticket: u64,
        result: FileResult,
    },
    GitHistoryResult {
        ticket: u64,
        result: FileResult,
    },
    AttachBusy {
        session_id: String,
        instance_id: String,
    },
    AttachFailed {
        session_id: String,
        instance_id: String,
        error: String,
    },
    UploadCompleted {
        session_id: String,
        instance_id: String,
        result: Result<String, String>,
    },
    CheckFinished(CheckResult),
    ProbeFinished(Result<(ProbeResult, String), String>),
    DeployFinished(Result<(), String>),
    PushPrepared {
        host_id: String,
        result: Result<PushPlan, String>,
    },
    PushFinished {
        host_id: String,
        result: Result<(), String>,
    },
    RevokeFinished(Result<(), String>),
    RequestError(String),
}

enum HostWorkerMsg {
    Reconnect,
    Disconnect(Option<String>),
    UpdateConfig(HostConfig),
    SetTheme(tarmac_proto::TerminalTheme),
    Stop,
    Rpc(HostRpc),
}

enum HostRpc {
    CreateSession {
        cwd: String,
    },
    CreateWith {
        options: CreateOptions,
    },
    CloseSession {
        session_id: String,
        instance_id: String,
    },
    Attach {
        session_id: String,
        instance_id: String,
        if_free: bool,
    },
    Ack {
        session_id: String,
        instance_id: String,
        seq: u64,
    },
    Input {
        session_id: String,
        instance_id: String,
        data: String,
        binary: bool,
    },
    Resize {
        session_id: String,
        instance_id: String,
        cols: u16,
        rows: u16,
    },
    Read {
        session_id: String,
        instance_id: String,
        seq: u64,
    },
    Workspace {
        paths: Vec<String>,
    },
    File {
        ticket: u64,
        request: Request,
    },
    GitHistory {
        ticket: u64,
        request: Request,
    },
    System,
    UsageRequest {
        ticket: u64,
        request: Request,
    },
    UploadImage {
        session_id: String,
        instance_id: String,
        bytes: Vec<u8>,
    },
}

#[derive(Clone)]
pub struct RemoteHostManager {
    cmd_tx: mpsc::UnboundedSender<RemoteCommand>,
}

impl RemoteHostManager {
    pub fn start(
        app_id: String,
        initial_hosts: Vec<HostConfig>,
        options: ConnectOptions,
    ) -> (Self, mpsc::UnboundedReceiver<RemoteUpdate>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (upd_tx, upd_rx) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("tarmac-remote-hosts".to_owned())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("create remote manager runtime");
                rt.block_on(run_manager(app_id, initial_hosts, options, cmd_rx, upd_tx));
            })
            .expect("spawn remote host manager");
        (Self { cmd_tx }, upd_rx)
    }

    pub fn send(&self, cmd: RemoteCommand) {
        let _ = self.cmd_tx.send(cmd);
    }
}

async fn run_manager(
    app_id: String,
    initial_hosts: Vec<HostConfig>,
    options: ConnectOptions,
    mut cmd_rx: mpsc::UnboundedReceiver<RemoteCommand>,
    upd_tx: mpsc::UnboundedSender<RemoteUpdate>,
) {
    let mut workers: HashMap<String, (HostConfig, mpsc::UnboundedSender<HostWorkerMsg>)> =
        HashMap::new();
    let mut current_theme = tarmac_proto::TerminalTheme::Dark;

    for cfg in initial_hosts {
        let tx = spawn_host_worker(
            cfg.clone(),
            app_id.clone(),
            current_theme,
            options.clone(),
            upd_tx.clone(),
        );
        workers.insert(cfg.id.clone(), (cfg, tx));
    }

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            RemoteCommand::Shutdown => {
                for (_, (_, tx)) in workers.drain() {
                    let _ = tx.send(HostWorkerMsg::Stop);
                }
                break;
            }
            RemoteCommand::SetTheme(theme) => {
                current_theme = theme;
                for (_, tx) in workers.values() {
                    let _ = tx.send(HostWorkerMsg::SetTheme(theme));
                }
            }
            RemoteCommand::SyncHosts(next) => {
                let next_ids: std::collections::HashSet<String> =
                    next.iter().map(|c| c.id.clone()).collect();
                let removed: Vec<String> = workers
                    .keys()
                    .filter(|id| !next_ids.contains(*id))
                    .cloned()
                    .collect();
                for id in removed {
                    if let Some((_, tx)) = workers.remove(&id) {
                        let _ = tx.send(HostWorkerMsg::Stop);
                    }
                    let _ = upd_tx.send(RemoteUpdate::HostRemoved(id));
                }
                for cfg in next {
                    match workers.get_mut(&cfg.id) {
                        Some((existing, tx)) if existing != &cfg => {
                            *existing = cfg.clone();
                            let _ = tx.send(HostWorkerMsg::UpdateConfig(cfg));
                        }
                        Some(_) => {}
                        None => {
                            let tx = spawn_host_worker(
                                cfg.clone(),
                                app_id.clone(),
                                current_theme,
                                options.clone(),
                                upd_tx.clone(),
                            );
                            workers.insert(cfg.id.clone(), (cfg, tx));
                        }
                    }
                }
            }
            RemoteCommand::ReconnectHost(host_id) => {
                if let Some((_, tx)) = workers.get(&host_id) {
                    let _ = tx.send(HostWorkerMsg::Reconnect);
                }
            }
            RemoteCommand::DisconnectHost(host_id) => {
                if let Some((_, tx)) = workers.get(&host_id) {
                    let _ = tx.send(HostWorkerMsg::Disconnect(Some("已手动断开".to_owned())));
                }
            }
            RemoteCommand::CreateSession { host_id, cwd } => {
                forward_rpc(&workers, &host_id, HostRpc::CreateSession { cwd });
            }
            RemoteCommand::CreateWith { host_id, options } => {
                forward_rpc(&workers, &host_id, HostRpc::CreateWith { options });
            }
            RemoteCommand::CloseSession {
                host_id,
                session_id,
                instance_id,
            } => {
                forward_rpc(
                    &workers,
                    &host_id,
                    HostRpc::CloseSession {
                        session_id,
                        instance_id,
                    },
                );
            }
            RemoteCommand::Attach {
                host_id,
                session_id,
                instance_id,
                if_free,
            } => {
                forward_rpc(
                    &workers,
                    &host_id,
                    HostRpc::Attach {
                        session_id,
                        instance_id,
                        if_free,
                    },
                );
            }
            RemoteCommand::Ack {
                host_id,
                session_id,
                instance_id,
                seq,
            } => {
                forward_rpc(
                    &workers,
                    &host_id,
                    HostRpc::Ack {
                        session_id,
                        instance_id,
                        seq,
                    },
                );
            }
            RemoteCommand::Input {
                host_id,
                session_id,
                instance_id,
                data,
                binary,
            } => {
                forward_rpc(
                    &workers,
                    &host_id,
                    HostRpc::Input {
                        session_id,
                        instance_id,
                        data,
                        binary,
                    },
                );
            }
            RemoteCommand::Resize {
                host_id,
                session_id,
                instance_id,
                cols,
                rows,
            } => {
                forward_rpc(
                    &workers,
                    &host_id,
                    HostRpc::Resize {
                        session_id,
                        instance_id,
                        cols,
                        rows,
                    },
                );
            }
            RemoteCommand::Read {
                host_id,
                session_id,
                instance_id,
                seq,
            } => {
                forward_rpc(
                    &workers,
                    &host_id,
                    HostRpc::Read {
                        session_id,
                        instance_id,
                        seq,
                    },
                );
            }
            RemoteCommand::Workspace { host_id, paths } => {
                forward_rpc(&workers, &host_id, HostRpc::Workspace { paths });
            }
            RemoteCommand::System { host_id } => {
                forward_rpc(&workers, &host_id, HostRpc::System);
            }
            RemoteCommand::UsageRequest {
                host_id,
                ticket,
                request,
            } => {
                if workers.contains_key(&host_id) {
                    forward_rpc(
                        &workers,
                        &host_id,
                        HostRpc::UsageRequest { ticket, request },
                    );
                } else {
                    let _ = upd_tx.send(RemoteUpdate::UsageResult {
                        host_id,
                        ticket,
                        result: Err(ClientError::Disconnected),
                    });
                }
            }
            RemoteCommand::File {
                host_id,
                ticket,
                request,
            } => {
                if workers.contains_key(&host_id) {
                    forward_rpc(&workers, &host_id, HostRpc::File { ticket, request });
                } else {
                    let _ = upd_tx.send(RemoteUpdate::FileResult {
                        ticket,
                        result: Err(FileError::disconnected()),
                    });
                }
            }
            RemoteCommand::GitHistory {
                host_id,
                ticket,
                request,
            } => {
                if workers.contains_key(&host_id) {
                    forward_rpc(&workers, &host_id, HostRpc::GitHistory { ticket, request });
                } else {
                    let _ = upd_tx.send(RemoteUpdate::GitHistoryResult {
                        ticket,
                        result: Err(FileError::disconnected()),
                    });
                }
            }
            RemoteCommand::UploadImage {
                host_id,
                session_id,
                instance_id,
                bytes,
            } => {
                forward_rpc(
                    &workers,
                    &host_id,
                    HostRpc::UploadImage {
                        session_id,
                        instance_id,
                        bytes,
                    },
                );
            }
            RemoteCommand::CheckDraft { draft } => {
                let opts = options.clone();
                let tx = upd_tx.clone();
                tokio::spawn(async move {
                    let res = check_host(&draft, &opts).await;
                    let _ = tx.send(RemoteUpdate::CheckFinished(res));
                });
            }
            RemoteCommand::ProbeHostKey { draft } => {
                let files = options.files.clone().unwrap_or_else(SshFiles::default_user);
                let ssh_bin = options.ssh.clone();
                let tx = upd_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        let known = resolved_known_name(&draft, Some(&ssh_bin), None).await?;
                        let probe = probe_host(&draft, &files, Some(&ssh_bin), None).await?;
                        Ok::<_, String>((probe, known))
                    }
                    .await;
                    let _ = tx.send(RemoteUpdate::ProbeFinished(res));
                });
            }
            RemoteCommand::TrustAndDeploy {
                draft,
                known_name,
                key,
                password,
            } => {
                let files = options.files.clone().unwrap_or_else(SshFiles::default_user);
                let ssh_bin = options.ssh.clone();
                let tx = upd_tx.clone();
                tokio::spawn(async move {
                    let res = async {
                        trust_host(&known_name, &key, &files)?;
                        deploy_key(&draft, &password, &files, Some(&ssh_bin), None).await?;
                        Ok::<(), String>(())
                    }
                    .await;
                    let _ = tx.send(RemoteUpdate::DeployFinished(res));
                });
            }
            RemoteCommand::PreparePush { host_id } => {
                let version = options.version.clone();
                let tx = upd_tx.clone();
                let current_exe = std::env::current_exe().ok();
                let res = match resolve_linux_tarmac_bin(None, current_exe.as_deref(), Platform::current())
                {
                    Some(bin) => prepare_push_plan(&version, &bin).map_err(|e| e.to_string()),
                    None => Err(
                        "当前安装包未附带 linux-x64 tarmac 二进制（可用 TARMAC_REMOTE_LINUX_BIN 指定）"
                            .to_owned(),
                    ),
                };
                let _ = tx.send(RemoteUpdate::PushPrepared {
                    host_id,
                    result: res,
                });
            }
            RemoteCommand::ExecutePush {
                host_id,
                draft,
                plan,
                cancel,
            } => {
                let files = options.files.clone();
                let ssh_bin = options.ssh.clone();
                let tx = upd_tx.clone();
                tokio::spawn(async move {
                    let res =
                        push_remote_binary(&draft, &plan, &ssh_bin, files.as_ref(), Some(cancel))
                            .await
                            .map_err(|e| e.to_string());
                    let _ = tx.send(RemoteUpdate::PushFinished {
                        host_id,
                        result: res,
                    });
                });
            }
            RemoteCommand::RevokeKey { draft } => {
                let files = options.files.clone().unwrap_or_else(SshFiles::default_user);
                let ssh_bin = options.ssh.clone();
                let tx = upd_tx.clone();
                tokio::spawn(async move {
                    let res = revoke_key(&draft, &ssh_bin, &files).await;
                    let _ = tx.send(RemoteUpdate::RevokeFinished(res));
                });
            }
        }
    }
}

fn forward_rpc(
    workers: &HashMap<String, (HostConfig, mpsc::UnboundedSender<HostWorkerMsg>)>,
    host_id: &str,
    rpc: HostRpc,
) {
    if let Some((_, tx)) = workers.get(host_id) {
        let _ = tx.send(HostWorkerMsg::Rpc(rpc));
    }
}

fn spawn_host_worker(
    config: HostConfig,
    app_id: String,
    initial_theme: tarmac_proto::TerminalTheme,
    options: ConnectOptions,
    upd_tx: mpsc::UnboundedSender<RemoteUpdate>,
) -> mpsc::UnboundedSender<HostWorkerMsg> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(run_host_worker(
        config,
        app_id,
        initial_theme,
        options,
        rx,
        upd_tx,
    ));
    tx
}

async fn run_host_worker(
    mut config: HostConfig,
    app_id: String,
    mut current_theme: tarmac_proto::TerminalTheme,
    options: ConnectOptions,
    mut rx: mpsc::UnboundedReceiver<HostWorkerMsg>,
    upd_tx: mpsc::UnboundedSender<RemoteUpdate>,
) {
    let mut attempt: usize = 0;
    let mut manual_stop = false;
    let mut retry_error = None;
    let host_id = config.id.clone();

    loop {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                HostWorkerMsg::SetTheme(theme) => current_theme = theme,
                HostWorkerMsg::Stop => return,
                HostWorkerMsg::Disconnect(_) => manual_stop = true,
                HostWorkerMsg::UpdateConfig(cfg) => config = cfg,
                HostWorkerMsg::Reconnect | HostWorkerMsg::Rpc(_) => {}
            }
        }
        if manual_stop {
            retry_error = None;
            let mut stopped = HostView::from_config(config.clone());
            stopped.state = HostState::Stopped;
            let _ = upd_tx.send(RemoteUpdate::HostChanged(stopped));
            match wait_while_idle(&host_id, &mut rx, &mut config, &mut current_theme, &upd_tx).await
            {
                IdleAction::Reconnect => {
                    manual_stop = false;
                    attempt = 0;
                }
                IdleAction::Stop => break,
            }
        }

        let mut view = HostView::from_config(config.clone());
        view.state = HostState::Connecting;
        view.error = retry_error.take();
        let _ = upd_tx.send(RemoteUpdate::HostChanged(view.clone()));

        let draft = HostDraft::from_config(&config);
        let mut conn = match connect_remote(&draft, &options).await {
            Ok(c) => c,
            Err(err) => match err.kind {
                FailureKind::Version => {
                    view.state = HostState::VersionMismatch;
                    view.error = Some(err.message);
                    view.remote_version = err.remote_version;
                    let _ = upd_tx.send(RemoteUpdate::HostChanged(view));
                    match wait_while_idle(
                        &host_id,
                        &mut rx,
                        &mut config,
                        &mut current_theme,
                        &upd_tx,
                    )
                    .await
                    {
                        IdleAction::Reconnect => {
                            attempt = 0;
                            continue;
                        }
                        IdleAction::Stop => break,
                    }
                }
                FailureKind::LegacyDaemon => {
                    view.state = HostState::LegacyDaemon;
                    view.error = Some(err.message);
                    view.remote_version = err.remote_version;
                    let _ = upd_tx.send(RemoteUpdate::HostChanged(view));
                    match wait_while_idle(
                        &host_id,
                        &mut rx,
                        &mut config,
                        &mut current_theme,
                        &upd_tx,
                    )
                    .await
                    {
                        IdleAction::Reconnect => {
                            attempt = 0;
                            continue;
                        }
                        IdleAction::Stop => break,
                    }
                }
                FailureKind::Missing => {
                    view.state = HostState::MissingBinary;
                    view.error = Some(err.message);
                    let _ = upd_tx.send(RemoteUpdate::HostChanged(view));
                    match wait_while_idle(
                        &host_id,
                        &mut rx,
                        &mut config,
                        &mut current_theme,
                        &upd_tx,
                    )
                    .await
                    {
                        IdleAction::Reconnect => {
                            attempt = 0;
                            continue;
                        }
                        IdleAction::Stop => break,
                    }
                }
                _ => {
                    let delay_ms = BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)];
                    attempt += 1;
                    view.state = HostState::Waiting;
                    view.error = Some(err.message);
                    retry_error.clone_from(&view.error);
                    view.retry_at_ms = Some(now_ms() + delay_ms as i64);
                    let _ = upd_tx.send(RemoteUpdate::HostChanged(view));
                    match wait_backoff(
                        delay_ms,
                        &host_id,
                        &mut rx,
                        &mut config,
                        &mut current_theme,
                        &upd_tx,
                    )
                    .await
                    {
                        BackoffAction::RetryNow => attempt = 0,
                        BackoffAction::TimerElapsed => {}
                        BackoffAction::Disconnect(reason) => {
                            let mut v = HostView::from_config(config.clone());
                            v.state = HostState::Stopped;
                            v.error = reason;
                            let _ = upd_tx.send(RemoteUpdate::HostChanged(v));
                            match wait_while_idle(
                                &host_id,
                                &mut rx,
                                &mut config,
                                &mut current_theme,
                                &upd_tx,
                            )
                            .await
                            {
                                IdleAction::Reconnect => {
                                    attempt = 0;
                                    retry_error = None;
                                }
                                IdleAction::Stop => break,
                            }
                        }
                        BackoffAction::Stop => break,
                    }
                    continue;
                }
            },
        };

        let sessions = match until_ready(&conn.client).await {
            Ok(list) => list,
            Err(err) => {
                conn.close().await;
                if err.kind == FailureKind::LegacyDaemon {
                    view.state = HostState::LegacyDaemon;
                    view.error = Some(err.message);
                    let _ = upd_tx.send(RemoteUpdate::HostChanged(view));
                    match wait_while_idle(
                        &host_id,
                        &mut rx,
                        &mut config,
                        &mut current_theme,
                        &upd_tx,
                    )
                    .await
                    {
                        IdleAction::Reconnect => {
                            attempt = 0;
                            continue;
                        }
                        IdleAction::Stop => break,
                    }
                }
                let delay_ms = BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)];
                attempt += 1;
                view.state = HostState::Waiting;
                view.error = Some(err.message);
                retry_error.clone_from(&view.error);
                view.retry_at_ms = Some(now_ms() + delay_ms as i64);
                let _ = upd_tx.send(RemoteUpdate::HostChanged(view));
                match wait_backoff(
                    delay_ms,
                    &host_id,
                    &mut rx,
                    &mut config,
                    &mut current_theme,
                    &upd_tx,
                )
                .await
                {
                    BackoffAction::RetryNow => attempt = 0,
                    BackoffAction::TimerElapsed => {}
                    BackoffAction::Disconnect(_) => manual_stop = true,
                    BackoffAction::Stop => break,
                }
                continue;
            }
        };

        let registered_value = match conn
            .client
            .request(
                Request::DesktopRegister {
                    app_id: Some(app_id.clone()),
                    theme: Some(current_theme),
                },
                CALL_TIMEOUT,
            )
            .await
        {
            Ok(value) => value,
            Err(err) => {
                conn.close().await;
                let delay_ms = BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)];
                attempt += 1;
                view.state = HostState::Waiting;
                view.error = Some(err.to_string());
                retry_error.clone_from(&view.error);
                view.retry_at_ms = Some(now_ms() + delay_ms as i64);
                let _ = upd_tx.send(RemoteUpdate::HostChanged(view));
                match wait_backoff(
                    delay_ms,
                    &host_id,
                    &mut rx,
                    &mut config,
                    &mut current_theme,
                    &upd_tx,
                )
                .await
                {
                    BackoffAction::RetryNow => attempt = 0,
                    BackoffAction::TimerElapsed => {}
                    BackoffAction::Disconnect(_) => manual_stop = true,
                    BackoffAction::Stop => break,
                }
                continue;
            }
        };
        let registered = result_as::<tarmac_proto::DesktopRegistered>(registered_value).ok();
        let usage_stats_version = registered.as_ref().and_then(|r| r.usage_stats_version);
        let git_history_version = registered.as_ref().and_then(|r| r.git_history_version);
        let terminal_theme_version = registered.as_ref().and_then(|r| r.terminal_theme_version);

        attempt = 0;
        view.state = HostState::Connected;
        view.error = None;
        view.retry_at_ms = None;
        view.remote_version = Some(conn.header.version.clone());
        view.shell_command = Some(conn.header.shell.command.clone());
        view.shell_args = conn.header.shell.args.clone();
        view.remote_home = Some(conn.header.home.clone());
        view.usage_stats_version = usage_stats_version;
        view.git_history_version = git_history_version;
        view.terminal_theme_version = terminal_theme_version;
        let _ = upd_tx.send(RemoteUpdate::HostChanged(view.clone()));

        let prefixed: Vec<SessionInfo> = sessions
            .into_iter()
            .map(|s| remote_session(&config.id, s))
            .collect();
        let _ = upd_tx.send(RemoteUpdate::SessionList {
            host_id: config.id.clone(),
            sessions: prefixed,
        });

        let caps = HostCapabilities {
            usage: usage_stats_version == Some(tarmac_proto::USAGE_STATS_VERSION),
            git_history: git_history_version == Some(tarmac_proto::GIT_HISTORY_VERSION),
            terminal_theme: terminal_theme_version == Some(tarmac_proto::TERMINAL_THEME_VERSION),
        };
        let session_end = drive_connected_host(
            &config.id,
            caps,
            &mut current_theme,
            &conn.client,
            &conn.header.shell,
            &mut conn.events,
            &mut rx,
            &upd_tx,
        )
        .await;
        // Remote connections ALWAYS close SSH cleanly without sending `desktop-exit`.
        conn.close().await;

        match session_end {
            ConnectedEnd::Stop => break,
            ConnectedEnd::ManualDisconnect(reason) => {
                let mut v = HostView::from_config(config.clone());
                v.state = HostState::Stopped;
                v.error = reason;
                let _ = upd_tx.send(RemoteUpdate::HostChanged(v));
                match wait_while_idle(&host_id, &mut rx, &mut config, &mut current_theme, &upd_tx)
                    .await
                {
                    IdleAction::Reconnect => attempt = 0,
                    IdleAction::Stop => break,
                }
            }
            ConnectedEnd::ReconnectNow(new_cfg) => {
                if let Some(c) = new_cfg {
                    config = c;
                }
                attempt = 0;
            }
            ConnectedEnd::Dropped(reason) => {
                let delay_ms = BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)];
                attempt += 1;
                let mut v = HostView::from_config(config.clone());
                v.state = HostState::Waiting;
                v.error = Some(reason);
                retry_error.clone_from(&v.error);
                v.retry_at_ms = Some(now_ms() + delay_ms as i64);
                let _ = upd_tx.send(RemoteUpdate::HostChanged(v));
                match wait_backoff(
                    delay_ms,
                    &host_id,
                    &mut rx,
                    &mut config,
                    &mut current_theme,
                    &upd_tx,
                )
                .await
                {
                    BackoffAction::RetryNow => attempt = 0,
                    BackoffAction::TimerElapsed => {}
                    BackoffAction::Disconnect(_) => manual_stop = true,
                    BackoffAction::Stop => break,
                }
            }
        }
    }
}

enum ConnectedEnd {
    Stop,
    ManualDisconnect(Option<String>),
    ReconnectNow(Option<HostConfig>),
    Dropped(String),
}

/// Builds `CreateOptions` for a remote shell session from `BridgeHeader.shell`, falling back to `/bin/sh -l`.
fn remote_create_options(shell: &BridgeShell, cwd: String) -> CreateOptions {
    let (command, args) = if shell.command.trim().is_empty() {
        ("/bin/sh".to_owned(), vec!["-l".to_owned()])
    } else {
        (shell.command.clone(), shell.args.clone())
    };
    CreateOptions {
        command,
        args,
        cwd,
        cols: 100,
        rows: 30,
        env: None,
        provider: None,
        origin: None,
    }
}

#[derive(Debug, Clone, Copy)]
struct HostCapabilities {
    usage: bool,
    git_history: bool,
    terminal_theme: bool,
}

#[allow(clippy::too_many_arguments)]
async fn drive_connected_host(
    host_id: &str,
    caps: HostCapabilities,
    current_theme: &mut tarmac_proto::TerminalTheme,
    client: &AsyncClient,
    shell: &BridgeShell,
    events: &mut mpsc::UnboundedReceiver<ServerEvent>,
    rx: &mut mpsc::UnboundedReceiver<HostWorkerMsg>,
    upd_tx: &mpsc::UnboundedSender<RemoteUpdate>,
) -> ConnectedEnd {
    loop {
        if client.is_closed() {
            return ConnectedEnd::Dropped("连接已断开".to_owned());
        }
        tokio::select! {
            maybe_ev = events.recv() => {
                match maybe_ev {
                    Some(ev) => {
                        let _ = upd_tx.send(RemoteUpdate::ServerEvent {
                            host_id: host_id.to_owned(),
                            event: remote_event(host_id, ev),
                        });
                    }
                    None => return ConnectedEnd::Dropped("连接已断开".to_owned()),
                }
            }
            maybe_msg = rx.recv() => {
                let Some(msg) = maybe_msg else {
                    return ConnectedEnd::Stop;
                };
                match msg {
                    HostWorkerMsg::Stop => return ConnectedEnd::Stop,
                    HostWorkerMsg::Disconnect(reason) => return ConnectedEnd::ManualDisconnect(reason),
                    HostWorkerMsg::Reconnect => return ConnectedEnd::ReconnectNow(None),
                    HostWorkerMsg::UpdateConfig(cfg) => return ConnectedEnd::ReconnectNow(Some(cfg)),
                    HostWorkerMsg::SetTheme(theme) => {
                        *current_theme = theme;
                        if caps.terminal_theme {
                            let _ = client.request(Request::SetTheme { theme }, CALL_TIMEOUT).await;
                        }
                    }
                    HostWorkerMsg::Rpc(rpc) => handle_host_rpc(host_id, caps, client, shell, rpc, upd_tx).await,
                }
            }
        }
    }
}

async fn remote_create_rpc(
    host_id: &str,
    client: &AsyncClient,
    upd_tx: &mpsc::UnboundedSender<RemoteUpdate>,
    options: CreateOptions,
) {
    match client
        .request(Request::Create { options }, Duration::from_secs(8))
        .await
    {
        Ok(val) => match result_as::<SessionInfo>(val) {
            Ok(info) => {
                let _ = upd_tx.send(RemoteUpdate::SessionCreated(Box::new(remote_session(
                    host_id, info,
                ))));
            }
            Err(e) => {
                let _ = upd_tx.send(RemoteUpdate::RequestError(e.to_string()));
            }
        },
        Err(e) => {
            let _ = upd_tx.send(RemoteUpdate::RequestError(e.to_string()));
        }
    }
}

async fn handle_host_rpc(
    host_id: &str,
    caps: HostCapabilities,
    client: &AsyncClient,
    shell: &BridgeShell,
    rpc: HostRpc,
    upd_tx: &mpsc::UnboundedSender<RemoteUpdate>,
) {
    match rpc {
        HostRpc::CreateSession { cwd } => {
            remote_create_rpc(host_id, client, upd_tx, remote_create_options(shell, cwd)).await;
        }
        HostRpc::CreateWith { options } => {
            remote_create_rpc(host_id, client, upd_tx, options).await;
        }
        HostRpc::CloseSession {
            session_id,
            instance_id,
        } => {
            if let Err(e) = client
                .request(
                    Request::Close {
                        session_id,
                        instance_id,
                    },
                    CALL_TIMEOUT,
                )
                .await
            {
                let _ = upd_tx.send(RemoteUpdate::RequestError(e.to_string()));
            }
        }
        HostRpc::Attach {
            session_id,
            instance_id,
            if_free,
        } => {
            let prefixed_sid = remote_id(host_id, &session_id);
            match client
                .request(
                    Request::Attach {
                        session_id,
                        instance_id: instance_id.clone(),
                        if_free: if_free.then_some(true),
                    },
                    CALL_TIMEOUT,
                )
                .await
            {
                Ok(val) => match result_as::<SessionInfo>(val) {
                    Ok(info) => {
                        let _ = upd_tx.send(RemoteUpdate::ServerEvent {
                            host_id: host_id.to_owned(),
                            event: ServerEvent::Info {
                                session: Box::new(remote_session(host_id, info)),
                            },
                        });
                    }
                    Err(e) => {
                        let _ = upd_tx.send(RemoteUpdate::AttachFailed {
                            session_id: prefixed_sid,
                            instance_id,
                            error: e.to_string(),
                        });
                    }
                },
                Err(ClientError::Daemon(msg)) if msg == SESSION_BUSY => {
                    let _ = upd_tx.send(RemoteUpdate::AttachBusy {
                        session_id: prefixed_sid,
                        instance_id,
                    });
                }
                Err(e) => {
                    let _ = upd_tx.send(RemoteUpdate::AttachFailed {
                        session_id: prefixed_sid,
                        instance_id,
                        error: e.to_string(),
                    });
                }
            }
        }
        HostRpc::Ack {
            session_id,
            instance_id,
            seq,
        } => {
            let _ = client
                .request(
                    Request::Ack {
                        session_id,
                        instance_id,
                        seq,
                    },
                    CALL_TIMEOUT,
                )
                .await;
        }
        HostRpc::Input {
            session_id,
            instance_id,
            data,
            binary,
        } => {
            let _ = client
                .request(
                    Request::Input {
                        session_id,
                        instance_id,
                        data,
                        binary: binary.then_some(true),
                    },
                    CALL_TIMEOUT,
                )
                .await;
        }
        HostRpc::Resize {
            session_id,
            instance_id,
            cols,
            rows,
        } => {
            let _ = client
                .request(
                    Request::Resize {
                        session_id,
                        instance_id,
                        cols,
                        rows,
                    },
                    CALL_TIMEOUT,
                )
                .await;
        }
        HostRpc::Read {
            session_id,
            instance_id,
            seq,
        } => {
            let _ = client
                .request(
                    Request::Read {
                        session_id,
                        instance_id,
                        seq,
                    },
                    CALL_TIMEOUT,
                )
                .await;
        }
        HostRpc::File { ticket, request } => {
            let file_client = client.clone();
            let file_tx = upd_tx.clone();
            tokio::spawn(async move {
                let result = file_client
                    .request(request, FILE_REQUEST_TIMEOUT)
                    .await
                    .map_err(FileError::from);
                let _ = file_tx.send(RemoteUpdate::FileResult { ticket, result });
            });
        }
        HostRpc::GitHistory { ticket, request } => {
            let git_client = client.clone();
            let git_tx = upd_tx.clone();
            let supported = caps.git_history;
            tokio::spawn(async move {
                let result = if supported {
                    git_client
                        .request(request, FILE_REQUEST_TIMEOUT)
                        .await
                        .map_err(FileError::from)
                } else {
                    Err(FileError::new(
                        "unsupported",
                        "远端 daemon 不支持只读 Git 历史，请升级并重启远端 Tarmac",
                    ))
                };
                let _ = git_tx.send(RemoteUpdate::GitHistoryResult { ticket, result });
            });
        }
        HostRpc::Workspace { paths } => {
            if let Ok(val) = client
                .request(Request::Workspace { paths }, CALL_TIMEOUT)
                .await
                && let Ok(facts) = result_as::<Vec<DirectoryFacts>>(val)
            {
                let _ = upd_tx.send(RemoteUpdate::WorkspaceFacts {
                    host_id: host_id.to_owned(),
                    facts,
                });
            }
        }
        HostRpc::System => {
            if let Ok(val) = client
                .request(Request::System, Duration::from_secs(2))
                .await
                && let Ok(sample) = result_as::<SystemSample>(val)
            {
                let _ = upd_tx.send(RemoteUpdate::SystemSample {
                    host_id: host_id.to_owned(),
                    sample,
                });
            }
        }
        HostRpc::UsageRequest { ticket, request } => {
            let host_id = host_id.to_owned();
            let client = client.clone();
            let tx = upd_tx.clone();
            let usage_supported = caps.usage;
            tokio::spawn(async move {
                let result = if usage_supported {
                    client.request(request, CALL_TIMEOUT).await
                } else {
                    Err(ClientError::Daemon("不支持用量统计".to_owned()))
                };
                let _ = tx.send(RemoteUpdate::UsageResult {
                    host_id,
                    ticket,
                    result,
                });
            });
        }
        HostRpc::UploadImage {
            session_id,
            instance_id,
            bytes,
        } => {
            let prefixed_sid = remote_id(host_id, &session_id);
            let client_ref = client.clone();
            let sid_copy = session_id.clone();
            let iid_copy = instance_id.clone();
            let tx = upd_tx.clone();
            tokio::spawn(async move {
                let res = upload_image_with(&bytes, &sid_copy, &iid_copy, move |req| {
                    let c = client_ref.clone();
                    async move {
                        c.request(req, Duration::from_secs(15))
                            .await
                            .map_err(|e| e.to_string())
                    }
                })
                .await;
                let _ = tx.send(RemoteUpdate::UploadCompleted {
                    session_id: prefixed_sid,
                    instance_id: iid_copy,
                    result: res,
                });
            });
        }
    }
}

enum IdleAction {
    Reconnect,
    Stop,
}

async fn wait_while_idle(
    host_id: &str,
    rx: &mut mpsc::UnboundedReceiver<HostWorkerMsg>,
    config: &mut HostConfig,
    current_theme: &mut tarmac_proto::TerminalTheme,
    upd_tx: &mpsc::UnboundedSender<RemoteUpdate>,
) -> IdleAction {
    while let Some(msg) = rx.recv().await {
        match msg {
            HostWorkerMsg::Stop => return IdleAction::Stop,
            HostWorkerMsg::Reconnect => return IdleAction::Reconnect,
            HostWorkerMsg::UpdateConfig(cfg) => {
                *config = cfg;
                return IdleAction::Reconnect;
            }
            HostWorkerMsg::SetTheme(theme) => {
                *current_theme = theme;
            }
            HostWorkerMsg::Disconnect(_) => {}
            HostWorkerMsg::Rpc(HostRpc::UsageRequest { ticket, .. }) => {
                let _ = upd_tx.send(RemoteUpdate::UsageResult {
                    host_id: host_id.to_owned(),
                    ticket,
                    result: Err(ClientError::Disconnected),
                });
            }
            HostWorkerMsg::Rpc(HostRpc::GitHistory { ticket, .. }) => {
                let _ = upd_tx.send(RemoteUpdate::GitHistoryResult {
                    ticket,
                    result: Err(FileError::disconnected()),
                });
            }
            HostWorkerMsg::Rpc(_) => {}
        }
    }
    IdleAction::Stop
}

enum BackoffAction {
    RetryNow,
    TimerElapsed,
    Disconnect(Option<String>),
    Stop,
}

async fn wait_backoff(
    delay_ms: u64,
    host_id: &str,
    rx: &mut mpsc::UnboundedReceiver<HostWorkerMsg>,
    config: &mut HostConfig,
    current_theme: &mut tarmac_proto::TerminalTheme,
    upd_tx: &mpsc::UnboundedSender<RemoteUpdate>,
) -> BackoffAction {
    let timer = tokio::time::sleep(Duration::from_millis(delay_ms));
    tokio::pin!(timer);
    loop {
        tokio::select! {
            () = &mut timer => return BackoffAction::TimerElapsed,
            maybe_msg = rx.recv() => {
                match maybe_msg {
                    None | Some(HostWorkerMsg::Stop) => return BackoffAction::Stop,
                    Some(HostWorkerMsg::Reconnect) => return BackoffAction::RetryNow,
                    Some(HostWorkerMsg::UpdateConfig(cfg)) => {
                        *config = cfg;
                        return BackoffAction::RetryNow;
                    }
                    Some(HostWorkerMsg::SetTheme(theme)) => {
                        *current_theme = theme;
                    }
                    Some(HostWorkerMsg::Disconnect(reason)) => return BackoffAction::Disconnect(reason),
                    Some(HostWorkerMsg::Rpc(HostRpc::UsageRequest { ticket, .. })) => {
                        let _ = upd_tx.send(RemoteUpdate::UsageResult {
                            host_id: host_id.to_owned(),
                            ticket,
                            result: Err(ClientError::Disconnected),
                        });
                    }
                    Some(HostWorkerMsg::Rpc(HostRpc::GitHistory { ticket, .. })) => {
                        let _ = upd_tx.send(RemoteUpdate::GitHistoryResult {
                            ticket,
                            result: Err(FileError::disconnected()),
                        });
                    }
                    Some(HostWorkerMsg::Rpc(_)) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use std::path::Path;
    use tarmac_proto::PROTOCOL_VERSION;
    use tempfile::tempdir;

    use crate::remote::config::split_id;
    use crate::remote::first_connect::{deploy_key, known_name, probe_host, trust_host};
    use crate::remote::test_server::{TestSshServer, TestSshServerOptions};

    #[tokio::test]
    async fn unsupported_remote_host_returns_usage_error_without_sending_request() {
        let (stream, _peer) = tokio::io::duplex(1024);
        let (read, write) = tokio::io::split(stream);
        let (client, driver, _) = AsyncClient::new(read, write);
        tokio::spawn(async move {
            let _ = driver.run().await;
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        handle_host_rpc(
            "host-a",
            HostCapabilities {
                usage: false,
                git_history: false,
                terminal_theme: false,
            },
            &client,
            &BridgeShell {
                command: "/bin/sh".to_owned(),
                args: Vec::new(),
            },
            HostRpc::UsageRequest {
                ticket: 7,
                request: Request::UsageProjects { after: None },
            },
            &tx,
        )
        .await;
        let RemoteUpdate::UsageResult {
            host_id,
            ticket,
            result,
        } = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected usage result");
        };
        assert_eq!(host_id, "host-a");
        assert_eq!(ticket, 7);
        assert!(matches!(result, Err(ClientError::Daemon(message)) if message == "不支持用量统计"));

        // Unsupported gitHistoryVersion returns `unsupported` without sending RPC or disconnecting.
        handle_host_rpc(
            "host-a",
            HostCapabilities {
                usage: false,
                git_history: false,
                terminal_theme: false,
            },
            &client,
            &BridgeShell {
                command: "/bin/sh".to_owned(),
                args: Vec::new(),
            },
            HostRpc::GitHistory {
                ticket: 8,
                request: Request::GitLog {
                    root: "/srv/app".to_owned(),
                    all_branches: true,
                    limit: Some(10),
                    after: None,
                },
            },
            &tx,
        )
        .await;
        let RemoteUpdate::GitHistoryResult { ticket, result } =
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected git history result");
        };
        assert_eq!(ticket, 8);
        assert!(matches!(result, Err(err) if err.code == "unsupported"));
        assert!(!client.is_closed());
        client.close();
    }

    #[tokio::test]
    async fn remote_usage_request_reports_timeout() {
        let (stream, _peer) = tokio::io::duplex(1024);
        let (read, write) = tokio::io::split(stream);
        let (client, driver, _) = AsyncClient::new(read, write);
        tokio::spawn(async move {
            let _ = driver.run().await;
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        handle_host_rpc(
            "host-timeout",
            HostCapabilities {
                usage: true,
                git_history: true,
                terminal_theme: true,
            },
            &client,
            &BridgeShell {
                command: "/bin/sh".to_owned(),
                args: Vec::new(),
            },
            HostRpc::UsageRequest {
                ticket: 9,
                request: Request::UsageProjects { after: None },
            },
            &tx,
        )
        .await;
        let RemoteUpdate::UsageResult { result, .. } =
            tokio::time::timeout(CALL_TIMEOUT + Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected usage result");
        };
        assert_eq!(result, Err(ClientError::Timeout));
        client.close();
    }

    #[tokio::test]
    async fn usage_request_to_offline_remote_worker_returns_disconnected() {
        let mut config = HostConfig {
            id: "host-b".to_owned(),
            name: "offline".to_owned(),
            address: "example.invalid".to_owned(),
            user: None,
            port: None,
            command: None,
            ssh_compression: None,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(HostWorkerMsg::Rpc(HostRpc::UsageRequest {
            ticket: 8,
            request: Request::UsageProjects { after: None },
        }))
        .unwrap();
        tx.send(HostWorkerMsg::Stop).unwrap();
        let (updates_tx, mut updates_rx) = mpsc::unbounded_channel();
        let mut current_theme = tarmac_proto::TerminalTheme::Dark;
        assert!(matches!(
            wait_while_idle(
                "host-b",
                &mut rx,
                &mut config,
                &mut current_theme,
                &updates_tx,
            )
            .await,
            IdleAction::Stop
        ));
        let RemoteUpdate::UsageResult {
            host_id,
            ticket,
            result,
        } = updates_rx.recv().await.unwrap()
        else {
            panic!("expected usage result");
        };
        assert_eq!(host_id, "host-b");
        assert_eq!(ticket, 8);
        assert_eq!(result, Err(ClientError::Disconnected));
    }

    fn write_exec_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        let status = std::process::Command::new("chmod")
            .args(["755", path.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn fake_ssh_bridge_checks_version_and_checklist_steps() {
        let tmp = tempdir().unwrap();
        let ssh = tmp.path().join("ssh");
        let rec = tmp.path().join("argv");
        write_exec_script(
            &ssh,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nfor last; do :; done\nexec /bin/sh -c \"$last\"\n",
                rec.display()
            ),
        );
        let deny = tmp.path().join("ssh-deny");
        write_exec_script(
            &deny,
            "#!/bin/sh\necho 'dev@192.0.2.20: Permission denied (publickey).' >&2\nexit 255\n",
        );

        let bridge_ok = tmp.path().join("bridge-ok");
        write_exec_script(
            &bridge_ok,
            &format!(
                "#!/bin/sh\nprintf '{{\"tarmacBridge\":1,\"version\":\"0.3.0-dev\",\"protocol\":{PROTOCOL_VERSION},\"daemon\":\"running\",\"shell\":{{\"command\":\"/bin/sh\",\"args\":[]}},\"home\":\"/home/me\",\"hostname\":\"ws\"}}\\n'\nIFS= read -r req\nid=$(printf '%s' \"$req\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\nprintf '{{\"v\":5,\"type\":\"result\",\"id\":\"%s\",\"ok\":true,\"value\":[]}}\\n' \"$id\"\n",
            ),
        );
        let bridge_old = tmp.path().join("bridge-old");
        write_exec_script(
            &bridge_old,
            &format!(
                "#!/bin/sh\nprintf '{{\"tarmacBridge\":1,\"version\":\"0.0.9\",\"protocol\":{PROTOCOL_VERSION},\"daemon\":\"running\",\"shell\":{{\"command\":\"/bin/sh\",\"args\":[]}},\"home\":\"/home/me\",\"hostname\":\"ws\"}}\\n'\n",
            ),
        );

        let draft = HostDraft {
            name: "ws".into(),
            address: "192.0.2.20".into(),
            user: Some("dev".into()),
            port: Some(2222),
            command: Some(bridge_ok.to_string_lossy().into_owned()),
            ssh_compression: None,
        };

        let passed = check_host(
            &draft,
            &ConnectOptions {
                version: "0.3.0-dev".into(),
                ssh: ssh.to_string_lossy().into_owned(),
                files: None,
                header_timeout: Duration::from_secs(5),
            },
        )
        .await;
        assert!(passed.ok);
        assert_eq!(
            passed
                .steps
                .iter()
                .map(|s| s.label.as_str())
                .collect::<Vec<_>>(),
            vec![
                "SSH 登录",
                "找到 Tarmac 0.3.0-dev",
                "版本与本机一致",
                "daemon 运行中"
            ]
        );

        let args = fs::read_to_string(&rec).unwrap();
        assert!(args.contains("dev@192.0.2.20"));
        assert!(args.contains("2222"));

        let auth_denied = check_host(
            &draft,
            &ConnectOptions {
                version: "0.3.0-dev".into(),
                ssh: deny.to_string_lossy().into_owned(),
                files: None,
                header_timeout: Duration::from_secs(5),
            },
        )
        .await;
        assert!(!auth_denied.ok);
        assert!(auth_denied.first_connect);

        let missing = check_host(
            &HostDraft {
                command: Some("tarmac-missing-cmd-for-test".into()),
                ..draft.clone()
            },
            &ConnectOptions {
                version: "0.3.0-dev".into(),
                ssh: ssh.to_string_lossy().into_owned(),
                files: None,
                header_timeout: Duration::from_secs(5),
            },
        )
        .await;
        assert!(!missing.ok);
        assert!(missing.can_push);

        let ver_mismatch = check_host(
            &HostDraft {
                command: Some(bridge_old.to_string_lossy().into_owned()),
                ..draft
            },
            &ConnectOptions {
                version: "0.3.0-dev".into(),
                ssh: ssh.to_string_lossy().into_owned(),
                files: None,
                header_timeout: Duration::from_secs(5),
            },
        )
        .await;
        assert!(!ver_mismatch.ok);
        assert!(ver_mismatch.can_push);
        assert_eq!(ver_mismatch.remote_version.as_deref(), Some("0.0.9"));
    }

    #[tokio::test]
    async fn remote_manager_prefixes_sessions_and_disconnect_stops_reconnect() {
        let tarmac_cli = crate::remote::first_connect::tests::tarmac_cli_for_tests();
        if !tarmac_cli.is_file() {
            // Skip live bridge check only if `tarmac` binary hasn't been built next to tests.
            return;
        }
        let tmp = tempdir().unwrap();
        let remote_home = tmp.path().join("remote-home");
        fs::create_dir_all(&remote_home).unwrap();
        let mut server = TestSshServer::start(TestSshServerOptions {
            user: "dev".into(),
            password: "secret".into(),
            home: remote_home,
            env: HashMap::new(),
        })
        .await;
        let files = SshFiles::in_dir(&tmp.path().join("local-ssh"));
        let data_dir = tmp.path().join("data");
        let second_data_dir = tmp.path().join("data-second-host");
        let cfg = HostConfig {
            id: "h0000beef".into(),
            name: "ws".into(),
            address: "127.0.0.1".into(),
            user: Some("dev".into()),
            port: Some(server.port),
            command: Some(format!(
                "TARMAC_DATA_DIR='{}' '{}' bridge",
                data_dir.display(),
                tarmac_cli.display()
            )),
            ssh_compression: None,
        };
        let second_cfg = HostConfig {
            id: "h0000cafe".into(),
            name: "ws-second".into(),
            command: Some(format!(
                "TZ='Pacific/Honolulu' TARMAC_DATA_DIR='{}' '{}' bridge",
                second_data_dir.display(),
                tarmac_cli.display()
            )),
            ..cfg.clone()
        };
        let draft = HostDraft::from_config(&cfg);
        let lookup = known_name(&draft.address, draft.port);
        let probe = probe_host(&draft, &files, None, None).await.unwrap();
        trust_host(&lookup, &probe.key, &files).unwrap();
        deploy_key(&draft, "secret", &files, None, None)
            .await
            .unwrap();

        let (mgr, mut upd_rx) = RemoteHostManager::start(
            "test-app-id".into(),
            vec![cfg.clone(), second_cfg],
            ConnectOptions {
                version: env!("CARGO_PKG_VERSION").to_owned(),
                ssh: "ssh".into(),
                files: Some(files),
                header_timeout: Duration::from_secs(10),
            },
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut connected_hosts = HashSet::new();
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), upd_rx.recv()).await
                && let RemoteUpdate::HostChanged(v) = ev
                && v.state == HostState::Connected
            {
                assert_eq!(
                    v.usage_stats_version,
                    Some(tarmac_proto::USAGE_STATS_VERSION)
                );
                connected_hosts.insert(v.config.id);
                if connected_hosts.len() == 2 {
                    break;
                }
            }
        }
        assert_eq!(connected_hosts.len(), 2);

        mgr.send(RemoteCommand::CreateSession {
            host_id: "h0000beef".into(),
            cwd: tmp.path().to_string_lossy().into_owned(),
        });

        let mut created_sid = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), upd_rx.recv()).await
                && let RemoteUpdate::SessionCreated(session) = ev
            {
                assert_eq!(split_id(&session.session_id).0, "h0000beef");
                created_sid = Some(session.session_id);
                break;
            }
        }
        assert!(created_sid.is_some());

        let end = now_ms();
        let usage_request = Request::UsageSummary {
            request: tarmac_proto::UsageSummaryRequest {
                boundaries_utc_ms: vec![end - 86_400_000, end],
                project_path: tarmac_proto::UsageProjectFilter::All,
                provider: None,
            },
        };
        let host_ids = ["h0000beef", "h0000cafe"];
        for host_id in host_ids {
            mgr.send(RemoteCommand::UsageRequest {
                host_id: host_id.to_owned(),
                ticket: 92,
                request: usage_request.clone(),
            });
        }
        let mut query_results = HashSet::new();
        let mut query_attempts = HashMap::<String, u64>::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(RemoteUpdate::UsageResult {
                host_id,
                ticket,
                result,
            })) = tokio::time::timeout(Duration::from_secs(2), upd_rx.recv()).await
            {
                assert!(host_ids.contains(&host_id.as_str()));
                assert_eq!(
                    ticket,
                    92 + query_attempts.get(&host_id).copied().unwrap_or(0)
                );
                match result {
                    Ok(value) => {
                        assert!(value["days"].as_array().is_some_and(|v| v.len() == 1));
                        query_results.insert(host_id);
                        if query_results.len() == 2 {
                            break;
                        }
                    }
                    Err(ClientError::Daemon(code))
                        if code == tarmac_proto::USAGE_STORE_UNAVAILABLE =>
                    {
                        let attempts = query_attempts.entry(host_id.clone()).or_default();
                        *attempts += 1;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        mgr.send(RemoteCommand::UsageRequest {
                            host_id,
                            ticket: 92 + *attempts,
                            request: usage_request.clone(),
                        });
                    }
                    Err(error) => panic!("remote usage query failed: {error}"),
                }
            }
        }
        assert_eq!(query_results.len(), 2);

        mgr.send(RemoteCommand::DisconnectHost("h0000beef".into()));
        let mut stopped = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), upd_rx.recv()).await
                && let RemoteUpdate::HostChanged(v) = ev
                && v.state == HostState::Stopped
            {
                stopped = true;
                break;
            }
        }
        assert!(stopped);
        mgr.send(RemoteCommand::UsageRequest {
            host_id: "h0000beef".into(),
            ticket: 99,
            request: usage_request.clone(),
        });
        let mut offline_reported = false;
        if let Ok(Some(RemoteUpdate::UsageResult {
            host_id,
            ticket: 99,
            result,
        })) = tokio::time::timeout(Duration::from_secs(2), upd_rx.recv()).await
        {
            offline_reported = host_id == "h0000beef" && result == Err(ClientError::Disconnected);
        }
        assert!(offline_reported);

        mgr.send(RemoteCommand::ReconnectHost("h0000beef".into()));
        let mut reconnected = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(RemoteUpdate::HostChanged(view))) =
                tokio::time::timeout(Duration::from_secs(2), upd_rx.recv()).await
                && view.state == HostState::Connected
            {
                assert_eq!(
                    view.usage_stats_version,
                    Some(tarmac_proto::USAGE_STATS_VERSION)
                );
                reconnected = true;
                break;
            }
        }
        assert!(reconnected);
        mgr.send(RemoteCommand::UsageRequest {
            host_id: "h0000beef".into(),
            ticket: 101,
            request: usage_request,
        });
        let mut history_available = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(RemoteUpdate::UsageResult {
                host_id,
                ticket: 101,
                result,
            })) = tokio::time::timeout(Duration::from_secs(2), upd_rx.recv()).await
            {
                assert_eq!(host_id, "h0000beef");
                history_available = result.is_ok();
                break;
            }
        }
        assert!(history_available);

        mgr.send(RemoteCommand::DisconnectHost("h0000beef".into()));
        let mut stopped = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), upd_rx.recv()).await
                && let RemoteUpdate::HostChanged(v) = ev
                && v.state == HostState::Stopped
            {
                stopped = true;
                break;
            }
        }
        assert!(stopped);

        mgr.send(RemoteCommand::Shutdown);
        server.close();
    }

    #[test]
    fn remote_create_options_uses_bridge_shell_and_falls_back_when_empty() {
        let shell = BridgeShell {
            command: "/bin/zsh".to_owned(),
            args: vec!["-l".to_owned()],
        };
        let opts = remote_create_options(&shell, "/home/me".to_owned());
        assert_eq!(opts.command, "/bin/zsh");
        assert_eq!(opts.args, vec!["-l"]);
        assert_eq!(opts.cwd, "/home/me");
        assert!(tarmac_proto::valid_size(opts.cols, opts.rows));

        let empty = BridgeShell {
            command: "   ".to_owned(),
            args: Vec::new(),
        };
        let fallback = remote_create_options(&empty, "/home/me".to_owned());
        assert_eq!(fallback.command, "/bin/sh");
        assert_eq!(fallback.args, vec!["-l"]);
    }
}
