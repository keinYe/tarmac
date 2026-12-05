//! First-time password onboarding with `russh`: host key probing, `tarmac_known_hosts`
//! verification, `tarmac_ed25519` key generation, `authorized_keys` deploy/revoke
//! (`docs/app-remote-spec.md` & `apps/desktop/src/first-connect.ts`).

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use russh::keys::{
    PrivateKey, PublicKeyBase64, PublicKeyOrCertificate, decode_secret_key, ssh_key,
};
use russh::{ChannelMsg, Disconnect, client};
use sha2::{Digest, Sha256};
use tarmac_sys::env::current_user;
use tarmac_sys::files::{create_new_private, create_private_dir_all, sync_directory};
use tarmac_sys::process::background_command;
use tokio::process::Command;

use super::bridge::classify_exit;
use super::config::{HostDraft, SshFiles, ssh_args};
use super::ssh_alias::resolve_ssh_target;

pub const KEY_COMMENT: &str = "tarmac-app";
const FIRST_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyInfo {
    pub key_type: String,
    pub blob: Vec<u8>,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeStatus {
    Unknown,
    Match,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub key: HostKeyInfo,
    pub status: ProbeStatus,
    pub previous: Vec<String>,
}

pub fn fingerprint_of(blob: &[u8]) -> String {
    let digest = Sha256::digest(blob);
    format!("SHA256:{}", STANDARD_NO_PAD.encode(digest))
}

fn host_key_from_blob(blob: Vec<u8>) -> Option<HostKeyInfo> {
    if blob.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    let type_bytes = blob.get(4..4 + len)?;
    let key_type = String::from_utf8(type_bytes.to_vec()).ok()?;
    let fingerprint = fingerprint_of(&blob);
    Some(HostKeyInfo {
        key_type,
        blob,
        fingerprint,
    })
}

pub fn known_name(address: &str, port: Option<u16>) -> String {
    match port {
        Some(p) if p != 22 => format!("[{address}]:{p}"),
        _ => address.to_owned(),
    }
}

fn read_lines(file: &Path) -> Result<Vec<String>, String> {
    match fs::read_to_string(file) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!("读取主机指纹文件失败：{err}")),
    }
}

