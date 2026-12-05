//! `fs-watch` (section 14.4): per connection and project, non-recursive watches on the declared
//! directories and files plus the repository's `.git` directory; changes are collected and sent
//! as one `fs-changed` event per coalescing interval. Dropping a set stops its watcher and timer.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tarmac_proto::{
    FS_COALESCE_MS, FS_WATCH_MAX_PATHS, FsErrorCode, Platform, ServerEvent, ServerFrame,
    validate_relative_path,
};
use tarmac_sys::project::ProjectRoot;

use super::ops::relative;
use super::{FsFailure, FsResult};
use crate::peer::PeerHandle;

#[derive(Default)]
struct Pending {
    paths: BTreeSet<String>,
    git: bool,
}

struct WatchSet {
    _watcher: RecommendedWatcher,
    flusher: tokio::task::JoinHandle<()>,
}

impl Drop for WatchSet {
    fn drop(&mut self) {
        self.flusher.abort();
    }
}

#[derive(Default)]
pub struct WatchHub {
    sets: StdMutex<HashMap<(u64, String), WatchSet>>,
}

/// The `.git` directory of the work tree containing `root`, if any.
fn git_dir(root: &Path) -> Option<PathBuf> {
    root.ancestors()
        .map(|dir| dir.join(".git"))
        .find(|candidate| candidate.is_dir())
}

impl WatchHub {
    pub fn clear(&self, peer_id: u64, client_root: &str) {
        let old = self
            .sets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(peer_id, client_root.to_owned()));
        drop(old);
    }

    /// Replaces the watch set of (`peer`, `client_root`); empty `paths` only removes it.
    pub fn set(
        &self,
        peer: &Arc<PeerHandle>,
        client_root: String,
        root: ProjectRoot,
        paths: Vec<String>,
        coalesce_ms: u32,
    ) -> FsResult<()> {
        if paths.len() > FS_WATCH_MAX_PATHS {
            return Err(FsFailure::new(
                FsErrorCode::Limit,
                format!("at most {FS_WATCH_MAX_PATHS} paths per project"),
            ));
        }
        for path in &paths {
            validate_relative_path(path, true, Platform::current())
                .map_err(|error| FsFailure::new(FsErrorCode::BadPath, error.to_string()))?;
        }
        let key = (peer.id, client_root.clone());
        self.clear(peer.id, &client_root);
        if paths.is_empty() {
            return Ok(());
        }
        let pending = Arc::new(StdMutex::new(Pending::default()));
        let root_path = root.path().to_path_buf();
        let git = git_dir(&root_path);
        let handler = {
            let pending = Arc::clone(&pending);
            let root_path = root_path.clone();
            let git = git.clone();
            move |result: notify::Result<notify::Event>| {
                let Ok(event) = result else { return };
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
                for path in event.paths {
                    if let Some(git) = &git
                        && path.starts_with(git)
                    {
                        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        if matches!(name, "HEAD" | "index") {
                            pending.git = true;
                        }
                        continue;
                    }
                    if let Some(rel) = relative(&root_path, &path) {
                        pending.paths.insert(rel);
                    }
                }
            }
        };
        let mut watcher = notify::recommended_watcher(handler)
            .map_err(|error| FsFailure::new(FsErrorCode::Io, error.to_string()))?;
        for rel in &paths {
            if let Ok((path, _)) = root.resolve_read(rel) {
                let _ = watcher.watch(&path, RecursiveMode::NonRecursive);
            }
        }
        if let Some(git) = &git {
            let _ = watcher.watch(git, RecursiveMode::NonRecursive);
        }
        let interval = Duration::from_millis(u64::from(
            coalesce_ms.clamp(*FS_COALESCE_MS.start(), *FS_COALESCE_MS.end()),
        ));
        let flusher = tokio::spawn(flush_loop(
            Arc::downgrade(peer),
            client_root,
            pending,
            interval,
        ));
        self.sets.lock().unwrap_or_else(|e| e.into_inner()).insert(
            key,
            WatchSet {
                _watcher: watcher,
                flusher,
            },
        );
        Ok(())
    }

    /// Drops every watch set of a closed connection.
    pub fn peer_closed(&self, peer_id: u64) {
        let removed: Vec<WatchSet> = {
            let mut sets = self.sets.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<(u64, String)> = sets
                .keys()
                .filter(|(id, _)| *id == peer_id)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| sets.remove(&key))
                .collect()
        };
        drop(removed);
    }
}

async fn flush_loop(
    peer: Weak<PeerHandle>,
    root: String,
    pending: Arc<StdMutex<Pending>>,
    interval: Duration,
) {
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let (paths, git) = {
            let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::mem::take(&mut pending.paths),
                std::mem::take(&mut pending.git),
            )
        };
        if paths.is_empty() && !git {
            continue;
        }
        let Some(peer) = peer.upgrade() else { break };
        if peer.is_closed() {
            break;
        }
        peer.send(&ServerFrame::Event(ServerEvent::FsChanged {
            root: root.clone(),
            paths: paths.into_iter().collect(),
            git,
        }));
    }
}
