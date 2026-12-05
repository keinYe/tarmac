//! Remote host configuration, validation, SSH argument construction, session ID prefixing,
//! and `<tarmac-app>/hosts.json` persistence (`docs/app-remote-spec.md`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tarmac_proto::{Platform, ServerEvent, SessionInfo};
use tarmac_sys::env::home_dir;
use tarmac_sys::files::{create_new_private, create_private_dir_all, sync_directory};

pub const LOCAL_HOST: &str = "local";
pub const HOSTS_FILE: &str = "hosts.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostConfig {
    pub id: String,
    pub name: String,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_compression: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostDraft {
    pub name: String,
    pub address: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub command: Option<String>,
    pub ssh_compression: Option<bool>,
}

impl HostDraft {
    pub fn into_config(self, id: String) -> HostConfig {
        HostConfig {
            id,
            name: self.name,
            address: self.address,
            user: self.user.filter(|u| !u.is_empty()),
            port: self.port,
            command: self.command.filter(|c| !c.trim().is_empty()),
            ssh_compression: self.ssh_compression,
        }
    }

    pub fn from_config(cfg: &HostConfig) -> Self {
        Self {
            name: cfg.name.clone(),
            address: cfg.address.clone(),
            user: cfg.user.clone(),
            port: cfg.port,
            command: cfg.command.clone(),
            ssh_compression: cfg.ssh_compression,
        }
    }
}

/// Rust 0.3.0 default remote command: versioned single binary path on Linux x64 hosts.
pub fn default_remote_command(version: &str) -> String {
    format!("\"$HOME/.local/share/tarmac/{version}/tarmac\" bridge")
}

pub fn is_legacy_electron_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    trimmed.contains("ELECTRON_RUN_AS_NODE=1") && trimmed.contains("cli.cjs")
}

