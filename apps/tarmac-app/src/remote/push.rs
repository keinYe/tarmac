//! Single-file `tarmac` binary auto-push to Linux x64 remote hosts over SSH
//! (`docs/app-remote-spec.md` & `docs/app-rust-spec.md` section 6).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tarmac_proto::Platform;
use tarmac_sys::process::background_command;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::bridge::classify_exit;
use super::config::{HostDraft, SshFiles, default_remote_command, ssh_args};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushPlan {
    pub local_binary: PathBuf,
    pub sha256: String,
    pub byte_len: u64,
    pub remote_dir: String,
    pub remote_binary: String,
    pub remote_command: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushError {
    UnsupportedArch(String),
    Cancelled,
    ChecksumMismatch(String),
    ReadOnlyOrPermission(String),
    TransferFailed(String),
    LocalBinaryMissing(String),
}

impl std::fmt::Display for PushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PushError::UnsupportedArch(arch) => write!(
                f,
                "远程主机架构为 {arch}，当前仅支持自动推送到 Linux x86_64 主机"
            ),
            PushError::Cancelled => write!(f, "已取消向远程主机推送 Tarmac"),
            PushError::ChecksumMismatch(msg) => write!(f, "远程文件 SHA-256 校验失败：{msg}"),
            PushError::ReadOnlyOrPermission(msg) => {
                write!(f, "远程目标目录不可写或只读：{msg}")
            }
            PushError::TransferFailed(msg) => write!(f, "推送 Tarmac 失败：{msg}"),
            PushError::LocalBinaryMissing(msg) => {
                write!(f, "未找到用于推送的 Linux x64 二进制：{msg}")
            }
        }
    }
}

/// Resolves the Linux x86_64 single-file `tarmac` binary bundled with or adjacent to this App.
pub fn resolve_linux_tarmac_bin(
    explicit_override: Option<&Path>,
    current_exe: Option<&Path>,
    platform: Platform,
) -> Option<PathBuf> {
    if let Some(p) = explicit_override
        && p.is_file()
    {
        return Some(p.to_path_buf());
    }
    if let Ok(env_path) = std::env::var("TARMAC_REMOTE_LINUX_BIN") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let dir = current_exe?.parent()?;
    for bundled in [
        dir.join("tarmac-linux-x64"),
        dir.join("../Resources/tarmac-linux-x64"),
    ] {
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    if platform == Platform::Linux {
        let sibling = dir.join("tarmac");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    None
}

pub fn prepare_push_plan(version: &str, local_binary: &Path) -> Result<PushPlan, PushError> {
    let bytes = fs::read(local_binary)
        .map_err(|e| PushError::LocalBinaryMissing(format!("{}: {e}", local_binary.display())))?;
    let digest = Sha256::digest(&bytes);
    let mut sha256 = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(sha256, "{b:02x}");
    }
    let remote_dir = format!("$HOME/.local/share/tarmac/{version}");
    let remote_binary = format!("{remote_dir}/tarmac");
    let remote_command = default_remote_command(version);
    Ok(PushPlan {
        local_binary: local_binary.to_path_buf(),
        sha256,
        byte_len: bytes.len() as u64,
        remote_dir,
        remote_binary,
        remote_command,
        version: version.to_owned(),
    })
}

async fn run_ssh_script(
    host: &HostDraft,
    ssh_bin: &str,
    files: Option<&SshFiles>,
    command: &str,
    stdin_bytes: Option<&[u8]>,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(Option<i32>, String, String), PushError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(PushError::Cancelled);
    }
    let args = ssh_args(host, "", files, Some(command));
    let mut std_cmd = background_command(ssh_bin);
    std_cmd
        .args(&args)
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = Command::from(std_cmd)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| PushError::TransferFailed(format!("无法运行 ssh：{e}")))?;

    if let Some(payload) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        for chunk in payload.chunks(64 * 1024) {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                let _ = child.kill().await;
                return Err(PushError::Cancelled);
            }
            if stdin.write_all(chunk).await.is_err() {
                break;
            }
        }
        let _ = stdin.shutdown().await;
    }

    let out_task = child.stdout.take().map(|mut stdout| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf).await;
            buf
        })
    });
    let err_task = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf).await;
            buf
        })
    });

    let status = if let Some(flag) = cancel {
        let cancel_poll = async {
            loop {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };
        tokio::select! {
            _ = cancel_poll => {
                let _ = child.kill().await;
                return Err(PushError::Cancelled);
            }
            res = tokio::time::timeout(Duration::from_secs(60), child.wait()) => {
                res.map_err(|_| PushError::TransferFailed("推送超时".to_owned()))?
                    .map_err(|e| PushError::TransferFailed(e.to_string()))?
            }
        }
    } else {
        tokio::time::timeout(Duration::from_secs(60), child.wait())
            .await
            .map_err(|_| PushError::TransferFailed("推送超时".to_owned()))?
            .map_err(|e| PushError::TransferFailed(e.to_string()))?
    };

    let raw_out = match out_task {
        Some(t) => t.await.unwrap_or_default(),
        None => Vec::new(),
    };
    let raw_err = match err_task {
        Some(t) => t.await.unwrap_or_default(),
        None => Vec::new(),
    };
    let stdout = String::from_utf8_lossy(&raw_out).trim().to_owned();
    let stderr = String::from_utf8_lossy(&raw_err).trim().to_owned();
    Ok((status.code(), stdout, stderr))
}

