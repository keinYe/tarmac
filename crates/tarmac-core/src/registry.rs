//! Persisted session registry (`<data_dir>/registry.json`), compatible with legacy v1, v2 and
//! v3 files while continuing to write `"v": 3` and preserving unknown fields (spec section 4.2).

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tarmac_proto::{HistoryView, HookHealth, Provider, SessionInfo, SessionRestore};
use tarmac_sys::files;
use tokio::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectedHistory {
    pub provider: Provider,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tarmac_session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RestoredEntry {
    pub session: SessionInfo,
    pub selected_history: Option<SelectedHistory>,
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct RegistrySnapshot {
    pub root_extra: Map<String, Value>,
    pub entries: Vec<RestoredEntry>,
    pub migrated_v1: bool,
}

impl RegistrySnapshot {
    pub fn empty() -> Self {
        Self {
            root_extra: Map::new(),
            entries: Vec::new(),
            migrated_v1: false,
        }
    }
}

/// Sanitizes a persisted `SessionInfo` on daemon startup: processes and live hooks are never
/// assumed alive across a daemon restart.
pub fn sanitize_restored_session(mut session: SessionInfo) -> SessionInfo {
    session.alive = false;
    session.agent = None;
    session.usage = None;
    session.usage_error = None;
    session.hooks = HookHealth {
        configured: false,
        verified: false,
        source: None,
        config_error: None,
        last_success_at: None,
        error: None,
    };
    session.history = HistoryView {
        records: Vec::new(),
        read_seq: 0,
        unread: 0,
        captured_since: None,
        error: None,
        display_note: None,
    };
    session
}

/// Loads `<data_dir>/registry.json`, supporting v1, v2 and v3. Missing file yields an empty
/// snapshot; corrupt or unknown formats return an error without touching the file on disk.
pub fn load_registry(data_dir: &Path) -> Result<RegistrySnapshot, String> {
    let path = data_dir.join("registry.json");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(RegistrySnapshot::empty());
        }
        Err(error) => {
            return Err(format!("registry.json 无法读取，已保留原文件：{error}"));
        }
    };
    let Value::Object(mut root) = serde_json::from_str::<Value>(&raw)
        .map_err(|error| format!("registry.json 无法读取，已保留原文件：{error}"))?
    else {
        return Err("registry.json 结构不兼容，已保留原文件".to_owned());
    };
    let version = root.get("v").and_then(Value::as_u64);
    let mut root_extra = root.clone();
    root_extra.remove("v");
    root_extra.remove("sessions");
    root_extra.remove("session");
    root_extra.remove("selectedHistory");

    match version {
        Some(2) | Some(3) => {
            let Some(Value::Array(items)) = root.remove("sessions") else {
                return Err("registry.json 缺少 sessions 数组，已保留原文件".to_owned());
            };
            let mut entries = Vec::with_capacity(items.len());
            for item in items {
                entries.push(parse_entry(item)?);
            }
            Ok(RegistrySnapshot {
                root_extra,
                entries,
                migrated_v1: false,
            })
        }
        Some(1) => {
            let session_val = root.remove("session");
            let selected_val = root.remove("selectedHistory");
            match session_val {
                Some(Value::Null) => Ok(RegistrySnapshot {
                    root_extra,
                    entries: Vec::new(),
                    migrated_v1: true,
                }),
                Some(Value::Object(session_obj)) => {
                    let mut entry_obj = Map::new();
                    entry_obj.insert("session".to_owned(), Value::Object(session_obj));
                    if let Some(selected) = selected_val {
                        entry_obj.insert("selectedHistory".to_owned(), selected);
                    }
                    let entry = parse_entry(Value::Object(entry_obj))?;
                    Ok(RegistrySnapshot {
                        root_extra,
                        entries: vec![entry],
                        migrated_v1: true,
                    })
                }
                _ => Err("registry.json v1 缺少 session，已保留原文件".to_owned()),
            }
        }
        other => {
            let display = match other {
                Some(v) => v.to_string(),
                None => root
                    .get("v")
                    .map_or_else(|| "undefined".to_owned(), Value::to_string),
            };
            Err(format!(
                "registry.json 版本 {display} 不受支持，已保留原文件"
            ))
        }
    }
}