/// Reads plain `known_hosts` lines matching `name`; hashed (`|1|`) and `@marker` lines are left to `ssh`.
pub fn known_keys(file: &Path, name: &str) -> Result<Vec<HostKeyInfo>, String> {
    let mut out = Vec::new();
    for raw in read_lines(file)? {
        let trimmed = raw.trim();
        let mut parts = trimmed.split_whitespace();
        let (Some(names), Some(ktype), Some(data)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if names.starts_with('#') || names.starts_with('@') {
            continue;
        }
        if !names.split(',').any(|entry| entry == name) {
            continue;
        }
        let Ok(blob) = STANDARD.decode(data.as_bytes()) else {
            continue;
        };
        if let Some(info) = host_key_from_blob(blob)
            && info.key_type == ktype
        {
            out.push(info);
        }
    }
    Ok(out)
}

fn replace_private_file(file: &Path, content: &str) -> Result<(), String> {
    let parent = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "无效的文件路径".to_owned())?;
    create_private_dir_all(parent).map_err(|e| format!("创建 SSH 目录失败：{e}"))?;
    let tmp = parent.join(format!(
        ".tarmac-ssh-{}-{}.tmp",
        file.file_name().and_then(|n| n.to_str()).unwrap_or("tmp"),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    let res = (|| -> std::io::Result<()> {
        let mut f = create_new_private(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, file)?;
        sync_directory(parent)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(|e| format!("写入文件失败：{e}"))
}

fn is_valid_tarmac_public_line(line: &str) -> bool {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() != 3 || parts[0] != "ssh-ed25519" {
        return false;
    }
    if parts[1].is_empty()
        || !parts[1]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return false;
    }
    let comment = parts[2];
    if comment == KEY_COMMENT {
        return true;
    }
    if let Some(machine) = comment.strip_prefix("tarmac-app@") {
        return !machine.is_empty()
            && machine
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    }
    false
}

fn key_of_line(line: &str) -> Result<String, String> {
    if !is_valid_tarmac_public_line(line) {
        return Err("无效的 Tarmac 公钥格式".to_owned());
    }
    let mut parts = line.split_whitespace();
    let ktype = parts.next().unwrap_or_default();
    let blob = parts.next().unwrap_or_default();
    Ok(format!("{ktype} {blob}"))
}

pub fn authorized_line(line: &str) -> Result<String, String> {
    Ok(format!("{} {KEY_COMMENT}", key_of_line(line)?))
}

/// Generates `~/.ssh/tarmac_ed25519` once without overwriting an existing key; derives `.pub` if missing.
pub fn ensure_key(files: &SshFiles) -> Result<String, String> {
    let private_pem = match fs::read_to_string(&files.key) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(format!("读取私钥失败：{err}")),
    };

    if let Some(pem) = private_pem {
        let saved = read_lines(&files.public_key)?
            .into_iter()
            .map(|l| l.trim().to_owned())
            .find(|l| !l.is_empty());
        if let Some(line) = saved {
            if !is_valid_tarmac_public_line(&line) {
                return Err(format!(
                    "{} 不是 Tarmac 生成的公钥",
                    files.public_key.display()
                ));
            }
            return Ok(line);
        }
        let parsed = decode_secret_key(&pem, None)
            .map_err(|_| format!("{} 不是可用的 ed25519 私钥", files.key.display()))?;
        let line = format!(
            "ssh-ed25519 {} {KEY_COMMENT}",
            parsed.public_key().public_key_base64()
        );
        replace_private_file(&files.public_key, &format!("{line}\n"))?;
        return Ok(line);
    }

    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| format!("生成 SSH 密钥失败：{e}"))?;
    let keypair = ssh_key::private::Ed25519Keypair::from_seed(&seed);
    let private = PrivateKey::new(ssh_key::private::KeypairData::Ed25519(keypair), KEY_COMMENT)
        .map_err(|e| format!("构造 SSH 私钥失败：{e}"))?;
    let pem = private
        .to_openssh(ssh_key::LineEnding::LF)
        .map_err(|e| format!("编码 SSH 私钥失败：{e}"))?;
    let pub_line = format!(
        "ssh-ed25519 {} {KEY_COMMENT}",
        private.public_key().public_key_base64()
    );

    let key_parent = files
        .key
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "无效的 SSH 密钥路径".to_owned())?;
    create_private_dir_all(key_parent).map_err(|e| format!("创建 SSH 目录失败：{e}"))?;
    let mut key_file =
        create_new_private(&files.key).map_err(|e| format!("保存 SSH 私钥失败：{e}"))?;
    key_file
        .write_all(pem.as_bytes())
        .and_then(|_| key_file.sync_all())
        .map_err(|e| format!("写入 SSH 私钥失败：{e}"))?;
    sync_directory(key_parent).map_err(|e| format!("同步 SSH 目录失败：{e}"))?;

    replace_private_file(&files.public_key, &format!("{pub_line}\n"))?;
    Ok(pub_line)
}

pub fn public_key_line(files: &SshFiles) -> Result<Option<String>, String> {
    let saved = read_lines(&files.public_key)?
        .into_iter()
        .map(|l| l.trim().to_owned())
        .find(|l| !l.is_empty());
    Ok(saved.filter(|l| is_valid_tarmac_public_line(l)))
}

fn drop_own_lines_script() -> Vec<String> {
    vec![
        "umask 077".to_owned(),
        "tmp=\"$f.tarmac-$$\"".to_owned(),
        format!(
            "awk -v p=\"$key {KEY_COMMENT}\" 'index($0, p) != 1' \"$f\" > \"$tmp\" || {{ rm -f \"$tmp\"; exit 1; }}"
        ),
        "cat \"$tmp\" > \"$f\" || { rm -f \"$tmp\"; exit 1; }".to_owned(),
        "rm -f \"$tmp\"".to_owned(),
    ]
}

