//! System `ssh` transport running remote `tarmac bridge`, BridgeHeader handshake parsing,
//! failure classification, and `until_ready` daemon readiness loop (`docs/app-remote-spec.md`).

use std::pin::Pin;
use std::process::Stdio;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tarmac_proto::{
    AsyncClient, ClientError, DAEMON_INITIALIZING, PROTOCOL_VERSION, Request, result_as,
};
use tarmac_sys::process::background_command;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader, ReadBuf};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::mpsc;

use super::config::{HostDraft, SshFiles, ssh_args};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const SESSION_LIST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeShell {
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeHeader {
    pub tarmac_bridge: u32,
    pub version: String,
    pub protocol: u64,
    pub daemon: String,
    pub shell: BridgeShell,
    pub home: String,
    pub hostname: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Unreachable,
    HostKey,
    Auth,
    Missing,
    Version,
    LegacyDaemon,
    Bridge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFailure {
    pub kind: FailureKind,
    pub message: String,
    pub remote_version: Option<String>,
}

impl RemoteFailure {
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            remote_version: None,
        }
    }

    pub fn with_version(
        kind: FailureKind,
        message: impl Into<String>,
        remote_version: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            remote_version: Some(remote_version.into()),
        }
    }
}

impl std::fmt::Display for RemoteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone)]
pub struct ConnectOptions {
    pub version: String,
    pub ssh: String,
    pub files: Option<SshFiles>,
    pub header_timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            ssh: "ssh".to_owned(),
            files: Some(SshFiles::default_user()),
            header_timeout: Duration::from_secs(15),
        }
    }
}

pub fn classify_exit(code: Option<i32>, stderr: &str) -> RemoteFailure {
    let text = stderr.trim();
    let last = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "ssh 退出码 {}",
                code.map(|c| c.to_string()).unwrap_or_else(|| "未知".into())
            )
        });
    let lower = text.to_ascii_lowercase();

    if lower.contains("host key verification failed")
        || text.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || (lower.contains("no ") && lower.contains("host key is known"))
    {
        let msg = if text.contains("CHANGED") {
            "主机指纹与已保存的不一致"
        } else {
            "还没有保存这台主机的指纹"
        };
        return RemoteFailure::new(FailureKind::HostKey, msg);
    }
    if lower.contains("permission denied")
        || lower.contains("too many authentication failures")
        || lower.contains("no mutual signature")
    {
        return RemoteFailure::new(
            FailureKind::Auth,
            "密钥登录被拒绝：这台主机还不接受 Tarmac 的密钥",
        );
    }
    if lower.contains("could not resolve hostname")
        || lower.contains("connection refused")
        || lower.contains("timed out")
        || lower.contains("no route to host")
        || lower.contains("network is unreachable")
        || lower.contains("connection closed by")
        || lower.contains("kex_exchange")
    {
        return RemoteFailure::new(FailureKind::Unreachable, format!("无法连接：{last}"));
    }
    if code == Some(127)
        || lower.contains("command not found")
        || lower.contains("no such file or directory")
        || lower.contains("not found")
    {
        return RemoteFailure::new(
            FailureKind::Missing,
            "这台主机上没有找到同版本 Tarmac：可直接点击自动推送安装，或在「远端命令」中填写实际位置",
        );
    }
    RemoteFailure::new(FailureKind::Bridge, format!("远端 bridge 失败：{last}"))
}

pub fn parse_header(line: &str) -> Result<BridgeHeader, String> {
    let header: BridgeHeader =
        serde_json::from_str(line).map_err(|_| "远端 bridge 输出无效".to_owned())?;
    if header.tarmac_bridge != 1
        || header.version.is_empty()
        || !matches!(header.daemon.as_str(), "running" | "started")
    {
        return Err("远端 bridge 输出无效".to_owned());
    }
    Ok(header)
}

/// Async read wrapper prepending any buffered bytes that arrived right after the header newline.
struct PrefixedStdout {
    prefix: Vec<u8>,
    offset: usize,
    stdout: ChildStdout,
}

