//! Project file service of protocol v5 (docs/app-rust-spec.md section 14): checks that a
//! request's root is a Tarmac session's directory, then runs the request on the blocking pool
//! (at most [`FS_CONCURRENCY`] at a time) so that hook replies never wait on file work.

mod git;
mod ops;
mod search;
mod watch;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use tarmac_proto::{FS_CONCURRENCY, FsErrorCode, Request, SessionInfo};
use tarmac_sys::project::{BoundaryError, ProjectRoot};
use tokio::sync::Semaphore;

use crate::peer::PeerHandle;

/// A rejected file request: the error code and a detail message (section 14.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsFailure {
    pub code: FsErrorCode,
    pub message: String,
}

impl FsFailure {
    pub fn new(code: FsErrorCode, message: impl Into<String>) -> Self {
        FsFailure {
            code,
            message: message.into(),
        }
    }
}

impl From<BoundaryError> for FsFailure {
    fn from(error: BoundaryError) -> Self {
        match error {
            BoundaryError::NotFound => FsFailure::new(FsErrorCode::NotFound, error.to_string()),
            BoundaryError::Outside => FsFailure::new(FsErrorCode::OutsideRoot, error.to_string()),
            BoundaryError::Io(error) => FsFailure::new(FsErrorCode::Io, error.to_string()),
        }
    }
}

pub type FsResult<T> = Result<T, FsFailure>;

/// One running search per connection: its id and cancellation flag.
type RunningSearch = (String, Arc<AtomicBool>);

pub struct FileService {
    limiter: Arc<Semaphore>,
    versions: Arc<ops::VersionCache>,
    watches: watch::WatchHub,
    searches: Arc<StdMutex<HashMap<u64, RunningSearch>>>,
}

impl Default for FileService {
    fn default() -> Self {
        Self::new()
    }
}

impl FileService {
    pub fn new() -> Self {
        FileService {
            limiter: Arc::new(Semaphore::new(FS_CONCURRENCY)),
            versions: Arc::new(ops::VersionCache::default()),
            watches: watch::WatchHub::default(),
            searches: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    /// Answers one file request from `peer`; `sessions` is the daemon's session list, whose
    /// directories are the only accepted project roots.
    pub async fn handle(
        &self,
        peer: &Arc<PeerHandle>,
        request: Request,
        sessions: Vec<SessionInfo>,
    ) -> FsResult<Value> {
        if let Request::FsSearchCancel { search_id } = &request {
            self.cancel_search(peer.id, Some(search_id));
            return Ok(Value::Null);
        }
        if let Request::FsWatch { root, paths, .. } = &request
            && paths.is_empty()
        {
            self.watches.clear(peer.id, root);
            return Ok(Value::Null);
        }
        let Some(client_root) = root_of(&request).map(str::to_owned) else {
            return Err(FsFailure::new(FsErrorCode::Io, "not a file request"));
        };
        let permit = Arc::clone(&self.limiter)
            .acquire_owned()
            .await
            .map_err(|_| FsFailure::new(FsErrorCode::Io, "daemon shutting down"))?;
        let check_root = client_root.clone();
        let root = blocking(move || allowed_root(&check_root, &sessions)).await?;
        match request {
            Request::FsWatch {
                paths, coalesce_ms, ..
            } => {
                drop(permit);
                self.watches
                    .set(peer, client_root, root, paths, coalesce_ms)?;
                Ok(Value::Null)
            }
            Request::FsSearch {
                search_id,
                query,
                regex,
                case_sensitive,
                ..
            } => {
                drop(permit);
                if !tarmac_proto::valid_search_id(&search_id) {
                    return Err(FsFailure::new(FsErrorCode::Limit, "invalid searchId"));
                }
                self.cancel_search(peer.id, None);
                let cancel = Arc::new(AtomicBool::new(false));
                self.searches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(peer.id, (search_id.clone(), Arc::clone(&cancel)));
                let peer = Arc::clone(peer);
                let searches = Arc::clone(&self.searches);
                tokio::task::spawn_blocking(move || {
                    let request = search::SearchRequest {
                        search_id: search_id.clone(),
                        query,
                        regex,
                        case_sensitive,
                    };
                    search::run(&peer, &root, &request, &cancel);
                    let mut running = searches.lock().unwrap_or_else(|e| e.into_inner());
                    if running
                        .get(&peer.id)
                        .is_some_and(|(id, _)| *id == search_id)
                    {
                        running.remove(&peer.id);
                    }
                });
                Ok(Value::Null)
            }
            other => {
                let versions = Arc::clone(&self.versions);
                let result = blocking(move || ops::dispatch(&root, other, &versions)).await;
                drop(permit);
                result
            }
        }
    }

    /// Stops a peer's search: any, or only the one with `search_id`.
    fn cancel_search(&self, peer_id: u64, search_id: Option<&str>) {
        let mut running = self.searches.lock().unwrap_or_else(|e| e.into_inner());
        let matches = running
            .get(&peer_id)
            .is_some_and(|(id, _)| search_id.is_none_or(|wanted| wanted == id));
        if matches && let Some((_, cancel)) = running.remove(&peer_id) {
            cancel.store(true, Ordering::Release);
        }
    }

    /// Releases the watches and stops the search of a closed connection.
    pub fn peer_closed(&self, peer_id: u64) {
        self.watches.peer_closed(peer_id);
        self.cancel_search(peer_id, None);
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> FsResult<T> + Send + 'static,
) -> FsResult<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| FsFailure::new(FsErrorCode::Io, error.to_string()))?
}

fn root_of(request: &Request) -> Option<&str> {
    match request {
        Request::FsProject { root }
        | Request::FsList { root, .. }
        | Request::FsStat { root, .. }
        | Request::FsRead { root, .. }
        | Request::FsWrite { root, .. }
        | Request::FsCreate { root, .. }
        | Request::FsRename { root, .. }
        | Request::FsDelete { root, .. }
        | Request::FsWatch { root, .. }
        | Request::GitStatus { root }
        | Request::GitDiff { root, .. }
        | Request::GitLog { root, .. }
        | Request::GitShow { root, .. }
        | Request::FsSearch { root, .. }
        | Request::FsIndex { root } => Some(root),
        _ => None,
    }
}

/// The project root, accepted only when it is a session's directory: where it was created, its
/// restore record, or a live session's foreground directory (section 14.2).
fn allowed_root(root: &str, sessions: &[SessionInfo]) -> FsResult<ProjectRoot> {
    let not_project = || {
        FsFailure::new(
            FsErrorCode::NotProject,
            "root is not the directory of a session",
        )
    };
    if !Path::new(root).is_absolute() {
        return Err(not_project());
    }
    let project = ProjectRoot::open(Path::new(root)).map_err(|_| not_project())?;
    let candidates = sessions.iter().flat_map(|session| {
        let live = session
            .foreground
            .as_ref()
            .filter(|_| session.alive)
            .map(|fg| fg.cwd.as_str());
        [
            Some(session.cwd.as_str()),
            session.restore.as_ref().map(|r| r.cwd.as_str()),
            live,
        ]
        .into_iter()
        .flatten()
    });
    for candidate in candidates {
        if candidate == root
            || ProjectRoot::open(Path::new(candidate)).is_ok_and(|c| c.path() == project.path())
        {
            return Ok(project);
        }
    }
    Err(not_project())
}