pub fn valid_host_id(id: &str) -> bool {
    id.len() == 9
        && id.starts_with('h')
        && id[1..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn new_host_id() -> String {
    let mut bytes = [0u8; 4];
    let _ = getrandom::fill(&mut bytes);
    format!(
        "h{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

pub fn remote_id(host: &str, session_id: &str) -> String {
    if host == LOCAL_HOST {
        session_id.to_owned()
    } else {
        format!("{host}:{session_id}")
    }
}

pub fn split_id(raw: &str) -> (&str, &str) {
    match raw.split_once(':') {
        Some((host, sid)) if !host.is_empty() && !sid.is_empty() => (host, sid),
        _ => (LOCAL_HOST, raw),
    }
}

pub fn remote_session(host: &str, mut info: SessionInfo) -> SessionInfo {
    info.session_id = remote_id(host, &info.session_id);
    info
}

pub fn remote_event(host: &str, event: ServerEvent) -> ServerEvent {
    match event {
        ServerEvent::Info { session } => ServerEvent::Info {
            session: Box::new(remote_session(host, *session)),
        },
        ServerEvent::Snapshot {
            session_id,
            instance_id,
            seq,
            cols,
            rows,
            format,
            data,
        } => ServerEvent::Snapshot {
            session_id: remote_id(host, &session_id),
            instance_id,
            seq,
            cols,
            rows,
            format,
            data,
        },
        ServerEvent::Output {
            session_id,
            instance_id,
            first,
            chunks,
        } => ServerEvent::Output {
            session_id: remote_id(host, &session_id),
            instance_id,
            first,
            chunks,
        },
        ServerEvent::Resize {
            session_id,
            instance_id,
            seq,
            cols,
            rows,
        } => ServerEvent::Resize {
            session_id: remote_id(host, &session_id),
            instance_id,
            seq,
            cols,
            rows,
        },
        ServerEvent::Resync {
            session_id,
            instance_id,
            reason,
        } => ServerEvent::Resync {
            session_id: remote_id(host, &session_id),
            instance_id,
            reason,
        },
        // File events carry a project root, not a session id; the host is the connection.
        event @ (ServerEvent::FsChanged { .. }
        | ServerEvent::FsSearchHits { .. }
        | ServerEvent::FsSearchDone { .. }) => event,
    }
}

fn valid_address_char(b: u8, allow_dash: bool) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(b, b'_' | b'.' | b'%' | b':' | b'[' | b']')
        || (allow_dash && b == b'-')
}

fn valid_user_char(b: u8, allow_dash: bool) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.') || (allow_dash && b == b'-')
}

/// Validates host configuration fields before any value reaches `ssh` argv (refuses leading `-`,
/// whitespace, NUL/CR/LF, or out-of-range ports).
pub fn valid_draft(draft: &HostDraft) -> bool {
    let name_len = draft.name.len();
    if draft.name.trim().is_empty() || name_len > 64 {
        return false;
    }
    let addr = draft.address.as_bytes();
    if addr.is_empty()
        || addr.len() > 253
        || !valid_address_char(addr[0], false)
        || !addr[1..].iter().all(|&b| valid_address_char(b, true))
    {
        return false;
    }
    if let Some(user) = &draft.user {
        let u = user.as_bytes();
        if u.is_empty()
            || u.len() > 64
            || !valid_user_char(u[0], false)
            || !u[1..].iter().all(|&b| valid_user_char(b, true))
        {
            return false;
        }
    }
    if let Some(port) = draft.port
        && port == 0
    {
        return false;
    }
    if let Some(cmd) = &draft.command
        && (cmd.len() > 4096 || cmd.bytes().any(|b| matches!(b, b'\0' | b'\r' | b'\n')))
    {
        return false;
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshFiles {
    pub key: PathBuf,
    pub public_key: PathBuf,
    pub known_hosts: PathBuf,
    pub user_known_hosts: PathBuf,
}

impl SshFiles {
    pub fn default_user() -> Self {
        let dir = home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".ssh");
        Self::in_dir(&dir)
    }

    pub fn in_dir(dir: &Path) -> Self {
        Self {
            key: dir.join("tarmac_ed25519"),
            public_key: dir.join("tarmac_ed25519.pub"),
            known_hosts: dir.join("tarmac_known_hosts"),
            user_known_hosts: dir.join("known_hosts"),
        }
    }
}

/// Formats file path for OpenSSH `-o UserKnownHostsFile=...`: uses `/` on Windows and quotes
/// values containing whitespace.
pub fn option_path(file: &Path, platform: Platform) -> String {
    let raw = file.to_string_lossy();
    let value = if platform == Platform::Windows {
        raw.replace('\\', "/")
    } else {
        raw.into_owned()
    };
    if value.chars().any(char::is_whitespace) {
        format!("\"{value}\"")
    } else {
        value
    }
}

pub fn ssh_args(
    host: &HostDraft,
    version: &str,
    files: Option<&SshFiles>,
    override_command: Option<&str>,
) -> Vec<String> {
    ssh_args_for_platform(host, version, files, override_command, Platform::current())
}

pub fn ssh_args_for_platform(
    host: &HostDraft,
    version: &str,
    files: Option<&SshFiles>,
    override_command: Option<&str>,
    platform: Platform,
) -> Vec<String> {
    let mut args = vec![
        "-T".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=5".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=10".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        if host.ssh_compression.unwrap_or(true) {
            "Compression=yes".to_owned()
        } else {
            "Compression=no".to_owned()
        },
    ];
    if let Some(files) = files {
        args.push("-o".to_owned());
        args.push(format!(
            "UserKnownHostsFile={} {}",
            option_path(&files.known_hosts, platform),
            option_path(&files.user_known_hosts, platform)
        ));
        args.push("-o".to_owned());
        args.push("StrictHostKeyChecking=yes".to_owned());
        if files.key.exists() {
            args.push("-i".to_owned());
            args.push(files.key.to_string_lossy().into_owned());
        }
    }
    if let Some(port) = host.port {
        args.push("-p".to_owned());
        args.push(port.to_string());
    }
    args.push("--".to_owned());
    let dest = match &host.user {
        Some(user) if !user.is_empty() => format!("{user}@{}", host.address),
        _ => host.address.clone(),
    };
    args.push(dest);
    let command = override_command
        .map(str::to_owned)
        .or_else(|| {
            host.command
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| default_remote_command(version));
    args.push(command);
    args
}

#[derive(Debug, Clone)]
pub struct HostStore {
    file: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredHostsFile {
    #[serde(default = "default_version")]
    v: u32,
    #[serde(default)]
    hosts: Vec<Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

fn default_version() -> u32 {
    1
}

impl HostStore {
    pub fn for_data_dir(data_dir: &Path) -> Self {
        let root = data_dir.parent().unwrap_or(data_dir);
        Self::from_file(root.join(HOSTS_FILE))
    }

    pub fn from_file(file: PathBuf) -> Self {
        Self { file }
    }

    pub fn load(&self) -> Result<Vec<HostConfig>, String> {
        let raw = match fs::read_to_string(&self.file) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("远程主机配置读取失败：{err}")),
        };
        let parsed: Value =
            serde_json::from_str(&raw).map_err(|err| format!("远程主机配置读取失败：{err}"))?;
        let Some(items) = parsed.get("hosts").and_then(Value::as_array) else {
            return Err("远程主机配置格式无效".to_owned());
        };
        let mut out = Vec::new();
        for item in items {
            let Ok(cfg) = serde_json::from_value::<HostConfig>(item.clone()) else {
                continue;
            };
            if cfg.id == LOCAL_HOST || !valid_host_id(&cfg.id) {
                continue;
            }
            if valid_draft(&HostDraft::from_config(&cfg)) {
                out.push(cfg);
            }
        }
        Ok(out)
    }

    pub fn save(&self, hosts: &[HostConfig]) -> Result<(), String> {
        let parent = self
            .file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| "无效的远程主机配置路径".to_owned())?;
        create_private_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;

        let extra = match fs::read_to_string(&self.file) {
            Ok(raw) => serde_json::from_str::<StoredHostsFile>(&raw)
                .map(|s| s.extra)
                .unwrap_or_default(),
            Err(_) => Map::new(),
        };

        let mut obj = extra;
        obj.insert("v".to_owned(), Value::from(1));
        obj.insert(
            "hosts".to_owned(),
            serde_json::to_value(hosts).map_err(|e| format!("序列化远程主机配置失败：{e}"))?,
        );
        let body = serde_json::to_string_pretty(&obj)
            .map_err(|e| format!("序列化远程主机配置失败：{e}"))?;

        let tmp = parent.join(format!("{HOSTS_FILE}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let res = (|| -> std::io::Result<()> {
            let mut f = create_new_private(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            fs::rename(&tmp, &self.file)?;
            sync_directory(parent)
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res.map_err(|e| format!("写入远程主机配置失败：{e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn host_validation_refuses_ssh_options_and_builds_fixed_argv() {
        assert!(!valid_draft(&HostDraft {
            name: "ws".into(),
            address: "-oProxyCommand=touch x".into(),
            ..Default::default()
        }));
        assert!(!valid_draft(&HostDraft {
            name: "ws".into(),
            address: "ws".into(),
            user: Some("-l".into()),
            ..Default::default()
        }));
        assert!(!valid_draft(&HostDraft {
            name: "ws".into(),
            address: "ws lan".into(),
            ..Default::default()
        }));
        assert!(!valid_draft(&HostDraft {
            name: "ws".into(),
            address: "ws".into(),
            port: Some(0),
            ..Default::default()
        }));
        assert!(!valid_draft(&HostDraft {
            name: "ws".into(),
            address: "ws".into(),
            command: Some("bridge\nrm -rf ~".into()),
            ..Default::default()
        }));
        assert!(valid_draft(&HostDraft {
            name: "ws".into(),
            address: "192.168.1.20".into(),
            user: Some("dev".into()),
            port: Some(22),
            command: None,
            ssh_compression: None,
        }));

        let draft = HostDraft {
            name: "ws".into(),
            address: "ws.lan".into(),
            ..Default::default()
        };
        let args = ssh_args(&draft, "0.3.0-dev", None, None);
        assert!(args.contains(&"BatchMode=yes".to_owned()));
        assert!(args.contains(&"Compression=yes".to_owned()));
        assert_eq!(
            &args[args.len() - 3..],
            &[
                "--".to_owned(),
                "ws.lan".to_owned(),
                "\"$HOME/.local/share/tarmac/0.3.0-dev/tarmac\" bridge".to_owned(),
            ]
        );
    }

    #[test]
    fn option_path_quotes_spaces_and_normalizes_windows_separators() {
        assert_eq!(
            option_path(
                Path::new("C:\\Users\\Jane Doe\\.ssh\\tarmac_known_hosts"),
                Platform::Windows
            ),
            "\"C:/Users/Jane Doe/.ssh/tarmac_known_hosts\""
        );
        assert_eq!(
            option_path(
                Path::new("C:\\Users\\dev\\.ssh\\known_hosts"),
                Platform::Windows
            ),
            "C:/Users/dev/.ssh/known_hosts"
        );
        assert_eq!(
            option_path(Path::new("/home/dev/a\\b"), Platform::Linux),
            "/home/dev/a\\b"
        );
    }

    #[test]
    fn host_store_roundtrips_drops_invalid_and_rejects_corrupt() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("tarmac-app").join("hosts.json");
        let store = HostStore::from_file(file.clone());
        assert_eq!(store.load().unwrap(), Vec::<HostConfig>::new());

        let id = new_host_id();
        assert!(valid_host_id(&id));
        let entry = HostConfig {
            id: id.clone(),
            name: "ws".into(),
            address: "192.168.1.20".into(),
            user: Some("dev".into()),
            port: Some(22),
            command: None,
            ssh_compression: Some(false),
        };
        store.save(std::slice::from_ref(&entry)).unwrap();
        let args = ssh_args(&HostDraft::from_config(&entry), "0.3.0-dev", None, None);
        assert!(args.contains(&"Compression=no".to_owned()));
        assert_eq!(store.load().unwrap(), vec![entry]);

        fs::write(
            &file,
            serde_json::json!({
                "v": 1,
                "hosts": [
                    { "id": id, "name": "ws", "address": "ws" },
                    { "id": "local", "name": "x", "address": "x" },
                    { "id": new_host_id(), "name": "bad", "address": "-oProxyCommand=x" }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, id);
        assert_eq!(split_id("s1"), ("local", "s1"));
        assert_eq!(split_id("h1234abcd:s1"), ("h1234abcd", "s1"));

        fs::write(&file, "{broken").unwrap();
        assert!(store.load().is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{broken");
    }
}
