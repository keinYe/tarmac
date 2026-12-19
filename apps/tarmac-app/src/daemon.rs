//! Daemon lifecycle, socket connection state machine and desktop exit semantics
//! (`docs/app-rust-spec.md` sections 4.3, 10.3 and `apps/desktop/src/exit.ts`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use tarmac_proto::{
    AsyncClient, ClientError, DATA_DIR_ENV, DesktopExitResult, DirectoryFacts, Platform, Request,
    SESSION_BUSY, ServerEvent, SessionInfo, SystemSample, default_data_dir, endpoint_path,
    result_as, token_required,
};
use tarmac_sys::env::home_dir;
use tarmac_sys::files::read_token;
use tarmac_sys::process::spawn_detached;
use tarmac_sys::transport::connect;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::files::client::{FileError, FileResult};
use crate::state::ConnectionState;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_DELAY: Duration = Duration::from_millis(500);
const DISCONNECT_WAIT: Duration = Duration::from_secs(3);
/// File requests read and write up to 5 MiB; searches answer at once and stream events.
pub const FILE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Generates a random UUID v4 without pulling an extra `uuid` dependency.
pub fn new_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

pub fn resolve_data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var(DATA_DIR_ENV) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let home = home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    PathBuf::from(default_data_dir(
        Platform::current(),
        |k| std::env::var(k).ok(),
        &home,
    ))
}

