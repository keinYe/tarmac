//! `~/.ssh/config` alias resolution via `ssh -G` for `russh` first-time connections
//! (`docs/app-remote-spec.md` & G6 Q2c).

use std::process::Stdio;
use std::time::Duration;

use tarmac_sys::process::background_command;
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub hostname: String,
    pub user: Option<String>,
    pub port: u16,
}

/// Parses `ssh -G` key/value output (`hostname`, `user`, `port`), keeping any non-empty values
/// explicitly typed by the user in the UI (`explicit_user`, `explicit_port`).
pub fn parse_ssh_g_output(
    stdout: &str,
    fallback_address: &str,
    explicit_user: Option<&str>,
    explicit_port: Option<u16>,
) -> Result<ResolvedTarget, String> {
    let mut hostname: Option<String> = None;
    let mut user: Option<String> = None;
    let mut port: Option<u16> = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        let Some((key, val)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let val = val.trim();
        if val.is_empty() {
            continue;
        }
        match key.to_ascii_lowercase().as_str() {
            "hostname" if hostname.is_none() => hostname = Some(val.to_owned()),
            "user" if user.is_none() => user = Some(val.to_owned()),
            "port" if port.is_none() => {
                if let Ok(parsed) = val.parse::<u16>()
                    && parsed > 0
                {
                    port = Some(parsed);
                }
            }
            _ => {}
        }
    }

    let resolved_host = hostname.unwrap_or_else(|| fallback_address.to_owned());
    if resolved_host.trim().is_empty() {
        return Err("ssh -G 未返回有效的主机地址".to_owned());
    }

    Ok(ResolvedTarget {
        hostname: resolved_host,
        user: explicit_user
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or(user),
        port: explicit_port.or(port).unwrap_or(22),
    })
}

/// Resolves an address (or `~/.ssh/config` alias) to `(hostname, user, port)` using `ssh -G` so
/// `russh` can connect directly without reading or parsing `~/.ssh/config` files manually.
pub async fn resolve_ssh_target(
    ssh_bin: &str,
    address: &str,
    explicit_user: Option<&str>,
    explicit_port: Option<u16>,
    ssh_config_override: Option<&std::path::Path>,
) -> Result<ResolvedTarget, String> {
    let target_spec = match explicit_user.map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => format!("{u}@{address}"),
        None => address.to_owned(),
    };
    let mut std_cmd = background_command(ssh_bin);
    std_cmd.arg("-G");
    if let Some(port) = explicit_port {
        std_cmd.arg("-p").arg(port.to_string());
    }
    if let Some(cfg) = ssh_config_override {
        std_cmd.arg("-F").arg(cfg);
    }
    std_cmd.arg("--").arg(&target_spec);
    std_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut cmd = Command::from(std_cmd);
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .map_err(|_| format!("解析 SSH 配置别名超时（{address}）"))?
        .map_err(|e| format!("无法执行 ssh -G 解析地址：{e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let detail = stderr.lines().last().unwrap_or("配置无效").trim();
        return Err(format!("解析 SSH 配置别名失败（{address}）：{detail}"));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_ssh_g_output(&stdout, address, explicit_user, explicit_port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn parses_ssh_g_alias_and_preserves_explicit_overrides() {
        let sample = "\
user deploy
hostname 10.20.30.40
port 2222
identityfile ~/.ssh/id_ed25519
";
        let resolved = parse_ssh_g_output(sample, "workstation", None, None).unwrap();
        assert_eq!(resolved.hostname, "10.20.30.40");
        assert_eq!(resolved.user.as_deref(), Some("deploy"));
        assert_eq!(resolved.port, 2222);

        let overridden =
            parse_ssh_g_output(sample, "workstation", Some("alice"), Some(2200)).unwrap();
        assert_eq!(overridden.hostname, "10.20.30.40");
        assert_eq!(overridden.user.as_deref(), Some("alice"));
        assert_eq!(overridden.port, 2200);
    }

    #[tokio::test]
    async fn resolves_real_ssh_config_alias_with_isolated_config_file() {
        let tmp = tempdir().unwrap();
        let cfg = tmp.path().join("ssh_config");
        fs::write(
            &cfg,
            "Host devbox\n  HostName 198.51.100.12\n  User builder\n  Port 2244\n",
        )
        .unwrap();

        let resolved = resolve_ssh_target("ssh", "devbox", None, None, Some(&cfg))
            .await
            .unwrap();
        assert_eq!(resolved.hostname, "198.51.100.12");
        assert_eq!(resolved.user.as_deref(), Some("builder"));
        assert_eq!(resolved.port, 2244);
    }
}