pub fn deploy_script(line: &str) -> Result<String, String> {
    let key = key_of_line(line)?;
    let mut lines = vec![
        format!("key='{key}'"),
        format!("line=\"$key {KEY_COMMENT}\""),
        "f=\"$HOME/.ssh/authorized_keys\"".to_owned(),
        "[ -d \"$HOME/.ssh\" ] || mkdir -m 700 \"$HOME/.ssh\" || exit 1".to_owned(),
        format!(
            "if [ -f \"$f\" ] && awk -v p=\"$key {KEY_COMMENT}@\" 'index($0, p) == 1 {{ found = 1 }} END {{ exit !found }}' \"$f\"; then"
        ),
    ];
    for step in drop_own_lines_script() {
        lines.push(format!("  {step}"));
    }
    lines.extend([
        "fi".to_owned(),
        "if [ -f \"$f\" ] && grep -qxF \"$line\" \"$f\"; then exit 0; fi".to_owned(),
        "if [ -s \"$f\" ] && [ -n \"$(tail -c 1 \"$f\")\" ]; then printf '\\n' >> \"$f\" || exit 1; fi"
            .to_owned(),
        "( umask 077; printf '%s\\n' \"$line\" >> \"$f\" ) || exit 1".to_owned(),
        String::new(),
    ]);
    Ok(lines.join("\n"))
}

pub fn revoke_script(line: &str) -> Result<String, String> {
    let key = key_of_line(line)?;
    let mut lines = vec![
        format!("key='{key}'"),
        "f=\"$HOME/.ssh/authorized_keys\"".to_owned(),
        "[ -f \"$f\" ] || exit 0".to_owned(),
        format!(
            "awk -v p=\"$key {KEY_COMMENT}\" 'index($0, p) == 1 {{ found = 1 }} END {{ exit !found }}' \"$f\" || exit 0"
        ),
    ];
    lines.extend(drop_own_lines_script());
    lines.push(String::new());
    Ok(lines.join("\n"))
}

struct ProbeClientHandler {
    seen: Arc<Mutex<Option<HostKeyInfo>>>,
}

impl client::Handler for ProbeClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let pk = server_public_key.public_key();
        let blob = pk.public_key_bytes();
        let info = HostKeyInfo {
            key_type: pk.algorithm().to_string(),
            fingerprint: fingerprint_of(&blob),
            blob,
        };
        *self.seen.lock().unwrap() = Some(info);
        // Never proceed past KEX when probing host fingerprint.
        Ok(false)
    }
}

struct DeployClientHandler {
    trusted: Vec<HostKeyInfo>,
}

impl client::Handler for DeployClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let pk = server_public_key.public_key();
        let blob = pk.public_key_bytes();
        let ktype = pk.algorithm().to_string();
        Ok(self
            .trusted
            .iter()
            .any(|item| item.key_type == ktype && item.blob == blob))
    }
}

fn friendly_russh_error(raw: &str, address: &str, secret: Option<&str>) -> String {
    let mut safe = raw.to_owned();
    if let Some(pw) = secret
        && !pw.is_empty()
    {
        safe = safe.replace(pw, "***");
    }
    let lower = safe.to_ascii_lowercase();
    if lower.contains("failed to lookup")
        || lower.contains("nodename nor servname")
        || lower.contains("name or service not known")
        || lower.contains("no such host")
        || lower.contains("eai_again")
        || lower.contains("enotfound")
    {
        return format!("无法解析 {address}：请检查地址或 ~/.ssh/config 别名配置");
    }
    if lower.contains("connection refused")
        || lower.contains("network is unreachable")
        || lower.contains("host is unreachable")
        || lower.contains("timed out")
        || lower.contains("timeout")
    {
        return format!("无法连接 {address}：{safe}");
    }
    format!("SSH 连接失败（{address}）：{safe}")
}