impl AsyncRead for PrefixedStdout {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.offset < self.prefix.len() {
            let remaining = &self.prefix[self.offset..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            self.offset += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

pub struct RemoteConnection {
    pub client: AsyncClient,
    pub events: mpsc::UnboundedReceiver<tarmac_proto::ServerEvent>,
    pub header: BridgeHeader,
    child: Child,
}

impl RemoteConnection {
    pub async fn close(&mut self) {
        self.client.close();
        let _ = self.child.kill().await;
    }
}

impl Drop for RemoteConnection {
    fn drop(&mut self) {
        self.client.close();
    }
}

pub async fn connect_remote(
    host: &HostDraft,
    options: &ConnectOptions,
) -> Result<RemoteConnection, RemoteFailure> {
    let args = ssh_args(host, &options.version, options.files.as_ref(), None);
    let mut std_cmd = background_command(&options.ssh);
    std_cmd
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = Command::from(std_cmd)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| RemoteFailure::new(FailureKind::Unreachable, format!("无法运行 ssh：{e}")))?;

    let child_in = child
        .stdin
        .take()
        .ok_or_else(|| RemoteFailure::new(FailureKind::Bridge, "ssh stdin 不可用"))?;
    let child_out = child
        .stdout
        .take()
        .ok_or_else(|| RemoteFailure::new(FailureKind::Bridge, "ssh stdout 不可用"))?;
    let mut child_err = child
        .stderr
        .take()
        .ok_or_else(|| RemoteFailure::new(FailureKind::Bridge, "ssh stderr 不可用"))?;

    let err_task = tokio::spawn(async move {
        let mut collected = Vec::new();
        let mut buf = [0u8; 2048];
        while let Ok(n) = child_err.read(&mut buf).await {
            if n == 0 {
                break;
            }
            collected.extend_from_slice(&buf[..n]);
            if collected.len() > 8192 {
                let drop_n = collected.len() - 8192;
                collected.drain(..drop_n);
            }
        }
        String::from_utf8_lossy(&collected).into_owned()
    });

    let mut reader = BufReader::new(child_out);
    let mut raw_line = Vec::new();
    let header_read = tokio::time::timeout(options.header_timeout, async {
        loop {
            let chunk = reader.fill_buf().await.map_err(|e| {
                RemoteFailure::new(FailureKind::Bridge, format!("读取 bridge 失败：{e}"))
            })?;
            if chunk.is_empty() {
                return Err(RemoteFailure::new(FailureKind::Bridge, "EOF"));
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                raw_line.extend_from_slice(&chunk[..pos]);
                reader.consume(pos + 1);
                if raw_line.len() > MAX_HEADER_BYTES {
                    return Err(RemoteFailure::new(
                        FailureKind::Bridge,
                        "远端 bridge 输出无效",
                    ));
                }
                return Ok(());
            }
            let len = chunk.len();
            if raw_line.len() + len > MAX_HEADER_BYTES {
                return Err(RemoteFailure::new(
                    FailureKind::Bridge,
                    "远端 bridge 输出无效",
                ));
            }
            raw_line.extend_from_slice(chunk);
            reader.consume(len);
        }
    })
    .await;

    match header_read {
        Err(_) => {
            let _ = child.kill().await;
            return Err(RemoteFailure::new(
                FailureKind::Unreachable,
                "连接超时：远端没有在 15 秒内应答",
            ));
        }
        Ok(Err(early)) if early.message == "EOF" => {
            let status = child.wait().await.ok().and_then(|s| s.code());
            let stderr = err_task.await.unwrap_or_default();
            return Err(classify_exit(status, &stderr));
        }
        Ok(Err(other)) => {
            let _ = child.kill().await;
            return Err(other);
        }
        Ok(Ok(())) => {}
    }

    let header_str = String::from_utf8(raw_line)
        .map_err(|_| RemoteFailure::new(FailureKind::Bridge, "远端 bridge 输出无效"))?;
    let header = match parse_header(header_str.trim_end_matches('\r')) {
        Ok(h) => h,
        Err(msg) => {
            let _ = child.kill().await;
            return Err(RemoteFailure::new(FailureKind::Bridge, msg));
        }
    };

    if tarmac_proto::is_legacy_protocol(header.protocol) {
        let _ = child.kill().await;
        return Err(RemoteFailure::with_version(
            FailureKind::LegacyDaemon,
            format!(
                "远端主机运行旧版协议 v{}（当前需要 v{}），请先选择结束旧会话或退出继续使用旧版",
                header.protocol, PROTOCOL_VERSION
            ),
            header.version,
        ));
    }

    if header.version != options.version || header.protocol != PROTOCOL_VERSION {
        let _ = child.kill().await;
        return Err(RemoteFailure::with_version(
            FailureKind::Version,
            format!(
                "两端版本不一致：本机 Tarmac {}（协议 v{}），这台主机 {}（协议 v{}）",
                options.version, PROTOCOL_VERSION, header.version, header.protocol
            ),
            header.version,
        ));
    }

    let prefix = reader.buffer().to_vec();
    let stdout = reader.into_inner();
    let prefixed = PrefixedStdout {
        prefix,
        offset: 0,
        stdout,
    };

    let (client, driver, events) = AsyncClient::new(prefixed, child_in);
    tokio::spawn(async move {
        let _ = driver.run().await;
    });

    Ok(RemoteConnection {
        client,
        events,
        header,
        child,
    })
}

pub async fn until_ready(
    client: &AsyncClient,
) -> Result<Vec<tarmac_proto::SessionInfo>, RemoteFailure> {
    let deadline = Instant::now() + SESSION_LIST_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match client.request(Request::List, remaining).await {
            Ok(val) => {
                return result_as::<Vec<tarmac_proto::SessionInfo>>(val)
                    .map_err(|e| RemoteFailure::new(FailureKind::Bridge, e.to_string()));
            }
            Err(err) if err.is_legacy_daemon() => {
                return Err(RemoteFailure::new(
                    FailureKind::LegacyDaemon,
                    "检测到远端旧版 Tarmac daemon（协议 v3），需要确认升级",
                ));
            }
            Err(ClientError::Daemon(msg)) if msg == DAEMON_INITIALIZING => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                tokio::time::sleep(Duration::from_millis(100).min(remaining)).await;
            }
            Err(ClientError::Timeout | ClientError::TimeoutBeforeSend) => break,
            Err(err) => {
                return Err(RemoteFailure::new(
                    FailureKind::Bridge,
                    format!("读取远程会话列表失败：{err}"),
                ));
            }
        }
    }
    Err(RemoteFailure::new(
        FailureKind::Bridge,
        "读取远程会话列表超时",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn startup_accepts_a_slow_session_list() {
        let (stream, peer) = tokio::io::duplex(1024);
        let (read, write) = tokio::io::split(stream);
        let (client, driver, _events) = AsyncClient::new(read, write);
        tokio::spawn(driver.run());
        let server = tokio::spawn(async move {
            let mut peer = BufReader::new(peer);
            let mut line = String::new();
            peer.read_line(&mut line).await.unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["type"], "list");
            tokio::time::sleep(Duration::from_secs(3)).await;
            let reply = serde_json::json!({
                "v": PROTOCOL_VERSION,
                "type": "result",
                "id": request["id"],
                "ok": true,
                "value": [],
            });
            peer.write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        });

        let sessions = until_ready(&client).await.unwrap();
        assert!(sessions.is_empty());
        server.await.unwrap();
    }

    #[test]
    fn classifies_ssh_exit_codes_and_stderr() {
        assert_eq!(
            classify_exit(Some(255), "dev@ws: Permission denied (publickey,password).").kind,
            FailureKind::Auth
        );
        assert_eq!(
            classify_exit(Some(255), "Host key verification failed.").kind,
            FailureKind::HostKey
        );
        assert_eq!(
            classify_exit(
                Some(255),
                "ssh: connect to host ws port 22: Connection refused"
            )
            .kind,
            FailureKind::Unreachable
        );
        assert_eq!(
            classify_exit(
                Some(255),
                "ssh: Could not resolve hostname ws: Name or service not known"
            )
            .kind,
            FailureKind::Unreachable
        );
        assert_eq!(
            classify_exit(
                Some(127),
                "sh: 1: /home/dev/.local/share/tarmac/0.3.0/tarmac: not found"
            )
            .kind,
            FailureKind::Missing
        );
        assert_eq!(
            classify_exit(Some(1), "daemon did not start").kind,
            FailureKind::Bridge
        );
    }
}
