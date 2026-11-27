//! Uploaded images for remote sessions (`<data_dir>/uploads/<sessionId>/`), ported from
//! `packages/daemon/src/uploads.ts`.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use tarmac_proto::{UPLOAD_MAX_BYTES, UPLOAD_PART_BYTES, UploadKind, valid_upload_id};
use tarmac_sys::files;
use tokio::sync::Mutex;

use crate::time::{compact_stamp, now_ms};

#[derive(Debug)]
struct Pending {
    session_id: String,
    kind: UploadKind,
    parts: u32,
    next: u32,
    bytes: usize,
    file: PathBuf,
}

#[derive(Debug)]
pub struct UploadStore {
    root: PathBuf,
    state: Mutex<HashMap<String, Pending>>,
}

fn kind_ext(kind: UploadKind) -> &'static str {
    match kind {
        UploadKind::Png => "png",
        UploadKind::Jpg => "jpg",
        UploadKind::Gif => "gif",
        UploadKind::Webp => "webp",
    }
}

impl UploadStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            state: Mutex::new(HashMap::new()),
        }
    }

    pub fn root(&self) -> &PathBuf {
        &self.root
    }

    /// Writes one part of an upload. Returns `Ok(Some(saved_path))` when the final part finishes.
    pub async fn write(
        &self,
        session_id: &str,
        upload_id: &str,
        kind: UploadKind,
        part: u32,
        parts: u32,
        data: &[u8],
    ) -> Result<Option<String>, String> {
        let max_parts = UPLOAD_MAX_BYTES.div_ceil(UPLOAD_PART_BYTES) as u32;
        if !valid_upload_id(upload_id)
            || parts < 1
            || parts > max_parts
            || part >= parts
            || data.is_empty()
            || data.len() > UPLOAD_PART_BYTES
        {
            return Err("invalid upload".to_owned());
        }
        let mut pending = self.state.lock().await;
        if part == 0 {
            if pending.contains_key(upload_id) {
                return Err("upload already started".to_owned());
            }
            let dir = self.root.join(session_id);
            files::create_private_dir_all(&dir).map_err(|e| e.to_string())?;
            let entry = Pending {
                session_id: session_id.to_owned(),
                kind,
                parts,
                next: 0,
                bytes: 0,
                file: dir.join(format!("{upload_id}.part")),
            };
            pending.insert(upload_id.to_owned(), entry);
        } else {
            let valid = pending.get(upload_id).is_some_and(|entry| {
                entry.session_id == session_id
                    && entry.kind == kind
                    && entry.parts == parts
                    && entry.next == part
            });
            if !valid {
                return Err("upload part out of order".to_owned());
            }
        }
        let entry = pending.get_mut(upload_id).expect("inserted or verified");
        let outcome = (|| -> Result<Option<String>, String> {
            if entry.bytes + data.len() > UPLOAD_MAX_BYTES {
                return Err("upload too large".to_owned());
            }
            let mut file = if part == 0 {
                files::create_new_private(&entry.file).map_err(|e| e.to_string())?
            } else {
                files::open_private_append(&entry.file).map_err(|e| e.to_string())?
            };
            file.write_all(data).map_err(|e| e.to_string())?;
            drop(file);
            entry.bytes += data.len();
            entry.next += 1;
            if entry.next < parts {
                return Ok(None);
            }
            let saved = entry.file.with_file_name(format!(
                "{}-{}.{}",
                compact_stamp(now_ms()),
                &upload_id[..8],
                kind_ext(kind)
            ));
            fs::rename(&entry.file, &saved).map_err(|e| e.to_string())?;
            Ok(Some(saved.display().to_string()))
        })();
        match outcome {
            Ok(Some(saved)) => {
                pending.remove(upload_id);
                Ok(Some(saved))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                if let Some(failed) = pending.remove(upload_id) {
                    let _ = fs::remove_file(&failed.file);
                }
                Err(error)
            }
        }
    }

    pub async fn clear_session(&self, session_id: &str) {
        let mut pending = self.state.lock().await;
        pending.retain(|_, entry| entry.session_id != session_id);
        let _ = fs::remove_dir_all(self.root.join(session_id));
    }

    pub async fn clear_all(&self) {
        let mut pending = self.state.lock().await;
        pending.clear();
        let _ = fs::remove_dir_all(&self.root);
    }
}
