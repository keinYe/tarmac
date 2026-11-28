//! Persisted project history (`<tarmac-app>/projects.json`), reading v1 legacy files directly.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tarmac_sys::files::{create_new_private, create_private_dir_all, sync_directory};

const STORED_LIMIT: usize = 50;
pub const PROJECTS_FILE: &str = "projects.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredProjects {
    #[serde(default = "default_version")]
    v: u32,
    #[serde(default)]
    recent: Vec<Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

fn default_version() -> u32 {
    1
}

/// Persists recently opened project directories in `<data_dir_parent>/projects.json`.
#[derive(Debug, Clone)]
pub struct ProjectStore {
    file: PathBuf,
}

impl ProjectStore {
    pub fn for_data_dir(data_dir: &Path) -> Self {
        let root = data_dir.parent().unwrap_or(data_dir);
        Self::from_file(root.join(PROJECTS_FILE))
    }

    pub fn from_file(file: PathBuf) -> Self {
        Self { file }
    }

    pub fn list(&self) -> Result<Vec<String>, String> {
        let raw = match fs::read_to_string(&self.file) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("项目历史读取失败：{err}")),
        };
        let parsed: Value =
            serde_json::from_str(&raw).map_err(|err| format!("项目历史读取失败：{err}"))?;
        let Some(recent) = parsed.get("recent").and_then(Value::as_array) else {
            return Err("项目历史格式无效".to_owned());
        };
        Ok(recent
            .iter()
            .filter_map(Value::as_str)
            .filter(|dir| is_stored_absolute(dir))
            .map(str::to_owned)
            .collect())
    }

    pub fn touch(&self, dir: &str) -> Result<Vec<String>, String> {
        self.update(|current| {
            if current.first().map(String::as_str) == Some(dir) {
                return None;
            }
            let mut next = Vec::with_capacity((current.len() + 1).min(STORED_LIMIT));
            next.push(dir.to_owned());
            for item in current {
                if item != dir {
                    next.push(item.clone());
                    if next.len() >= STORED_LIMIT {
                        break;
                    }
                }
            }
            Some(next)
        })
    }

    /// Empties project history except directories in `keep` (live sessions stay out of history
    /// while open and return when closed).
    pub fn clear(&self, keep: &[String]) -> Result<Vec<String>, String> {
        self.update(|current| {
            let next: Vec<String> = current
                .iter()
                .filter(|dir| keep.iter().any(|k| k == *dir))
                .cloned()
                .collect();
            Some(next)
        })
    }

    fn update<F>(&self, mut change: F) -> Result<Vec<String>, String>
    where
        F: FnMut(&[String]) -> Option<Vec<String>>,
    {
        let (current, extra) = match fs::read_to_string(&self.file) {
            Ok(raw) => {
                let parsed: StoredProjects =
                    serde_json::from_str(&raw).map_err(|err| format!("项目历史读取失败：{err}"))?;
                let list: Vec<String> = parsed
                    .recent
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|dir| is_stored_absolute(dir))
                    .map(str::to_owned)
                    .collect();
                (list, parsed.extra)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Vec::new(), Map::new()),
            Err(err) => return Err(format!("项目历史读取失败：{err}")),
        };

        let Some(next) = change(&current) else {
            return Ok(current);
        };
        let parent = self
            .file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| "项目历史路径无效".to_owned())?;
        create_private_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;

        let mut obj = extra;
        obj.insert("v".to_owned(), Value::from(1));
        obj.insert(
            "recent".to_owned(),
            Value::Array(next.iter().cloned().map(Value::String).collect()),
        );
        let content =
            serde_json::to_string(&obj).map_err(|e| format!("项目历史序列化失败：{e}"))?;
        let tmp = parent.join(format!("{PROJECTS_FILE}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let write_res = (|| -> std::io::Result<()> {
            let mut file = create_new_private(&tmp)?;
            file.write_all(content.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&tmp, &self.file)?;
            sync_directory(parent)
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_res.map_err(|e| format!("项目历史写入失败：{e}"))?;
        Ok(next)
    }
}

fn is_stored_absolute(dir: &str) -> bool {
    dir.starts_with('/') || Path::new(dir).is_absolute()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn project_history_keeps_most_recent_first_dedupes_and_rejects_corrupt_without_overwrite() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("electron").join("projects.json");
        let store = ProjectStore::from_file(file.clone());
        assert_eq!(store.list().unwrap(), Vec::<String>::new());

        let a = dir.path().join("a").to_string_lossy().into_owned();
        let b = dir.path().join("b").to_string_lossy().into_owned();
        store.touch(&a).unwrap();
        store.touch(&b).unwrap();
        store.touch(&a).unwrap();
        assert_eq!(
            ProjectStore::from_file(file.clone()).list().unwrap(),
            vec![a, b]
        );

        fs::write(&file, "not json").unwrap();
        assert!(ProjectStore::from_file(file.clone()).list().is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "not json");
    }

    #[test]
    fn clearing_project_history_keeps_only_open_directories() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("projects.json");
        let store = ProjectStore::from_file(file.clone());
        let a = dir.path().join("a").to_string_lossy().into_owned();
        let b = dir.path().join("b").to_string_lossy().into_owned();
        let c = dir.path().join("c").to_string_lossy().into_owned();
        for item in [&a, &b, &c] {
            store.touch(item).unwrap();
        }
        store.clear(std::slice::from_ref(&b)).unwrap();
        assert_eq!(ProjectStore::from_file(file).list().unwrap(), vec![b]);
        store.clear(&[]).unwrap();
        assert_eq!(store.list().unwrap(), Vec::<String>::new());
        store.touch(&a).unwrap();
        assert_eq!(store.list().unwrap(), vec![a]);
    }

    #[test]
    fn project_history_preserves_posix_paths_and_ignores_relative_entries() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("projects-remote.json");
        fs::write(
            &file,
            "{\"v\":1,\"recent\":[\"/home/me/app\",\"relative/dir\",\"/home/me/other\"]}\n",
        )
        .unwrap();
        let store = ProjectStore::from_file(file);
        assert_eq!(
            store.list().unwrap(),
            vec!["/home/me/app".to_owned(), "/home/me/other".to_owned()]
        );

        let updated = store.touch("/home/me/new").unwrap();
        assert_eq!(
            updated,
            vec![
                "/home/me/new".to_owned(),
                "/home/me/app".to_owned(),
                "/home/me/other".to_owned(),
            ]
        );

        let cleared = store.clear(&["/home/me/app".to_owned()]).unwrap();
        assert_eq!(cleared, vec!["/home/me/app".to_owned()]);
    }
}