/// Checks remote architecture via `uname -sm`. First version supports Linux x86_64 only.
pub async fn check_remote_arch(
    host: &HostDraft,
    ssh_bin: &str,
    files: Option<&SshFiles>,
) -> Result<(), PushError> {
    let (code, stdout, stderr) =
        run_ssh_script(host, ssh_bin, files, "uname -sm", None, None).await?;
    if code != Some(0) {
        let msg = if stderr.is_empty() {
            classify_exit(code, &stderr).message
        } else {
            stderr
        };
        return Err(PushError::TransferFailed(format!(
            "无法检测远端架构：{msg}"
        )));
    }
    if stdout != "Linux x86_64" {
        return Err(PushError::UnsupportedArch(stdout));
    }
    Ok(())
}

/// Uploads `plan.local_binary` to `~/.local/share/tarmac/<version>/tarmac` via SSH stdin,
/// checks remote SHA-256, `chmod 755`, atomically replaces the target, and deletes temp files
/// on every failure or cancellation path.
pub async fn push_remote_binary(
    host: &HostDraft,
    plan: &PushPlan,
    ssh_bin: &str,
    files: Option<&SshFiles>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(), PushError> {
    if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(PushError::Cancelled);
    }
    check_remote_arch(host, ssh_bin, files).await?;

    let payload =
        fs::read(&plan.local_binary).map_err(|e| PushError::LocalBinaryMissing(e.to_string()))?;

    // Remote script streams raw binary from stdin into a hidden temp file with an unconditional
    // cleanup trap, verifies byte size + sha256, sets 0755, then atomically moves over target.
    let remote_script = format!(
        concat!(
            "dir=\"{dir}\"; ",
            "target=\"$dir/tarmac\"; ",
            "mkdir -p \"$dir\" || {{ echo 'TARMAC_RO:mkdir' >&2; exit 21; }}; ",
            "tmp=\"$dir/.tarmac.tmp.$$\"; ",
            "trap 'rm -f \"$tmp\"' EXIT INT TERM HUP; ",
            "cat > \"$tmp\" || {{ echo 'TARMAC_RO:write' >&2; exit 22; }}; ",
            "actual_sz=$(wc -c < \"$tmp\" | tr -d ' '); ",
            "[ \"$actual_sz\" = \"{bytes}\" ] || {{ echo \"TARMAC_MISMATCH:size=$actual_sz\" >&2; exit 23; }}; ",
            "if command -v sha256sum >/dev/null 2>&1; then ",
            "  actual=$(sha256sum \"$tmp\" | awk '{{print $1}}'); ",
            "elif command -v shasum >/dev/null 2>&1; then ",
            "  actual=$(shasum -a 256 \"$tmp\" | awk '{{print $1}}'); ",
            "else echo 'TARMAC_NO_SHA256' >&2; exit 24; fi; ",
            "[ \"$actual\" = \"{sha}\" ] || {{ echo \"TARMAC_MISMATCH:$actual\" >&2; exit 25; }}; ",
            "chmod 755 \"$tmp\" && mv -f \"$tmp\" \"$target\""
        ),
        dir = plan.remote_dir,
        bytes = plan.byte_len,
        sha = plan.sha256
    );

    let (code, _stdout, stderr) = run_ssh_script(
        host,
        ssh_bin,
        files,
        &remote_script,
        Some(&payload),
        cancel.as_ref(),
    )
    .await?;

    if code == Some(0) {
        return Ok(());
    }
    if stderr.contains("TARMAC_MISMATCH:") {
        return Err(PushError::ChecksumMismatch(format!("预期 {}", plan.sha256)));
    }
    if stderr.contains("TARMAC_RO:")
        || stderr.contains("Read-only file system")
        || stderr.contains("Permission denied")
        || matches!(code, Some(21 | 22))
    {
        return Err(PushError::ReadOnlyOrPermission(stderr));
    }
    Err(PushError::TransferFailed(if stderr.is_empty() {
        classify_exit(code, &stderr).message
    } else {
        stderr
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::tempdir;

    use crate::remote::first_connect::{deploy_key, known_name, probe_host, trust_host};
    use crate::remote::test_server::{TestSshServer, TestSshServerOptions};

    async fn setup_push_server() -> (
        tempfile::TempDir,
        PathBuf,
        SshFiles,
        HostDraft,
        TestSshServer,
    ) {
        let tmp = tempdir().unwrap();
        let remote_home = tmp.path().join("remote-home");
        fs::create_dir_all(&remote_home).unwrap();
        let server = TestSshServer::start(TestSshServerOptions {
            user: "dev".to_owned(),
            password: "secret".to_owned(),
            home: remote_home.clone(),
            env: HashMap::new(),
        })
        .await;
        let files = SshFiles::in_dir(&tmp.path().join("local-ssh"));
        let draft = HostDraft {
            name: "ws".to_owned(),
            address: "127.0.0.1".to_owned(),
            user: Some("dev".to_owned()),
            port: Some(server.port),
            command: None,
            ssh_compression: None,
        };
        let lookup = known_name(&draft.address, draft.port);
        let probe = probe_host(&draft, &files, None, None).await.unwrap();
        trust_host(&lookup, &probe.key, &files).unwrap();
        deploy_key(&draft, "secret", &files, None, None)
            .await
            .unwrap();
        (tmp, remote_home, files, draft, server)
    }

    fn count_tmp_files(dir: &Path) -> usize {
        if !dir.exists() {
            return 0;
        }
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tarmac.tmp."))
            .count()
    }

    #[tokio::test]
    async fn push_succeeds_verifies_sha256_and_leaves_no_tmp_files() {
        let (tmp, remote_home, files, draft, mut server) = setup_push_server().await;
        let fake_bin = tmp.path().join("tarmac-linux-x64");
        fs::write(&fake_bin, b"#!/bin/sh\necho fake-tarmac\n").unwrap();
        let plan = prepare_push_plan("0.3.0-dev", &fake_bin).unwrap();

        push_remote_binary(&draft, &plan, "ssh", Some(&files), None)
            .await
            .unwrap();

        let installed = remote_home.join(".local/share/tarmac/0.3.0-dev/tarmac");
        assert!(installed.exists());
        assert_eq!(
            fs::read(&installed).unwrap(),
            b"#!/bin/sh\necho fake-tarmac\n"
        );
        let exec_ok = std::process::Command::new("test")
            .args(["-x", installed.to_str().unwrap()])
            .status()
            .unwrap()
            .success();
        assert!(exec_ok);
        assert_eq!(count_tmp_files(installed.parent().unwrap()), 0);
        server.close();
    }

    #[tokio::test]
    async fn push_handles_cancel_arch_mismatch_checksum_mismatch_drop_and_readonly() {
        let (tmp, remote_home, files, draft, mut server) = setup_push_server().await;
        let fake_bin = tmp.path().join("tarmac-bin");
        fs::write(&fake_bin, vec![0x7f, b'E', b'L', b'F', 1, 2, 3, 4]).unwrap();
        let plan = prepare_push_plan("0.3.0-dev", &fake_bin).unwrap();

        // 1. User cancel before transfer.
        let cancelled = Arc::new(AtomicBool::new(true));
        let err = push_remote_binary(&draft, &plan, "ssh", Some(&files), Some(cancelled))
            .await
            .unwrap_err();
        assert!(matches!(err, PushError::Cancelled));

        // 2. Unsupported arch (`arm64`) via wrapper ssh script.
        let arch_ssh = tmp.path().join("arch-ssh");
        fs::write(&arch_ssh, "#!/bin/sh\necho 'Linux aarch64'\n").unwrap();
        assert!(
            std::process::Command::new("chmod")
                .args(["755", arch_ssh.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        let err = push_remote_binary(
            &draft,
            &plan,
            arch_ssh.to_str().unwrap(),
            Some(&files),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PushError::UnsupportedArch(_)));

        // 3. Checksum mismatch leaves zero temp files and refuses install.
        let mut bad_plan = plan.clone();
        bad_plan.sha256 = "0".repeat(64);
        let err = push_remote_binary(&draft, &bad_plan, "ssh", Some(&files), None)
            .await
            .unwrap_err();
        assert!(matches!(err, PushError::ChecksumMismatch(_)));
        let target_dir = remote_home.join(".local/share/tarmac/0.3.0-dev");
        assert!(!target_dir.join("tarmac").exists());
        assert_eq!(count_tmp_files(&target_dir), 0);

        // 4. Transfer interruption wrapper drops mid-stream -> temp file cleaned up by trap.
        let drop_ssh = tmp.path().join("drop-ssh");
        fs::write(
            &drop_ssh,
            "#!/bin/sh\necho 'Connection reset by peer' >&2\nexit 255\n",
        )
        .unwrap();
        assert!(
            std::process::Command::new("chmod")
                .args(["755", drop_ssh.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        let err = push_remote_binary(
            &draft,
            &plan,
            drop_ssh.to_str().unwrap(),
            Some(&files),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PushError::TransferFailed(_)));

        // 5. Read-only target directory is reported clearly and leaves no partial files.
        fs::create_dir_all(&target_dir).unwrap();
        assert!(
            std::process::Command::new("chmod")
                .args(["555", target_dir.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        let err = push_remote_binary(&draft, &plan, "ssh", Some(&files), None)
            .await
            .unwrap_err();
        assert!(
            std::process::Command::new("chmod")
                .args(["755", target_dir.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        assert!(matches!(err, PushError::ReadOnlyOrPermission(_)));
        assert!(!target_dir.join("tarmac").exists());

        server.close();
    }
}