fn resolve_tarmac_bin() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("TARMAC_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    for name in ["tarmac", "tarmac.exe"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Abstract connection interface for desktop exit so the v3 exit contract tests run directly in Rust.
trait DesktopExitConnection {
    async fn request_desktop_exit(&mut self, confirmed: bool) -> Result<DesktopExitResult, String>;
    async fn wait_for_disconnect(&mut self) -> Result<(), String>;
}

/// Port of `apps/desktop/src/exit.ts`: asks daemon whether other desktops keep it alive or user
/// confirmation is needed before committing shutdown and awaiting disconnect.
#[cfg(test)]
async fn exit_desktop<C, Confirm, ConfirmFut, Commit>(
    connection: &mut C,
    mut confirm: Confirm,
    commit: Commit,
) -> Result<bool, String>
where
    C: DesktopExitConnection,
    Confirm: FnMut() -> ConfirmFut,
    ConfirmFut: std::future::Future<Output = bool>,
    Commit: FnOnce(),
{
    let mut result = connection.request_desktop_exit(false).await?;
    if result == DesktopExitResult::ConfirmationRequired {
        if !confirm().await {
            return Ok(false);
        }
        result = connection.request_desktop_exit(true).await?;
    }
    match result {
        DesktopExitResult::Detached => {
            commit();
            Ok(true)
        }
        DesktopExitResult::Shutdown => {
            commit();
            connection.wait_for_disconnect().await?;
            Ok(true)
        }
        DesktopExitResult::ConfirmationRequired => Err("invalid desktop exit response".to_owned()),
    }
}

/// Pure connection & spawn state machine tested independently of sockets or GPUI windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionMachine {
    pub state: ConnectionState,
    pub daemon_spawned: bool,
    pub quitting: bool,
    /// Protocol of the older daemon found on the address (3 or 4), used for its `shutdown`.
    pub legacy_version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectOutcome {
    Ready,
    LegacyVersion { version: u64, message: String },
    Failed { message: String, should_spawn: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectAction {
    WaitReconnect,
    SpawnAndReconnect,
    StopForLegacy,
    Idle,
}

impl Default for ConnectionMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionMachine {
    pub fn new() -> Self {
        Self {
            state: ConnectionState::Connecting,
            daemon_spawned: false,
            quitting: false,
            legacy_version: tarmac_proto::LEGACY_PROTOCOL_VERSIONS[0],
        }
    }

    pub fn on_connect_outcome(&mut self, outcome: ConnectOutcome) -> ConnectAction {
        if self.quitting {
            self.state = ConnectionState::ShuttingDown;
            return ConnectAction::Idle;
        }
        match outcome {
            ConnectOutcome::Ready => {
                self.state = ConnectionState::Connected;
                ConnectAction::Idle
            }
            ConnectOutcome::LegacyVersion { version, message } => {
                self.legacy_version = version;
                self.state = ConnectionState::LegacyDaemon(message);
                ConnectAction::StopForLegacy
            }
            ConnectOutcome::Failed {
                message,
                should_spawn,
            } => {
                self.state = ConnectionState::Reconnecting(message);
                if should_spawn && !self.daemon_spawned {
                    self.daemon_spawned = true;
                    ConnectAction::SpawnAndReconnect
                } else {
                    ConnectAction::WaitReconnect
                }
            }
        }
    }

    pub fn on_disconnect(&mut self, reason: String) -> ConnectAction {
        if self.quitting {
            self.state = ConnectionState::ShuttingDown;
            return ConnectAction::Idle;
        }
        if matches!(self.state, ConnectionState::LegacyDaemon(_)) {
            return ConnectAction::StopForLegacy;
        }
        self.state = ConnectionState::Reconnecting(reason);
        ConnectAction::WaitReconnect
    }

    pub fn commit_quit(&mut self) {
        self.quitting = true;
        self.state = ConnectionState::ShuttingDown;
    }

    pub fn cancel_quit(&mut self) {
        self.quitting = false;
    }
}

#[derive(Debug, Clone)]
pub enum DaemonCommand {
    CreateSession {
        cwd: String,
    },
    CreateWith {
        options: tarmac_proto::CreateOptions,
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
    System,
    /// A project file request (spec section 14); answered with `DaemonUpdate::FileResult`.
    File {
        ticket: u64,
        request: Request,
    },
    /// A read-only Git history request (`git-log` / `git-show`); guarded by `gitHistoryVersion`.
    GitHistory {
        ticket: u64,
        request: Request,
    },
    UsageRequest {
        ticket: u64,
        request: Request,
    },
    SetTheme(tarmac_proto::TerminalTheme),
    ShutdownLegacy,
    RequestExit,
    ConfirmExitSessions,
    ConfirmQuitAppOnly,
    CancelExit,
    RetryConnect,
}

#[derive(Debug, Clone)]
pub enum DaemonUpdate {
    Connecting,
    Connected,
    UsageCapability(bool),
    GitHistoryCapability(bool),
    Reconnecting(String),
    LegacyDaemon(String),
    SessionList(Vec<SessionInfo>),
    SessionCreated(Box<SessionInfo>),
    ServerEvent(ServerEvent),
    WorkspaceFacts(Vec<DirectoryFacts>),
    SystemSample(SystemSample),
    AttachBusy {
        session_id: String,
        instance_id: String,
    },
    AttachFailed {
        session_id: String,
        instance_id: String,
        error: String,
    },
    RequestError(String),
    FileResult {
        ticket: u64,
        result: FileResult,
    },
    GitHistoryResult {
        ticket: u64,
        result: FileResult,
    },
    UsageResult {
        ticket: u64,
        result: Result<serde_json::Value, ClientError>,
    },
    PromptExitSessions,
    PromptExitUnavailable(String),
    ExitCancelled,
    QuitApp,
}

struct AsyncExitConn<'a> {
    client: &'a AsyncClient,
}

impl DesktopExitConnection for AsyncExitConn<'_> {
    async fn request_desktop_exit(&mut self, confirmed: bool) -> Result<DesktopExitResult, String> {
        let req = Request::DesktopExit {
            confirmed: confirmed.then_some(true),
        };
        let value = self
            .client
            .request(req, CONNECT_TIMEOUT)
            .await
            .map_err(|e| e.to_string())?;
        result_as(value).map_err(|e| e.to_string())
    }

    async fn wait_for_disconnect(&mut self) -> Result<(), String> {
        self.client
            .wait_for_disconnect(DISCONNECT_WAIT)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Handle to the background daemon socket runtime.
#[derive(Clone)]
pub struct DaemonBridge {
    cmd_tx: mpsc::UnboundedSender<DaemonCommand>,
}

impl DaemonBridge {
    pub fn start(data_dir: PathBuf) -> (Self, mpsc::UnboundedReceiver<DaemonUpdate>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (upd_tx, upd_rx) = mpsc::unbounded_channel();
        let app_id = new_uuid_v4();
        std::thread::Builder::new()
            .name("tarmac-daemon-bridge".to_owned())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("create bridge tokio runtime");
                rt.block_on(run_bridge(data_dir, app_id, cmd_rx, upd_tx));
            })
            .expect("spawn daemon bridge thread");
        (Self { cmd_tx }, upd_rx)
    }

    pub fn send(&self, cmd: DaemonCommand) {
        let _ = self.cmd_tx.send(cmd);
    }
}

struct HandshakeCaps {
    usage: bool,
    git_history: bool,
    terminal_theme: bool,
}

async fn connect_and_handshake(
    data_dir: &Path,
    app_id: &str,
    theme: tarmac_proto::TerminalTheme,
) -> Result<
    (
        AsyncClient,
        mpsc::UnboundedReceiver<ServerEvent>,
        Vec<SessionInfo>,
        HandshakeCaps,
    ),
    ConnectOutcome,
> {
    let data_dir_str = data_dir.to_string_lossy();
    let endpoint = endpoint_path(
        &data_dir_str,
        Platform::current(),
        &tarmac_sys::env::current_user(),
    )
    .map_err(|e| ConnectOutcome::Failed {
        message: e.to_string(),
        should_spawn: false,
    })?;

    let stream = match tokio::time::timeout(CONNECT_TIMEOUT, connect(&endpoint)).await {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => {
            return Err(ConnectOutcome::Failed {
                message: err.to_string(),
                should_spawn: true,
            });
        }
        Err(_) => {
            return Err(ConnectOutcome::Failed {
                message: "连接 daemon 超时".to_owned(),
                should_spawn: true,
            });
        }
    };

    let (read_half, write_half) = tokio::io::split(stream);
    let (client, driver, events) = AsyncClient::new(read_half, write_half);
    tokio::spawn(async move {
        let _ = driver.run().await;
    });

    if token_required(Platform::current()) {
        let Some(token) = read_token(data_dir) else {
            client.close();
            return Err(ConnectOutcome::Failed {
                message: "缺少或无效的 daemon.token".to_owned(),
                should_spawn: false,
            });
        };
        if let Err(err) = client
            .request(Request::Auth { token }, CONNECT_TIMEOUT)
            .await
        {
            client.close();
            return Err(classify_handshake_error(err));
        }
    }

    let list_val = match client.request(Request::List, CONNECT_TIMEOUT).await {
        Ok(v) => v,
        Err(err) => {
            client.close();
            return Err(classify_handshake_error(err));
        }
    };
    let sessions: Vec<SessionInfo> = match result_as(list_val) {
        Ok(list) => list,
        Err(err) => {
            client.close();
            return Err(ConnectOutcome::Failed {
                message: err.to_string(),
                should_spawn: false,
            });
        }
    };

    let registered = match client
        .request(
            Request::DesktopRegister {
                app_id: Some(app_id.to_owned()),
                theme: Some(theme),
            },
            CONNECT_TIMEOUT,
        )
        .await
    {
        Ok(value) => result_as::<tarmac_proto::DesktopRegistered>(value).ok(),
        Err(err) => {
            client.close();
            return Err(classify_handshake_error(err));
        }
    };

    let caps = HandshakeCaps {
        usage: registered
            .as_ref()
            .is_some_and(|v| v.usage_stats_version == Some(tarmac_proto::USAGE_STATS_VERSION)),
        git_history: registered
            .as_ref()
            .is_some_and(|v| v.git_history_version == Some(tarmac_proto::GIT_HISTORY_VERSION)),
        terminal_theme: registered.as_ref().is_some_and(|v| {
            v.terminal_theme_version == Some(tarmac_proto::TERMINAL_THEME_VERSION)
        }),
    };
    Ok((client, events, sessions, caps))
}

fn classify_handshake_error(err: ClientError) -> ConnectOutcome {
    if let Some(version) = err.legacy_version() {
        ConnectOutcome::LegacyVersion {
            version,
            message: format!(
                "检测到旧版 Tarmac daemon（协议 v{version}）；结束旧会话并升级或退出以继续使用旧版"
            ),
        }
    } else {
        ConnectOutcome::Failed {
            message: err.to_string(),
            should_spawn: false,
        }
    }
}

fn spawn_local_daemon(data_dir: &Path) -> Result<(), String> {
    let bin = resolve_tarmac_bin()
        .ok_or_else(|| "未找到同级 tarmac 可执行文件，无法自动启动 daemon".to_owned())?;
    let data_dir_str = data_dir.to_string_lossy().into_owned();
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k != "ELECTRON_RUN_AS_NODE")
        .collect();
    if !env.iter().any(|(k, _)| k == DATA_DIR_ENV) {
        env.push((DATA_DIR_ENV.to_owned(), data_dir_str.clone()));
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| data_dir.to_path_buf());
    spawn_detached(&bin, &["daemon", "--data-dir", &data_dir_str], &cwd, &env)
        .map_err(|e| format!("会话服务启动失败：{e}"))
}

async fn run_bridge(
    data_dir: PathBuf,
    app_id: String,
    mut cmd_rx: mpsc::UnboundedReceiver<DaemonCommand>,
    upd_tx: mpsc::UnboundedSender<DaemonUpdate>,
) {
    let mut machine = ConnectionMachine::new();
    let mut current_theme = tarmac_proto::TerminalTheme::Dark;
    let _ = upd_tx.send(DaemonUpdate::Connecting);

    loop {
        // Pick up any queued SetTheme sent right after start() before the first handshake.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                DaemonCommand::SetTheme(theme) => current_theme = theme,
                DaemonCommand::ConfirmQuitAppOnly | DaemonCommand::ConfirmExitSessions => {
                    machine.commit_quit();
                    let _ = upd_tx.send(DaemonUpdate::QuitApp);
                    return;
                }
                _ => {}
            }
        }
        if machine.quitting {
            break;
        }
        match connect_and_handshake(&data_dir, &app_id, current_theme).await {
            Ok((client, mut events, sessions, caps)) => {
                machine.on_connect_outcome(ConnectOutcome::Ready);
                let _ = upd_tx.send(DaemonUpdate::Connected);
                let _ = upd_tx.send(DaemonUpdate::UsageCapability(caps.usage));
                let _ = upd_tx.send(DaemonUpdate::GitHistoryCapability(caps.git_history));
                let _ = upd_tx.send(DaemonUpdate::SessionList(sessions));

                let disconnected = run_connected_session(
                    &client,
                    caps,
                    &mut current_theme,
                    &mut events,
                    &mut cmd_rx,
                    &upd_tx,
                    &mut machine,
                )
                .await;
                client.close();
                if machine.quitting {
                    break;
                }
                match machine.on_disconnect(disconnected) {
                    ConnectAction::WaitReconnect => {
                        if let ConnectionState::Reconnecting(ref msg) = machine.state {
                            let _ = upd_tx.send(DaemonUpdate::Reconnecting(msg.clone()));
                        }
                        if wait_reconnect_or_command(&mut cmd_rx, &upd_tx, &mut current_theme).await
                        {
                            break;
                        }
                    }
                    ConnectAction::StopForLegacy => {
                        if wait_until_retry_or_close(
                            &data_dir,
                            &mut cmd_rx,
                            &upd_tx,
                            &mut machine,
                            &mut current_theme,
                        )
                        .await
                        {
                            break;
                        }
                    }
                    ConnectAction::SpawnAndReconnect | ConnectAction::Idle => {}
                }
            }
            Err(outcome) => {
                let action = machine.on_connect_outcome(outcome);
                match (&machine.state, action) {
                    (ConnectionState::LegacyDaemon(msg), ConnectAction::StopForLegacy) => {
                        let _ = upd_tx.send(DaemonUpdate::LegacyDaemon(msg.clone()));
                        if wait_until_retry_or_close(
                            &data_dir,
                            &mut cmd_rx,
                            &upd_tx,
                            &mut machine,
                            &mut current_theme,
                        )
                        .await
                        {
                            break;
                        }
                    }
                    (ConnectionState::Reconnecting(msg), ConnectAction::SpawnAndReconnect) => {
                        if let Err(spawn_err) = spawn_local_daemon(&data_dir) {
                            let _ = upd_tx.send(DaemonUpdate::Reconnecting(spawn_err));
                        } else {
                            let _ = upd_tx.send(DaemonUpdate::Reconnecting(msg.clone()));
                        }
                        if wait_reconnect_or_command(&mut cmd_rx, &upd_tx, &mut current_theme).await
                        {
                            break;
                        }
                    }
                    (ConnectionState::Reconnecting(msg), _) => {
                        let _ = upd_tx.send(DaemonUpdate::Reconnecting(msg.clone()));
                        if wait_reconnect_or_command(&mut cmd_rx, &upd_tx, &mut current_theme).await
                        {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
    }
}

async fn run_connected_session(
    client: &AsyncClient,
    caps: HandshakeCaps,
    current_theme: &mut tarmac_proto::TerminalTheme,
    events: &mut mpsc::UnboundedReceiver<ServerEvent>,
    cmd_rx: &mut mpsc::UnboundedReceiver<DaemonCommand>,
    upd_tx: &mpsc::UnboundedSender<DaemonUpdate>,
    machine: &mut ConnectionMachine,
) -> String {
    loop {
        if client.is_closed() {
            return "会话连接已断开，正在重连".to_owned();
        }
        tokio::select! {
            maybe_ev = events.recv() => {
                match maybe_ev {
                    Some(ev) => { let _ = upd_tx.send(DaemonUpdate::ServerEvent(ev)); }
                    None => return "会话连接已断开，正在重连".to_owned(),
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    machine.commit_quit();
                    return String::new();
                };
                match cmd {
                    DaemonCommand::CreateSession { cwd } => {
                        create_session_rpc(client, upd_tx, default_create_options(cwd)).await;
                    }
                    DaemonCommand::CreateWith { options } => {
                        create_session_rpc(client, upd_tx, options).await;
                    }
                    DaemonCommand::CloseSession { session_id, instance_id } => {
                        if let Err(err) = client.request(Request::Close { session_id, instance_id }, CONNECT_TIMEOUT).await {
                            let _ = upd_tx.send(DaemonUpdate::RequestError(err.to_string()));
                        }
                    }
                    DaemonCommand::Attach { session_id, instance_id, if_free } => {
                        match client.request(Request::Attach { session_id: session_id.clone(), instance_id: instance_id.clone(), if_free: if_free.then_some(true) }, Duration::from_secs(5)).await {
                            Ok(val) => match result_as::<SessionInfo>(val) {
                                Ok(info) => { let _ = upd_tx.send(DaemonUpdate::ServerEvent(ServerEvent::Info { session: Box::new(info) })); }
                                Err(err) => {
                                    let _ = upd_tx.send(DaemonUpdate::AttachFailed { session_id, instance_id, error: err.to_string() });
                                }
                            },
                            Err(ClientError::Daemon(msg)) if msg == SESSION_BUSY => {
                                let _ = upd_tx.send(DaemonUpdate::AttachBusy { session_id, instance_id });
                            }
                            Err(err) => {
                                let _ = upd_tx.send(DaemonUpdate::AttachFailed { session_id, instance_id, error: err.to_string() });
                            }
                        }
                    }
                    DaemonCommand::Ack { session_id, instance_id, seq } => {
                        let _ = client.request(Request::Ack { session_id, instance_id, seq }, CONNECT_TIMEOUT).await;
                    }
                    DaemonCommand::Input { session_id, instance_id, data, binary } => {
                        let _ = client.request(Request::Input { session_id, instance_id, data, binary: binary.then_some(true) }, CONNECT_TIMEOUT).await;
                    }
                    DaemonCommand::Resize { session_id, instance_id, cols, rows } => {
                        let _ = client.request(Request::Resize { session_id, instance_id, cols, rows }, CONNECT_TIMEOUT).await;
                    }
                    DaemonCommand::Read { session_id, instance_id, seq } => {
                        let _ = client.request(Request::Read { session_id, instance_id, seq }, CONNECT_TIMEOUT).await;
                    }
                    DaemonCommand::Workspace { paths } => {
                        if let Ok(val) = client.request(Request::Workspace { paths }, Duration::from_secs(5)).await
                            && let Ok(facts) = result_as::<Vec<DirectoryFacts>>(val)
                        {
                            let _ = upd_tx.send(DaemonUpdate::WorkspaceFacts(facts));
                        }
                    }
                    DaemonCommand::System => {
                        if let Ok(val) = client.request(Request::System, Duration::from_secs(2)).await
                            && let Ok(sample) = result_as::<SystemSample>(val)
                        {
                            let _ = upd_tx.send(DaemonUpdate::SystemSample(sample));
                        }
                    }
                    DaemonCommand::File { ticket, request } => {
                        // Runs beside the command loop so a slow request never delays terminal input.
                        let file_client = client.clone();
                        let file_tx = upd_tx.clone();
                        tokio::spawn(async move {
                            let result = file_client
                                .request(request, FILE_REQUEST_TIMEOUT)
                                .await
                                .map_err(FileError::from);
                            let _ = file_tx.send(DaemonUpdate::FileResult { ticket, result });
                        });
                    }
                    DaemonCommand::GitHistory { ticket, request } => {
                        let git_client = client.clone();
                        let git_tx = upd_tx.clone();
                        let git_history_supported = caps.git_history;
                        tokio::spawn(async move {
                            let result = if git_history_supported {
                                git_client
                                    .request(request, FILE_REQUEST_TIMEOUT)
                                    .await
                                    .map_err(FileError::from)
                            } else {
                                Err(FileError::new(
                                    "unsupported",
                                    "当前本机 daemon 不支持只读 Git 历史，请升级并重启 daemon",
                                ))
                            };
                            let _ = git_tx.send(DaemonUpdate::GitHistoryResult { ticket, result });
                        });
                    }
                    DaemonCommand::UsageRequest { ticket, request } => {
                        let usage_client = client.clone();
                        let usage_tx = upd_tx.clone();
                        let usage_supported = caps.usage;
                        tokio::spawn(async move {
                            let result = if usage_supported {
                                usage_client.request(request, CONNECT_TIMEOUT).await
                            } else {
                                Err(ClientError::Daemon("不支持用量统计".to_owned()))
                            };
                            let _ = usage_tx.send(DaemonUpdate::UsageResult { ticket, result });
                        });
                    }
                    DaemonCommand::SetTheme(theme) => {
                        *current_theme = theme;
                        if caps.terminal_theme {
                            let _ = client
                                .request(Request::SetTheme { theme }, CONNECT_TIMEOUT)
                                .await;
                        }
                    }
                    DaemonCommand::ShutdownLegacy => {}
                    DaemonCommand::RequestExit => {
                        let mut conn = AsyncExitConn { client };
                        match conn.request_desktop_exit(false).await {
                            Ok(DesktopExitResult::Detached) => {
                                machine.commit_quit();
                                let _ = upd_tx.send(DaemonUpdate::QuitApp);
                                return String::new();
                            }
                            Ok(DesktopExitResult::Shutdown) => {
                                machine.commit_quit();
                                let _ = conn.wait_for_disconnect().await;
                                let _ = upd_tx.send(DaemonUpdate::QuitApp);
                                return String::new();
                            }
                            Ok(DesktopExitResult::ConfirmationRequired) => {
                                let _ = upd_tx.send(DaemonUpdate::PromptExitSessions);
                            }
                            Err(err) => {
                                let _ = upd_tx.send(DaemonUpdate::PromptExitUnavailable(err));
                            }
                        }
                    }
                    DaemonCommand::ConfirmExitSessions => {
                        let mut conn = AsyncExitConn { client };
                        match conn.request_desktop_exit(true).await {
                            Ok(DesktopExitResult::Detached) => {
                                machine.commit_quit();
                                let _ = upd_tx.send(DaemonUpdate::QuitApp);
                                return String::new();
                            }
                            Ok(DesktopExitResult::Shutdown) => {
                                machine.commit_quit();
                                let _ = conn.wait_for_disconnect().await;
                                let _ = upd_tx.send(DaemonUpdate::QuitApp);
                                return String::new();
                            }
                            Ok(DesktopExitResult::ConfirmationRequired) => {
                                let _ = upd_tx.send(DaemonUpdate::PromptExitUnavailable("daemon returned confirmation-required twice".to_owned()));
                            }
                            Err(err) => {
                                let _ = upd_tx.send(DaemonUpdate::PromptExitUnavailable(err));
                            }
                        }
                    }
                    DaemonCommand::ConfirmQuitAppOnly => {
                        machine.commit_quit();
                        let _ = upd_tx.send(DaemonUpdate::QuitApp);
                        return String::new();
                    }
                    DaemonCommand::CancelExit => {
                        machine.cancel_quit();
                        let _ = upd_tx.send(DaemonUpdate::ExitCancelled);
                    }
                    DaemonCommand::RetryConnect => {}
                }
            }
        }
    }
}

/// Returns `true` when the bridge should exit completely (quitting).
async fn wait_reconnect_or_command(
    cmd_rx: &mut mpsc::UnboundedReceiver<DaemonCommand>,
    upd_tx: &mpsc::UnboundedSender<DaemonUpdate>,
    current_theme: &mut tarmac_proto::TerminalTheme,
) -> bool {
    let sleep = tokio::time::sleep(RECONNECT_DELAY);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            () = &mut sleep => return false,
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    None => return true,
                    Some(DaemonCommand::SetTheme(theme)) => {
                        *current_theme = theme;
                    }
                    Some(DaemonCommand::RequestExit) => {
                        let _ = upd_tx.send(DaemonUpdate::PromptExitUnavailable("daemon 未连接".to_owned()));
                    }
                    Some(DaemonCommand::ConfirmQuitAppOnly | DaemonCommand::ConfirmExitSessions) => {
                        let _ = upd_tx.send(DaemonUpdate::QuitApp);
                        return true;
                    }
                    Some(DaemonCommand::CancelExit) => {
                        let _ = upd_tx.send(DaemonUpdate::ExitCancelled);
                    }
                    Some(DaemonCommand::RetryConnect) => return false,
                    Some(DaemonCommand::File { ticket, .. }) => {
                        let _ = upd_tx.send(DaemonUpdate::FileResult { ticket, result: Err(FileError::disconnected()) });
                    }
                    Some(DaemonCommand::GitHistory { ticket, .. }) => {
                        let _ = upd_tx.send(DaemonUpdate::GitHistoryResult { ticket, result: Err(FileError::disconnected()) });
                    }
                    Some(_) => {}
                }
            }
        }
    }
}