fn russh_client_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        inactivity_timeout: Some(FIRST_CONNECT_TIMEOUT),
        ..client::Config::default()
    })
}

async fn resolve_for_first_connect(
    target: &HostDraft,
    ssh_bin: Option<&str>,
    ssh_config_override: Option<&Path>,
) -> Result<(String, String, u16, String), String> {
    let fallback_user = target
        .user
        .clone()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(current_user);
    let fallback_port = target.port.unwrap_or(22);

    if let Some(ssh) = ssh_bin {
        let resolved = resolve_ssh_target(
            ssh,
            &target.address,
            target.user.as_deref(),
            target.port,
            ssh_config_override,
        )
        .await?;
        let name = known_name(&resolved.hostname, Some(resolved.port));
        let user = resolved.user.unwrap_or(fallback_user);
        Ok((resolved.hostname, user, resolved.port, name))
    } else {
        Ok((
            target.address.clone(),
            fallback_user,
            fallback_port,
            known_name(&target.address, target.port),
        ))
    }
}

/// Connects only far enough to inspect the host's public key and compares against `tarmac_known_hosts`
/// and user `known_hosts`. Resolves `~/.ssh/config` aliases via `ssh -G` when `ssh_bin` is `Some`.
pub async fn probe_host(
    target: &HostDraft,
    files: &SshFiles,
    ssh_bin: Option<&str>,
    ssh_config_override: Option<&Path>,
) -> Result<ProbeResult, String> {
    let (connect_host, _user, connect_port, lookup_name) =
        resolve_for_first_connect(target, ssh_bin, ssh_config_override).await?;

    let seen = Arc::new(Mutex::new(None));
    let handler = ProbeClientHandler {
        seen: Arc::clone(&seen),
    };
    let conn_fut = client::connect(
        russh_client_config(),
        (connect_host.as_str(), connect_port),
        handler,
    );
    let res = tokio::time::timeout(FIRST_CONNECT_TIMEOUT, conn_fut).await;
    let captured = seen.lock().unwrap().take();
    let Some(key) = captured else {
        return match res {
            Err(_) => Err(format!("连接 {connect_host} 超时")),
            Ok(Err(err)) => Err(friendly_russh_error(
                &err.to_string(),
                &target.address,
                None,
            )),
            Ok(Ok(_)) => Err("没有收到主机公钥".to_owned()),
        };
    };

    let mut recorded = known_keys(&files.known_hosts, &lookup_name)?;
    recorded.extend(known_keys(&files.user_known_hosts, &lookup_name)?);
    if recorded
        .iter()
        .any(|item| item.key_type == key.key_type && item.blob == key.blob)
    {
        return Ok(ProbeResult {
            key,
            status: ProbeStatus::Match,
            previous: Vec::new(),
        });
    }
    let previous: Vec<String> = recorded
        .into_iter()
        .filter(|item| item.key_type == key.key_type)
        .map(|item| item.fingerprint)
        .collect();
    let status = if previous.is_empty() {
        ProbeStatus::Unknown
    } else {
        ProbeStatus::Changed
    };
    Ok(ProbeResult {
        key,
        status,
        previous,
    })
}

/// Saves the confirmed host key into `tarmac_known_hosts`, replacing any prior entries for that host.
/// Uses the resolved hostname/port when `~/.ssh/config` alias was expanded, or the literal address.
pub fn trust_host(
    known_entry_name: &str,
    key: &HostKeyInfo,
    files: &SshFiles,
) -> Result<(), String> {
    let mut kept: Vec<String> = read_lines(&files.known_hosts)?
        .into_iter()
        .filter(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return false;
            }
            let first = trimmed.split_whitespace().next().unwrap_or("");
            !first.split(',').any(|entry| entry == known_entry_name)
        })
        .collect();
    kept.push(format!(
        "{known_entry_name} {} {}",
        key.key_type,
        STANDARD.encode(&key.blob)
    ));
    let body = format!("{}\n", kept.join("\n"));
    replace_private_file(&files.known_hosts, &body)
}