fn parse_entry(item: Value) -> Result<RestoredEntry, String> {
    let Value::Object(mut obj) = item else {
        return Err("registry.json 会话条目无效，已保留原文件".to_owned());
    };
    let Some(session_val) = obj.remove("session") else {
        return Err("registry.json 会话条目无效，已保留原文件".to_owned());
    };
    let Some(session_obj) = session_val.as_object() else {
        return Err("registry.json 会话条目无效，已保留原文件".to_owned());
    };
    if !session_obj
        .get("sessionId")
        .and_then(Value::as_str)
        .is_some()
        || !session_obj
            .get("instanceId")
            .and_then(Value::as_str)
            .is_some()
    {
        return Err("registry.json 会话条目无效，已保留原文件".to_owned());
    }
    let session: SessionInfo = serde_json::from_value(session_val)
        .map_err(|_| "registry.json 会话条目无效，已保留原文件".to_owned())?;
    let was_alive = session.alive;
    let orig_agent = session.agent.clone();
    let orig_fg = session.foreground.clone();
    let selected_history = match obj.remove("selectedHistory") {
        None | Some(Value::Null) => None,
        Some(val) => serde_json::from_value::<SelectedHistory>(val).ok(),
    };
    let mut sanitized = sanitize_restored_session(session);
    sanitized.restore = match sanitized.restore.take() {
        Some(mut restore) => {
            restore.cwd_exists = None;
            restore.restorable = was_alive || restore.restorable;
            if restore.cwd.is_empty() {
                restore.cwd = sanitized.cwd.clone();
            }
            restore.restorable.then_some(restore)
        }
        None if was_alive => Some(SessionRestore {
            cwd: sanitized.cwd.clone(),
            provider: orig_agent
                .as_ref()
                .map(|a| a.provider)
                .or_else(|| orig_fg.as_ref().and_then(|f| f.provider)),
            agent_session_id: orig_agent
                .map(|a| a.agent_session_id)
                .or_else(|| selected_history.as_ref().map(|h| h.id.clone())),
            profile: orig_fg.and_then(|f| f.profile),
            ambiguous: false,
            restorable: true,
            cwd_exists: None,
        }),
        None => None,
    };
    Ok(RestoredEntry {
        session: sanitized,
        selected_history,
        extra: obj,
    })
}

/// Serializes entries back into `registry.json` format (`"v": 3`), preserving unknown top-level
/// and per-entry fields.
pub fn serialize_registry(
    root_extra: &Map<String, Value>,
    entries: &[RestoredEntry],
) -> Result<String, String> {
    let mut root = root_extra.clone();
    root.insert("v".to_owned(), Value::from(3u64));
    let mut sessions = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut obj = entry.extra.clone();
        let mut session = entry.session.clone();
        session.history = HistoryView {
            records: Vec::new(),
            read_seq: 0,
            unread: 0,
            captured_since: None,
            error: None,
            display_note: None,
        };
        let session_val = serde_json::to_value(&session).map_err(|e| e.to_string())?;
        obj.insert("session".to_owned(), session_val);
        if let Some(selected) = &entry.selected_history {
            obj.insert(
                "selectedHistory".to_owned(),
                serde_json::to_value(selected).map_err(|e| e.to_string())?,
            );
        } else {
            obj.remove("selectedHistory");
        }
        sessions.push(Value::Object(obj));
    }
    root.insert("sessions".to_owned(), Value::Array(sessions));
    let mut json = serde_json::to_string(&Value::Object(root)).map_err(|e| e.to_string())?;
    json.push('\n');
    Ok(json)
}

/// Single-writer coalescing persistence for `registry.json`.
#[derive(Debug)]
pub struct RegistryStore {
    data_dir: std::path::PathBuf,
    revision: AtomicU64,
    write_lock: Mutex<()>,
    root_extra: std::sync::Mutex<Map<String, Value>>,
}

impl RegistryStore {
    pub fn new(data_dir: std::path::PathBuf, root_extra: Map<String, Value>) -> Arc<Self> {
        Arc::new(Self {
            data_dir,
            revision: AtomicU64::new(0),
            write_lock: Mutex::new(()),
            root_extra: std::sync::Mutex::new(root_extra),
        })
    }

    pub fn set_root_extra(&self, extra: Map<String, Value>) {
        *self.root_extra.lock().unwrap_or_else(|e| e.into_inner()) = extra;
    }