/// Sends a single `shutdown` request in the older daemon's protocol (`version`: 3 or 4) after
/// explicit user confirmation on the legacy prompt.
async fn shutdown_legacy_daemon(data_dir: &Path, version: u64) -> Result<(), String> {
    let endpoint = endpoint_path(
        &data_dir.to_string_lossy(),
        Platform::current(),
        &tarmac_sys::env::current_user(),
    )
    .map_err(|e| e.to_string())?;
    let mut stream = tokio::time::timeout(CONNECT_TIMEOUT, connect(&endpoint))
        .await
        .map_err(|_| "连接旧版 daemon 超时".to_owned())?
        .map_err(|e| e.to_string())?;
    if token_required(Platform::current())
        && let Some(token) = read_token(data_dir)
    {
        let auth = serde_json::json!({ "v": version, "id": "0", "type": "auth", "token": token });
        let line = format!("{auth}\n");
        stream
            .write_all(line.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
    }
    let shutdown = serde_json::json!({ "v": version, "id": "1", "type": "shutdown" });
    stream
        .write_all(format!("{shutdown}\n").as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let _ = stream.flush().await;
    let mut drain = [0u8; 256];
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut drain)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

/// Builds `CreateOptions` for a local shell session using `tarmac_sys::shell::default_shell()`.
fn default_create_options(cwd: String) -> tarmac_proto::CreateOptions {
    let shell = tarmac_sys::shell::default_shell();
    tarmac_proto::CreateOptions {
        command: shell.command,
        args: shell.args,
        cwd,
        cols: 100,
        rows: 30,
        env: None,
        provider: None,
        origin: None,
    }
}

/// While waiting for user action on legacy v3 prompt, hold reconnection until `RetryConnect`,
/// `ShutdownLegacy`, or exit.
async fn create_session_rpc(
    client: &AsyncClient,
    upd_tx: &mpsc::UnboundedSender<DaemonUpdate>,
    options: tarmac_proto::CreateOptions,
) {
    match client
        .request(Request::Create { options }, Duration::from_secs(8))
        .await
    {
        Ok(val) => match result_as::<SessionInfo>(val) {
            Ok(info) => {
                let _ = upd_tx.send(DaemonUpdate::SessionCreated(Box::new(info)));
            }
            Err(err) => {
                let _ = upd_tx.send(DaemonUpdate::RequestError(err.to_string()));
            }
        },
        Err(err) => {
            let _ = upd_tx.send(DaemonUpdate::RequestError(err.to_string()));
        }
    }
}

async fn wait_until_retry_or_close(
    data_dir: &Path,
    cmd_rx: &mut mpsc::UnboundedReceiver<DaemonCommand>,
    upd_tx: &mpsc::UnboundedSender<DaemonUpdate>,
    machine: &mut ConnectionMachine,
    current_theme: &mut tarmac_proto::TerminalTheme,
) -> bool {
    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            DaemonCommand::SetTheme(theme) => {
                *current_theme = theme;
            }
            DaemonCommand::RequestExit
            | DaemonCommand::ConfirmQuitAppOnly
            | DaemonCommand::ConfirmExitSessions => {
                machine.commit_quit();
                let _ = upd_tx.send(DaemonUpdate::QuitApp);
                return true;
            }
            DaemonCommand::CancelExit => {
                let _ = upd_tx.send(DaemonUpdate::ExitCancelled);
            }
            DaemonCommand::ShutdownLegacy => {
                if let Err(err) = shutdown_legacy_daemon(data_dir, machine.legacy_version).await {
                    let _ = upd_tx.send(DaemonUpdate::RequestError(err));
                }
                machine.state = ConnectionState::Connecting;
                machine.daemon_spawned = false;
                let _ = upd_tx.send(DaemonUpdate::Connecting);
                return false;
            }
            DaemonCommand::RetryConnect => {
                machine.state = ConnectionState::Connecting;
                machine.daemon_spawned = false;
                let _ = upd_tx.send(DaemonUpdate::Connecting);
                return false;
            }
            DaemonCommand::File { ticket, .. } => {
                let _ = upd_tx.send(DaemonUpdate::FileResult {
                    ticket,
                    result: Err(FileError::disconnected()),
                });
            }
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tarmac_proto::{FrameDecoder, RequestFrame, ResultFrame, ServerFrame, encode_frame};
    use tarmac_sys::transport::LocalListener;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct MockExitConn {
        replies: VecDeque<Result<DesktopExitResult, String>>,
        trace: Arc<Mutex<Vec<String>>>,
    }

    impl DesktopExitConnection for MockExitConn {
        async fn request_desktop_exit(
            &mut self,
            confirmed: bool,
        ) -> Result<DesktopExitResult, String> {
            self.trace.lock().unwrap().push(if confirmed {
                "exit:confirmed".to_owned()
            } else {
                "exit".to_owned()
            });
            self.replies
                .pop_front()
                .unwrap_or_else(|| Err("empty".to_owned()))
        }

        async fn wait_for_disconnect(&mut self) -> Result<(), String> {
            self.trace.lock().unwrap().push("disconnected".to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelling_app_exit_leaves_desktop_registered_without_committing_shutdown() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mut conn = MockExitConn {
            replies: VecDeque::from([Ok(DesktopExitResult::ConfirmationRequired)]),
            trace: trace.clone(),
        };
        let committed = Arc::new(Mutex::new(false));
        let res = exit_desktop(
            &mut conn,
            || async { false },
            || *committed.lock().unwrap() = true,
        )
        .await;
        assert_eq!(res, Ok(false));
        assert!(!*committed.lock().unwrap());
        assert_eq!(*trace.lock().unwrap(), vec!["exit"]);
    }

    #[tokio::test]
    async fn confirmed_exit_disables_reconnect_before_awaiting_shutdown_while_other_windows_stay_independent()
     {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mut conn = MockExitConn {
            replies: VecDeque::from([
                Ok(DesktopExitResult::ConfirmationRequired),
                Ok(DesktopExitResult::Shutdown),
            ]),
            trace: trace.clone(),
        };
        let res = exit_desktop(
            &mut conn,
            || async { true },
            || trace.lock().unwrap().push("commit".to_owned()),
        )
        .await;
        assert_eq!(res, Ok(true));
        assert_eq!(
            *trace.lock().unwrap(),
            vec!["exit", "exit:confirmed", "commit", "disconnected"]
        );

        let shared_trace = Arc::new(Mutex::new(Vec::new()));
        let mut shared = MockExitConn {
            replies: VecDeque::from([Ok(DesktopExitResult::Detached)]),
            trace: shared_trace.clone(),
        };
        let res2 = exit_desktop(
            &mut shared,
            || async { panic!("another window remains") },
            || shared_trace.lock().unwrap().push("commit".to_owned()),
        )
        .await;
        assert_eq!(res2, Ok(true));
        assert_eq!(*shared_trace.lock().unwrap(), vec!["exit", "commit"]);
    }

    #[tokio::test]
    async fn invalid_exit_replies_never_commit_or_silently_close_the_app() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mut conn = MockExitConn {
            replies: VecDeque::from([
                Ok(DesktopExitResult::ConfirmationRequired),
                Ok(DesktopExitResult::ConfirmationRequired),
            ]),
            trace,
        };
        let committed = Arc::new(Mutex::new(false));
        let res = exit_desktop(
            &mut conn,
            || async { true },
            || *committed.lock().unwrap() = true,
        )
        .await;
        assert!(res.is_err());
        assert!(!*committed.lock().unwrap());
    }

    #[test]
    fn connection_machine_spawns_once_and_stops_for_legacy_daemon() {
        let mut m = ConnectionMachine::new();
        assert_eq!(
            m.on_connect_outcome(ConnectOutcome::Failed {
                message: "refused".to_owned(),
                should_spawn: true,
            }),
            ConnectAction::SpawnAndReconnect
        );
        assert!(m.daemon_spawned);
        assert_eq!(
            m.on_connect_outcome(ConnectOutcome::Failed {
                message: "refused".to_owned(),
                should_spawn: true,
            }),
            ConnectAction::WaitReconnect
        );
        assert_eq!(
            m.on_connect_outcome(ConnectOutcome::LegacyVersion {
                version: 4,
                message: "v4".to_owned()
            }),
            ConnectAction::StopForLegacy
        );
        assert_eq!(
            m.legacy_version, 4,
            "shutdown uses the old daemon's protocol"
        );
        assert_eq!(
            m.on_disconnect("eof".to_owned()),
            ConnectAction::StopForLegacy
        );
        m.commit_quit();
        assert_eq!(m.on_disconnect("eof".to_owned()), ConnectAction::Idle);
    }

    #[tokio::test]
    async fn daemon_bridge_detects_legacy_v3_and_does_not_overwrite_or_panic() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("d");
        std::fs::create_dir_all(&data_dir).unwrap();
        let addr = endpoint_path(
            &data_dir.to_string_lossy(),
            Platform::current(),
            &tarmac_sys::env::current_user(),
        )
        .unwrap();
        if tarmac_proto::token_required(Platform::current()) {
            tarmac_sys::files::write_token(&data_dir, &"0123456789abcdef".repeat(4)).unwrap();
        }
        let mut listener = LocalListener::bind(&addr).await.unwrap();
        let server = tokio::spawn(async move {
            if let Ok(mut stream) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"{\"v\":3,\"type\":\"result\",\"id\":\"1\",\"ok\":true,\"value\":[]}\n",
                    )
                    .await;
                let _ = stream.flush().await;
            }
        });

        let (bridge, mut upd_rx) = DaemonBridge::start(data_dir);
        let mut saw_legacy = false;
        while let Ok(Some(upd)) = tokio::time::timeout(Duration::from_secs(3), upd_rx.recv()).await
        {
            if matches!(upd, DaemonUpdate::LegacyDaemon(_)) {
                saw_legacy = true;
                bridge.send(DaemonCommand::ConfirmQuitAppOnly);
            } else if matches!(upd, DaemonUpdate::QuitApp) {
                break;
            }
        }
        let _ = server.await;
        assert!(saw_legacy);
    }

    #[tokio::test]
    async fn daemon_bridge_routes_supported_usage_requests() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("usage-daemon");
        std::fs::create_dir_all(&data_dir).unwrap();
        let addr = endpoint_path(
            &data_dir.to_string_lossy(),
            Platform::current(),
            &tarmac_sys::env::current_user(),
        )
        .unwrap();
        let tok = "0123456789abcdef".repeat(4);
        if tarmac_proto::token_required(Platform::current()) {
            tarmac_sys::files::write_token(&data_dir, &tok).unwrap();
        }
        let mut listener = LocalListener::bind(&addr).await.unwrap();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            let mut decoder = FrameDecoder::<RequestFrame>::new();
            let mut chunk = [0u8; 4096];
            loop {
                while let Some(frame) = decoder.next_frame() {
                    let req = frame.unwrap();
                    let (value, done) = match req.request {
                        Request::Auth { .. } => (Value::Null, false),
                        Request::List => (
                            serde_json::to_value(Vec::<SessionInfo>::new()).unwrap(),
                            false,
                        ),
                        Request::DesktopRegister { .. } => (
                            serde_json::json!({"desktops": 1, "usageStatsVersion": tarmac_proto::USAGE_STATS_VERSION}),
                            false,
                        ),
                        Request::UsageProjects { .. } => {
                            (serde_json::json!({"items": ["/workspace/a"]}), true)
                        }
                        _ => (Value::Null, false),
                    };
                    let line =
                        encode_frame(&ServerFrame::Result(ResultFrame::success(req.id, value)))
                            .unwrap();
                    stream.write_all(&line).await.unwrap();
                    stream.flush().await.unwrap();
                    if done {
                        return;
                    }
                }
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    return;
                }
                decoder.feed(&chunk[..n]);
            }
        });

        let (bridge, mut updates) = DaemonBridge::start(data_dir);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut supported = false;
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(DaemonUpdate::UsageCapability(value))) =
                tokio::time::timeout(Duration::from_secs(1), updates.recv()).await
            {
                supported = value;
                break;
            }
        }
        assert!(supported);
        bridge.send(DaemonCommand::UsageRequest {
            ticket: 12,
            request: Request::UsageProjects { after: None },
        });
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(DaemonUpdate::UsageResult { ticket: 12, result }) = updates.recv().await
                {
                    break result;
                }
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result["items"][0], "/workspace/a");
        drop(bridge);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn daemon_bridge_handshakes_and_completes_confirmed_exit() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("d2");
        std::fs::create_dir_all(&data_dir).unwrap();
        let addr = endpoint_path(
            &data_dir.to_string_lossy(),
            Platform::current(),
            &tarmac_sys::env::current_user(),
        )
        .unwrap();
        let tok = "0123456789abcdef".repeat(4);
        if tarmac_proto::token_required(Platform::current()) {
            tarmac_sys::files::write_token(&data_dir, &tok).unwrap();
        }
        let mut listener = LocalListener::bind(&addr).await.unwrap();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            let mut decoder = FrameDecoder::<RequestFrame>::new();
            let mut chunk = [0u8; 4096];
            loop {
                while let Some(frame) = decoder.next_frame() {
                    let req = frame.unwrap();
                    let val = match req.request {
                        Request::Auth { .. } => Value::Null,
                        Request::List => serde_json::to_value(Vec::<SessionInfo>::new()).unwrap(),
                        Request::DesktopRegister { .. } => {
                            serde_json::json!({ "desktops": 1 })
                        }
                        Request::DesktopExit { confirmed } => {
                            if confirmed == Some(true) {
                                let line = encode_frame(&ServerFrame::Result(
                                    ResultFrame::success(req.id, serde_json::json!("shutdown")),
                                ))
                                .unwrap();
                                let _ = stream.write_all(&line).await;
                                let _ = stream.flush().await;
                                return;
                            }
                            serde_json::json!("confirmation-required")
                        }
                        _ => Value::Null,
                    };
                    let line =
                        encode_frame(&ServerFrame::Result(ResultFrame::success(req.id, val)))
                            .unwrap();
                    stream.write_all(&line).await.unwrap();
                    stream.flush().await.unwrap();
                }
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                decoder.feed(&chunk[..n]);
            }
        });

        let (bridge, mut upd_rx) = DaemonBridge::start(data_dir);
        let mut got_connected = false;
        let mut legacy_usage_rejected = false;
        let mut prompted = false;
        let mut quit = false;
        while let Ok(Some(upd)) = tokio::time::timeout(Duration::from_secs(3), upd_rx.recv()).await
        {
            match upd {
                DaemonUpdate::Connected => got_connected = true,
                DaemonUpdate::SessionList(_) if got_connected => {
                    bridge.send(DaemonCommand::UsageRequest {
                        ticket: 55,
                        request: Request::UsageProjects { after: None },
                    });
                }
                DaemonUpdate::UsageCapability(false) => {}
                DaemonUpdate::UsageResult { ticket: 55, result } => {
                    legacy_usage_rejected = matches!(result, Err(ClientError::Daemon(message)) if message == "不支持用量统计");
                    bridge.send(DaemonCommand::RequestExit);
                }
                DaemonUpdate::PromptExitSessions => {
                    prompted = true;
                    bridge.send(DaemonCommand::ConfirmExitSessions);
                }
                DaemonUpdate::QuitApp => {
                    quit = true;
                    break;
                }
                _ => {}
            }
        }
        server.await.unwrap();
        assert!(got_connected && legacy_usage_rejected && prompted && quit);
    }

    #[test]
    fn default_create_options_uses_nonempty_default_shell_and_valid_size() {
        let shell = tarmac_sys::shell::default_shell();
        let options = default_create_options("/tmp".to_owned());
        assert!(!options.command.is_empty());
        assert_eq!(options.command, shell.command);
        assert_eq!(options.args, shell.args);
        assert_eq!(options.cwd, "/tmp");
        assert!(tarmac_proto::valid_size(options.cols, options.rows));
    }
}