pub async fn resolved_known_name(
    target: &HostDraft,
    ssh_bin: Option<&str>,
    ssh_config_override: Option<&Path>,
) -> Result<String, String> {
    let (_host, _user, _port, name) =
        resolve_for_first_connect(target, ssh_bin, ssh_config_override).await?;
    Ok(name)
}

/// Authenticates once with `password` (never logged, stored, or echoed on error) to append
/// Tarmac's public key to `~/.ssh/authorized_keys` on a host whose key has already been trusted.
pub async fn deploy_key(
    target: &HostDraft,
    password: &str,
    files: &SshFiles,
    ssh_bin: Option<&str>,
    ssh_config_override: Option<&Path>,
) -> Result<String, String> {
    let (connect_host, user, connect_port, lookup_name) =
        resolve_for_first_connect(target, ssh_bin, ssh_config_override).await?;

    let mut trusted = known_keys(&files.known_hosts, &lookup_name)?;
    trusted.extend(known_keys(&files.user_known_hosts, &lookup_name)?);
    if trusted.is_empty() {
        return Err("请先确认这台主机的指纹".to_owned());
    }

    let pub_line = authorized_line(&ensure_key(files)?)?;
    let script = deploy_script(&pub_line)?;

    let handler = DeployClientHandler { trusted };
    let mut session = tokio::time::timeout(
        FIRST_CONNECT_TIMEOUT,
        client::connect(
            russh_client_config(),
            (connect_host.as_str(), connect_port),
            handler,
        ),
    )
    .await
    .map_err(|_| format!("连接 {connect_host} 超时"))?
    .map_err(|e| friendly_russh_error(&e.to_string(), &target.address, Some(password)))?;

    let auth = session
        .authenticate_password(user, password)
        .await
        .map_err(|e| friendly_russh_error(&e.to_string(), &target.address, Some(password)))?;
    if !auth.success() {
        let _ = session
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
        return Err("密码不正确，或这台主机不允许密码登录".to_owned());
    }

    let mut channel = session
        .channel_open_session()
        .await
        .map_err(|e| friendly_russh_error(&e.to_string(), &target.address, Some(password)))?;
    channel
        .exec(true, "/bin/sh -s")
        .await
        .map_err(|e| friendly_russh_error(&e.to_string(), &target.address, Some(password)))?;
    channel
        .data(script.as_bytes())
        .await
        .map_err(|e| friendly_russh_error(&e.to_string(), &target.address, Some(password)))?;
    let _ = channel.eof().await;

    let mut stderr = Vec::new();
    let mut exit_code: Option<u32> = None;
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::ExtendedData { data, ext: 1 } => {
                stderr.extend_from_slice(&data);
                if stderr.len() > 4096 {
                    let drop_n = stderr.len() - 4096;
                    stderr.drain(..drop_n);
                }
            }
            ChannelMsg::ExitStatus { exit_status } => exit_code = Some(exit_status),
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "en")
        .await;

    if exit_code != Some(0) {
        let err_text = String::from_utf8_lossy(&stderr).trim().to_owned();
        let detail = if err_text.is_empty() {
            format!(
                "退出码 {}",
                exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "未知".to_owned())
            )
        } else {
            err_text
        };
        return Err(format!("写入 authorized_keys 失败：{detail}"));
    }

    Ok(pub_line)
}