    pub fn bump_revision(&self) -> u64 {
        self.revision.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Writes `snapshot_fn()` atomically until no newer revision arrived during the write.
    pub async fn persist_with<F>(&self, mut snapshot_fn: F) -> Result<(), String>
    where
        F: FnMut() -> Vec<RestoredEntry>,
    {
        self.bump_revision();
        let _guard = self.write_lock.lock().await;
        let mut written = 0u64;
        loop {
            let rev = self.revision.load(Ordering::SeqCst);
            if written == rev {
                return Ok(());
            }
            let entries = snapshot_fn();
            let extra = self
                .root_extra
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let content = serialize_registry(&extra, &entries)?;
            let dir = self.data_dir.clone();
            tokio::task::spawn_blocking(move || write_atomic(&dir, content.as_bytes()))
                .await
                .map_err(|e| e.to_string())??;
            written = rev;
        }
    }
}

fn write_atomic(data_dir: &Path, content: &[u8]) -> Result<(), String> {
    let tmp = data_dir.join("registry.tmp");
    let _ = fs::remove_file(&tmp);
    let mut file = files::create_new_private(&tmp).map_err(|e| e.to_string())?;
    file.write_all(content).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(&tmp, data_dir.join("registry.json")).map_err(|e| e.to_string())?;
    files::sync_directory(data_dir).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy_fixture(name: &str, dest: &Path) {
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
            .join("registry.json");
        fs::copy(src, dest.join("registry.json")).expect("copy fixture");
    }

    #[test]
    fn loads_legacy_v1_v2_v3_preserves_unknown_fields_and_sanitizes() {
        let dir_v1 = tempfile::tempdir().expect("tempdir");
        copy_fixture("legacy_v1", dir_v1.path());
        let snap1 = load_registry(dir_v1.path()).expect("v1 should load");
        assert!(snap1.migrated_v1);
        assert_eq!(
            snap1.root_extra.get("extraTop"),
            Some(&Value::from("keep-me"))
        );
        assert_eq!(snap1.entries.len(), 1);
        assert!(!snap1.entries[0].session.alive);
        assert!(!snap1.entries[0].session.hooks.verified);
        assert_eq!(
            snap1.entries[0]
                .selected_history
                .as_ref()
                .map(|s| s.id.as_str()),
            Some("agent-session")
        );
        let written1: Value =
            serde_json::from_str(&serialize_registry(&snap1.root_extra, &snap1.entries).unwrap())
                .unwrap();
        assert_eq!(written1.get("v"), Some(&Value::from(3u64)));
        assert_eq!(written1.get("extraTop"), Some(&Value::from("keep-me")));

        let dir_v2 = tempfile::tempdir().expect("tempdir");
        copy_fixture("legacy_v2", dir_v2.path());
        let snap2 = load_registry(dir_v2.path()).expect("v2 should load");
        assert!(!snap2.migrated_v1);
        assert_eq!(
            snap2.root_extra.get("unknownRoot"),
            Some(&Value::from(true))
        );
        assert_eq!(
            snap2.entries[0].extra.get("customField"),
            Some(&Value::from("preserve-me"))
        );
        assert!(!snap2.entries[0].session.alive);
        assert!(snap2.entries[0].session.agent.is_none());
        assert!(!snap2.entries[0].session.hooks.verified);
        let written2: Value =
            serde_json::from_str(&serialize_registry(&snap2.root_extra, &snap2.entries).unwrap())
                .unwrap();
        assert_eq!(written2["sessions"][0]["customField"], "preserve-me");

        let dir_v3 = tempfile::tempdir().expect("tempdir");
        copy_fixture("legacy_v3", dir_v3.path());
        let snap3 = load_registry(dir_v3.path()).expect("v3 should load");
        assert!(!snap3.migrated_v1);
        assert_eq!(snap3.entries[0].session.origin.as_deref(), Some("my-bot"));
        assert_eq!(snap3.entries[0].session.cols, 120);
        assert_eq!(snap3.entries[0].session.rows, 40);
    }

    #[test]
    fn corrupt_or_unsupported_registry_fails_without_discarding_disk_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("registry.json");
        fs::write(&path, "{not json").unwrap();
        assert!(load_registry(dir.path()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not json");

        fs::write(&path, r#"{"v":99,"sessions":[]}"#).unwrap();
        let err = load_registry(dir.path()).unwrap_err();
        assert!(err.contains("99"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            r#"{"v":99,"sessions":[]}"#
        );
    }
}