/// Removes Tarmac's line from remote `~/.ssh/authorized_keys` over everyday `ssh`.
pub async fn revoke_key(target: &HostDraft, ssh_bin: &str, files: &SshFiles) -> Result<(), String> {
    let Some(line) = public_key_line(files)? else {
        return Ok(());
    };
    let script = revoke_script(&line)?;
    let args = ssh_args(target, "", Some(files), Some("/bin/sh -s"));
    let mut std_cmd = background_command(ssh_bin);
    std_cmd
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = Command::from(std_cmd)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("无法执行 ssh：{e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(script.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("删除远端公钥失败：{e}"))?;
    if !out.status.success() {
        let code = out.status.code();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let msg = if code == Some(1) {
            if stderr.is_empty() {
                "退出码 1".to_owned()
            } else {
                stderr
            }
        } else {
            classify_exit(code, &stderr).message
        };
        return Err(format!(
            "删除对方 authorized_keys 中的 Tarmac 公钥失败：{msg}"
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::process::Command as StdCommand;
    use tarmac_sys::env::home_dir;
    use tempfile::tempdir;

    use crate::remote::bridge::{ConnectOptions, connect_remote, until_ready};
    use crate::remote::hosts::check_host;
    use crate::remote::test_server::{
        TestSshServer, TestSshServerOptions, dummy_user_key_authorized_line,
    };

    async fn setup_test_env() -> (
        tempfile::TempDir,
        PathBuf,
        SshFiles,
        TestSshServer,
        PathBuf,
        String,
    ) {
        let tmp = tempdir().unwrap();
        let remote_home = tmp.path().join("home");
        fs::create_dir_all(&remote_home).unwrap();
        let server = TestSshServer::start(TestSshServerOptions {
            user: "dev".to_owned(),
            password: "secret".to_owned(),
            home: remote_home.clone(),
            env: HashMap::new(),
        })
        .await;
        let files = SshFiles::in_dir(&tmp.path().join("local-ssh"));
        let data_dir = tmp.path().join("data");
        (
            tmp,
            remote_home,
            files,
            server,
            data_dir,
            "0.3.0-dev".to_owned(),
        )
    }

    fn draft_for(port: u16, command: Option<String>) -> HostDraft {
        HostDraft {
            name: "ws".to_owned(),
            address: "127.0.0.1".to_owned(),
            user: Some("dev".to_owned()),
            port: Some(port),
            command,
            ssh_compression: None,
        }
    }

    #[tokio::test]
    async fn host_key_probe_confirmed_in_ssh_format_and_changed_key_reported() {
        let (_tmp, _home, files, mut server, _data, _ver) = setup_test_env().await;
        let target = draft_for(server.port, None);
        let lookup = known_name(&target.address, target.port);
        assert_eq!(lookup, format!("[127.0.0.1]:{}", server.port));

        let first = probe_host(&target, &files, None, None).await.unwrap();
        assert_eq!(first.status, ProbeStatus::Unknown);
        assert_eq!(first.key.key_type, "ssh-ed25519");
        assert!(first.key.fingerprint.starts_with("SHA256:"));
        assert_eq!(first.key.fingerprint.len(), "SHA256:".len() + 43);

        trust_host(&lookup, &first.key, &files).unwrap();
        let keygen = StdCommand::new("ssh-keygen")
            .args(["-F", &lookup, "-f", files.known_hosts.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(keygen.status.success());
        assert!(String::from_utf8_lossy(&keygen.stdout).contains("ssh-ed25519"));

        assert_eq!(
            probe_host(&target, &files, None, None)
                .await
                .unwrap()
                .status,
            ProbeStatus::Match
        );

        let other_priv = PrivateKey::new(
            ssh_key::private::KeypairData::Ed25519(ssh_key::private::Ed25519Keypair::from_seed(
                &[9u8; 32],
            )),
            "other",
        )
        .unwrap();
        fs::write(
            &files.known_hosts,
            format!(
                "{lookup} ssh-ed25519 {}\n",
                other_priv.public_key().public_key_base64()
            ),
        )
        .unwrap();
        let changed = probe_host(&target, &files, None, None).await.unwrap();
        assert_eq!(changed.status, ProbeStatus::Changed);
        assert_eq!(changed.previous.len(), 1);
        assert_ne!(changed.previous[0], changed.key.fingerprint);

        trust_host(&lookup, &changed.key, &files).unwrap();
        let saved = fs::read_to_string(&files.known_hosts).unwrap();
        assert_eq!(saved.trim().lines().count(), 1);
        server.close();
    }

    #[tokio::test]
    async fn probe_host_repeats_50_times_without_flaking() {
        let (_tmp, _home, files, mut server, _data, _ver) = setup_test_env().await;
        let target = draft_for(server.port, None);
        let lookup = known_name(&target.address, target.port);
        for round in 0..50 {
            let p = probe_host(&target, &files, None, None).await.unwrap();
            if round == 0 {
                assert_eq!(p.status, ProbeStatus::Unknown);
                trust_host(&lookup, &p.key, &files).unwrap();
            } else {
                assert_eq!(p.status, ProbeStatus::Match);
            }
        }
        server.close();
    }

    #[tokio::test]
    async fn password_never_leaks_and_key_deploys_connects_real_ssh_and_revokes() {
        let (tmp, remote_home, files, mut server, data_dir, ver) = setup_test_env().await;
        let target = draft_for(
            server.port,
            Some(format!(
                "TARMAC_DATA_DIR='{}' '{}' bridge",
                data_dir.display(),
                tarmac_cli_for_tests().display()
            )),
        );
        let lookup = known_name(&target.address, target.port);

        // Unconfirmed host refuses before sending password.
        let unconfirmed_err = deploy_key(&target, "super-secret-pw-123", &files, None, None)
            .await
            .unwrap_err();
        assert!(unconfirmed_err.contains("指纹"));
        assert!(!unconfirmed_err.contains("super-secret-pw-123"));

        let probed = probe_host(&target, &files, None, None).await.unwrap();
        trust_host(&lookup, &probed.key, &files).unwrap();

        // Key login fails before deploy; checklist offers first_connect.
        let before = check_host(
            &target,
            &ConnectOptions {
                version: ver.clone(),
                ssh: "ssh".to_owned(),
                files: Some(files.clone()),
                header_timeout: Duration::from_secs(5),
            },
        )
        .await;
        assert!(before.first_connect);

        // Wrong password refuses without leaking password string.
        let wrong_err = deploy_key(&target, "wrong-secret-xyz", &files, None, None)
            .await
            .unwrap_err();
        assert!(wrong_err.contains("密码不正确"));
        assert!(!wrong_err.contains("wrong-secret-xyz"));

        // Existing authorized_keys without trailing newline keeps existing entry on its own line.
        fs::create_dir_all(remote_home.join(".ssh")).unwrap();
        let auth_path = remote_home.join(".ssh/authorized_keys");
        fs::write(&auth_path, dummy_user_key_authorized_line()).unwrap();

        let line = deploy_key(&target, "secret", &files, None, None)
            .await
            .unwrap();
        assert!(line.starts_with("ssh-ed25519 "));
        assert!(line.ends_with(" tarmac-app"));
        assert_eq!(
            fs::read_to_string(&auth_path).unwrap(),
            format!("{}\n{line}\n", dummy_user_key_authorized_line())
        );

        // Idempotent second deploy.
        deploy_key(&target, "secret", &files, None, None)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(&auth_path).unwrap(),
            format!("{}\n{line}\n", dummy_user_key_authorized_line())
        );

        // `ssh-keygen -y` derives the identical public key from the saved private key.
        let derived = StdCommand::new("ssh-keygen")
            .args(["-y", "-f", files.key.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(derived.status.success());
        let derived_fields: Vec<&str> = std::str::from_utf8(&derived.stdout)
            .unwrap()
            .split_whitespace()
            .take(2)
            .collect();
        let line_fields: Vec<&str> = line.split_whitespace().take(2).collect();
        assert_eq!(derived_fields, line_fields);
        assert_eq!(ensure_key(&files).unwrap(), line);

        // If `tarmac` binary exists alongside test target, run real SSH -> bridge -> daemon check!
        if tarmac_cli_for_tests().is_file() {
            let mut conn = connect_remote(
                &target,
                &ConnectOptions {
                    version: ver.clone(),
                    ssh: "ssh".to_owned(),
                    files: Some(files.clone()),
                    header_timeout: Duration::from_secs(10),
                },
            )
            .await
            .unwrap();
            let list_val = until_ready(&conn.client).await;
            assert!(list_val.is_ok());
            // Ensure shutdown cleanly strips the daemon we spawned in temp data_dir.
            let _ = conn
                .client
                .request(
                    tarmac_proto::Request::DesktopExit {
                        confirmed: Some(true),
                    },
                    Duration::from_secs(2),
                )
                .await;
            conn.close().await;
            let _ = tmp;
        }

        // Revoke deletes only Tarmac's line, leaving other keys intact.
        revoke_key(&target, "ssh", &files).await.unwrap();
        assert_eq!(
            fs::read_to_string(&auth_path).unwrap(),
            format!("{}\n", dummy_user_key_authorized_line())
        );
        let after = check_host(
            &target,
            &ConnectOptions {
                version: ver,
                ssh: "ssh".to_owned(),
                files: Some(files.clone()),
                header_timeout: Duration::from_secs(5),
            },
        )
        .await;
        assert!(after.first_connect);
        server.close();
        let _ = home_dir();
    }

    #[tokio::test]
    async fn host_key_in_user_known_hosts_and_legacy_machine_comment_replacement() {
        let (_tmp, remote_home, files, mut server, _data, _ver) = setup_test_env().await;
        let target = draft_for(server.port, None);
        let lookup = known_name(&target.address, target.port);

        let probed = probe_host(&target, &files, None, None).await.unwrap();
        fs::create_dir_all(files.user_known_hosts.parent().unwrap()).unwrap();
        fs::write(
            &files.user_known_hosts,
            format!(
                "{lookup} {} {}\n",
                probed.key.key_type,
                STANDARD.encode(&probed.key.blob)
            ),
        )
        .unwrap();
        assert_eq!(
            probe_host(&target, &files, None, None)
                .await
                .unwrap()
                .status,
            ProbeStatus::Match
        );

        let pub_line = ensure_key(&files).unwrap();
        let key_prefix: String = pub_line
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        fs::create_dir_all(remote_home.join(".ssh")).unwrap();
        let auth_path = remote_home.join(".ssh/authorized_keys");
        fs::write(
            &auth_path,
            format!(
                "{}\n{key_prefix} tarmac-app@WORKSTATION-1\n",
                dummy_user_key_authorized_line()
            ),
        )
        .unwrap();
        deploy_key(&target, "secret", &files, None, None)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(&auth_path).unwrap(),
            format!(
                "{}\n{key_prefix} tarmac-app\n",
                dummy_user_key_authorized_line()
            )
        );

        revoke_key(&target, "ssh", &files).await.unwrap();
        assert_eq!(
            fs::read_to_string(&auth_path).unwrap(),
            format!("{}\n", dummy_user_key_authorized_line())
        );
        server.close();
    }

    #[tokio::test]
    async fn unresolvable_host_and_alias_errors_are_clear() {
        let tmp = tempdir().unwrap();
        let files = SshFiles::in_dir(&tmp.path().join("no-such"));
        // An alias whose HostName the resolver rejects at once (a space is never valid in a
        // host name), so the failure does not depend on how fast the network's DNS answers:
        // a reserved name such as `*.invalid` is still sent to the configured DNS server and
        // can take longer than the connect timeout.
        let config = tmp.path().join("ssh_config");
        std::fs::write(
            &config,
            "Host missing-alias\n  HostName \"tarmac no such host\"\n",
        )
        .unwrap();
        let target = HostDraft {
            name: "missing".into(),
            address: "missing-alias".into(),
            ..Default::default()
        };
        let err = probe_host(&target, &files, Some("ssh"), Some(&config))
            .await
            .unwrap_err();
        assert!(err.contains("无法解析"), "{err}");
    }

    pub(crate) fn tarmac_cli_for_tests() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap();
        let root_dir = if dir.file_name().is_some_and(|n| n == "deps") {
            dir.parent().unwrap()
        } else {
            dir
        };
        root_dir.join("tarmac")
    }
}
