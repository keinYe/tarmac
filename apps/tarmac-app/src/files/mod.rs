//! Project file browser (docs/app-rust-spec.md section 15): per-project state, the requests it
//! needs, and their results. Requests are queued in an outbox with a ticket; `TarmacAppView`
//! sends them through the local or remote daemon connection and feeds the results back. Pure
//! logic with no GPUI types, so it is unit-tested; `view` renders it.

pub mod changes;
pub mod client;
pub mod diff;
pub mod editor;
pub mod local;
pub mod ops;
pub mod preview;
pub mod search;
pub mod ui;
pub mod view;
pub mod window;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tarmac_proto::{
    CreateKind, DeleteMode, DirEntry, DirListing, EntryKind, FS_COALESCE_LOCAL_MS,
    FS_COALESCE_REMOTE_MS, FS_EDIT_MAX_BYTES, FS_OPEN_MAX_BYTES, FS_READ_CHUNK_BYTES, FileChunk,
    FileStat, GitFileStatus, GitStatusResult, ProjectInfo, Request, result_as,
};

use crate::remote::config::LOCAL_HOST;
use changes::ChangeTracker;
use client::{FileError, FileResult};

/// A project: the host it lives on and its root as the sidebar shows it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProjectKey {
    pub host: String,
    pub root: String,
}

impl ProjectKey {
    pub fn new(host: impl Into<String>, root: impl Into<String>) -> Self {
        ProjectKey {
            host: host.into(),
            root: root.into(),
        }
    }

    pub fn is_remote(&self) -> bool {
        self.host != LOCAL_HOST
    }

    /// The last path segment, used as the project name.
    pub fn name(&self) -> String {
        crate::sidebar::model::base_name(&self.root)
    }
}

/// How a tab shows its file (spec section 15.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabMode {
    Edit,
    Preview,
    Split,
    Diff,
}

impl TabMode {
    pub fn as_str(self) -> &'static str {
        match self {
            TabMode::Edit => "edit",
            TabMode::Preview => "preview",
            TabMode::Split => "split",
            TabMode::Diff => "diff",
        }
    }

    fn parse(text: &str) -> Option<TabMode> {
        [
            TabMode::Edit,
            TabMode::Preview,
            TabMode::Split,
            TabMode::Diff,
        ]
        .into_iter()
        .find(|mode| mode.as_str() == text)
    }

    /// Markdown opens as a preview; everything else in the editor.
    pub fn default_for(path: &str) -> TabMode {
        if extension(path).eq_ignore_ascii_case("md") {
            TabMode::Preview
        } else {
            TabMode::Edit
        }
    }
}

pub fn extension(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rfind('.') {
        Some(at) if at > 0 => &name[at + 1..],
        _ => "",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabContent {
    Loading {
        received: Vec<u8>,
        size: u64,
        version: String,
    },
    Text {
        text: String,
        version: String,
        size: u64,
        bom: bool,
        /// Not UTF-8: shown with replacement characters, read-only.
        lossy: bool,
        /// Most line breaks are `\r\n`; saving writes every break that way.
        crlf: bool,
        /// The file mixes `\r\n` and `\n` (shown in the status bar).
        mixed: bool,
    },
    /// A previewed image (section 15.3).
    Image {
        image: Arc<gpui::Image>,
        version: String,
        size: u64,
    },
    Binary {
        size: u64,
    },
    TooLarge {
        size: u64,
    },
    Missing,
    Failed(String),
}

impl TabContent {
    /// The disk version shown, for content read completely.
    pub fn version(&self) -> Option<&str> {
        match self {
            TabContent::Text { version, .. } | TabContent::Image { version, .. } => Some(version),
            _ => None,
        }
    }
}

/// The disk version of a file whose tab is in conflict, read for "view diff" (section 15.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskCopy {
    Loading(Vec<u8>),
    Ready(String),
    Failed(String),
}

/// The file list of a project for quick open (`fs-index`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexState {
    Loading,
    Ready {
        paths: Arc<Vec<String>>,
        truncated: bool,
        /// Files changed since it was read; it is read again the next time it is needed.
        stale: bool,
    },
    Failed(String),
}

/// The Git diff of a changed file (`git-diff`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffState {
    Loading,
    Ready {
        diff: Arc<diff::ParsedDiff>,
        binary: bool,
        truncated: bool,
    },
    Failed(String),
}

/// A full-text search of one project; hits arrive in batches as events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchState {
    pub id: String,
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub hits: Vec<tarmac_proto::SearchHit>,
    pub done: bool,
    pub total: u32,
    pub truncated: bool,
    pub error: Option<String>,
}

/// Where the editor goes once a file opened from a search or a link is shown: 1-based line,
/// and the char column and length of the match (0-based column).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorTarget {
    pub key: ProjectKey,
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub len: u32,
}

/// Recently opened files kept per project for quick open.
const RECENT_MAX: usize = 50;

/// An image referenced by a Markdown preview: a project file, or a network image the user
/// chose to load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asset {
    Loading(Vec<u8>),
    Ready(Arc<gpui::Image>),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab {
    pub path: String,
    pub mode: TabMode,
    pub content: TabContent,
    pub flags: TabFlags,
}

/// Editing state of a tab (spec sections 15.3 and 15.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabFlags {
    /// The editor holds changes not saved yet.
    pub dirty: bool,
    /// The file changed on disk while the tab had unsaved changes, or a save found it changed.
    pub conflict: bool,
    /// The file is gone from disk; saving creates it again.
    pub deleted: bool,
    /// Reloaded from disk since the tab was last activated.
    pub reloaded: bool,
    /// The next save replaces whatever is on disk ("keep mine").
    pub overwrite: bool,
    /// The last save failed with this message.
    pub error: Option<String>,
    /// The `TabContent::Text` version the editor currently shows.
    pub editor_version: String,
    /// Restored from `ui-state.json` and not read yet; dropped if the file is gone.
    pub restored: bool,
}

impl Tab {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// Read-only by size, encoding or project (spec section 15.3).
    pub fn read_only(&self, project_read_only: bool) -> bool {
        project_read_only
            || matches!(&self.content, TabContent::Text { size, lossy, .. } if *lossy || *size > FS_EDIT_MAX_BYTES)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirState {
    Loading,
    Loaded {
        entries: Vec<DirEntry>,
        truncated: bool,
    },
    Failed(String),
}

/// The views of the explorer column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideView {
    Files,
    Changes,
    Search,
}

impl SideView {
    fn as_str(self) -> &'static str {
        match self {
            SideView::Files => "files",
            SideView::Changes => "changes",
            SideView::Search => "search",
        }
    }

    fn parse(text: &str) -> SideView {
        match text {
            "changes" => SideView::Changes,
            "search" => SideView::Search,
            _ => SideView::Files,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectView {
    pub key: ProjectKey,
    pub info: Option<ProjectInfo>,
    pub error: Option<String>,
    pub dirs: HashMap<String, DirState>,
    pub expanded: BTreeSet<String>,
    pub git: HashMap<String, GitFileStatus>,
    pub git_available: bool,
    pub branch: Option<String>,
    pub tabs: Vec<Tab>,
    pub active: Option<usize>,
    pub side_view: SideView,
    pub tree_collapsed: bool,
}

impl ProjectView {
    fn new(key: ProjectKey) -> Self {
        ProjectView {
            key,
            info: None,
            error: None,
            dirs: HashMap::new(),
            expanded: BTreeSet::new(),
            git: HashMap::new(),
            git_available: false,
            branch: None,
            tabs: Vec::new(),
            active: None,
            side_view: SideView::Files,
            tree_collapsed: false,
        }
    }

    pub fn read_only(&self) -> bool {
        self.info.as_ref().is_some_and(|info| info.read_only)
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.active.and_then(|index| self.tabs.get(index))
    }

    /// Paths to watch: the root, expanded directories and open files (section 15.2).
    pub fn watch_paths(&self) -> Vec<String> {
        let mut paths: BTreeSet<String> = BTreeSet::new();
        paths.insert(String::new());
        paths.extend(self.expanded.iter().cloned());
        paths.extend(self.tabs.iter().map(|tab| tab.path.clone()));
        paths
            .into_iter()
            .take(tarmac_proto::FS_WATCH_MAX_PATHS)
            .collect()
    }

    /// Git status of a directory: any change below it.
    pub fn dir_has_changes(&self, dir: &str) -> bool {
        let prefix = format!("{dir}/");
        self.git.keys().any(|path| path.starts_with(&prefix))
    }
}

/// What a ticket was issued for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    Project(ProjectKey),
    List(ProjectKey, String),
    GitStatus(ProjectKey),
    /// `git-status` for the sidebar's count; not tied to an open file window.
    Changes(ProjectKey),
    Watch(ProjectKey, bool),
    Stat(ProjectKey, String),
    Read(ProjectKey, String, u64),
    Write(ProjectKey, String, String),
    /// "Save anyway": the disk version is read first, then written over.
    StatForOverwrite(ProjectKey, String, String),
    Asset(ProjectKey, String, u64),
    Disk(ProjectKey, String, u64),
    Index(ProjectKey),
    Diff(ProjectKey, String),
    Search(ProjectKey, String),
    SearchCancel(ProjectKey),
    Create(ProjectKey, String, CreateKind),
    Rename(ProjectKey, String, String),
    Delete(ProjectKey, String),
    /// Text written to a session (host, session id, label); not tied to a project.
    Insert(ProjectKey, String, String),
}

impl Pending {
    fn key(&self) -> &ProjectKey {
        match self {
            Pending::Project(key)
            | Pending::List(key, _)
            | Pending::GitStatus(key)
            | Pending::Changes(key)
            | Pending::Watch(key, _)
            | Pending::Stat(key, _)
            | Pending::Read(key, _, _)
            | Pending::Write(key, _, _)
            | Pending::StatForOverwrite(key, _, _)
            | Pending::Asset(key, _, _)
            | Pending::Disk(key, _, _)
            | Pending::Index(key)
            | Pending::Diff(key, _)
            | Pending::Search(key, _)
            | Pending::SearchCancel(key)
            | Pending::Create(key, _, _)
            | Pending::Rename(key, _, _)
            | Pending::Delete(key, _)
            | Pending::Insert(key, _, _) => key,
        }
    }

    fn is_view_read(&self) -> bool {
        matches!(
            self,
            Self::Project(_)
                | Self::List(..)
                | Self::GitStatus(_)
                | Self::Stat(..)
                | Self::Read(..)
                | Self::Asset(..)
                | Self::Disk(..)
                | Self::Diff(..)
        )
    }
}

/// A request for the app to send: to `host` (the local daemon or a remote host id).
#[derive(Debug, Clone, PartialEq)]
pub struct Outgoing {
    pub host: String,
    pub ticket: u64,
    pub request: Request,
}

/// Requests that got no answer within this time fail with `timeout`.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(35);
/// Git status of the showing project is refreshed this often: changes in directories that
/// are not expanded (not watched) still show up in the tree and the change list.
pub const GIT_REFRESH_LOCAL: Duration = Duration::from_secs(5);
pub const GIT_REFRESH_REMOTE: Duration = Duration::from_secs(10);
/// Tabs and expanded directories kept per project in `ui-state.json` (section 15.6).
const SAVED_TABS: usize = 30;
const SAVED_EXPANDED: usize = 200;

#[derive(Debug, Default)]
pub struct FileBrowser {
    pub projects: HashMap<ProjectKey, ProjectView>,
    /// The most recently focused project file browser (used by single-target actions).
    pub showing: Option<ProjectKey>,
    /// Projects currently displayed in independent file windows (may hold multiple projects
    /// concurrently side by side).
    pub open_windows: HashSet<ProjectKey>,
    /// The session last used in each project; "back to terminal" returns there.
    pub last_session: HashMap<ProjectKey, String>,
    next_ticket: u64,
    pending: HashMap<u64, (Pending, Instant)>,
    outbox: Vec<Outgoing>,
    /// Watch changes queued behind the in-flight request, with a refresh after renewal.
    watch_updates: HashMap<ProjectKey, bool>,
    git_requested: HashMap<ProjectKey, Instant>,
    /// Project images referenced by Markdown previews, by (project, path).
    pub assets: HashMap<(ProjectKey, String), Asset>,
    /// Network images by URL; present once some document allowed the URL.
    pub net_images: HashMap<String, Asset>,
    /// (project, document, URL) the user allowed to load.
    net_allowed: HashSet<(ProjectKey, String, String)>,
    /// File lists for quick open.
    pub index: HashMap<ProjectKey, IndexState>,
    /// Recently opened files per project, most recent first.
    pub recent: HashMap<ProjectKey, Vec<String>>,
    /// Git diffs of files shown in diff mode, by (project, path).
    pub diffs: HashMap<(ProjectKey, String), DiffState>,
    /// The full-text search of each project.
    pub searches: HashMap<ProjectKey, SearchState>,
    next_search: u64,
    /// Applied by the view once the target file's editor exists.
    pub cursor_target: Option<CursorTarget>,
    /// Hosts whose connection is down: their tabs keep unsaved edits but cannot save.
    offline: HashSet<String>,
    /// Messages for the user from file operations, shown by the App and drained.
    pub notices: Vec<String>,
    /// Renames done (project, from, to), so the view moves its editors along; drained.
    pub renames: Vec<(ProjectKey, String, String)>,
    /// Inserts that reached a session (session id, its label); drained by the App.
    pub inserted: Vec<(String, String)>,
    /// Disk versions read for conflict diffs, by (project, path).
    pub disk_copies: HashMap<(ProjectKey, String), DiskCopy>,
    /// Tabs to close once their save succeeds.
    close_after_save: HashSet<(ProjectKey, String)>,
    /// Projects to close once every save of theirs succeeds.
    close_project_after_save: HashSet<ProjectKey>,
    /// Set when something worth saving to `ui-state.json` changed.
    pub dirty: bool,
    /// Changed-file counts shown in the sidebar (section 15.10).
    pub changes: ChangeTracker,
    /// Branches read along with a Git status, `None` when HEAD is detached; drained by the App.
    pub branches: Vec<(ProjectKey, Option<String>)>,
}

impl FileBrowser {
    pub fn showing_view(&self) -> Option<&ProjectView> {
        self.showing.as_ref().and_then(|key| self.projects.get(key))
    }

    pub fn project_view(&self, key: &ProjectKey) -> Option<&ProjectView> {
        self.projects.get(key)
    }

    pub fn is_open(&self, key: &ProjectKey) -> bool {
        self.projects.contains_key(key)
    }

    /// Whether `key` is actively displayed (either as `showing` or in an independent file window).
    pub fn is_visible(&self, key: &ProjectKey) -> bool {
        self.showing.as_ref() == Some(key) || self.open_windows.contains(key)
    }

    /// All currently visible projects (deduplicated, deterministic order).
    fn visible_keys(&self) -> Vec<ProjectKey> {
        let mut set: BTreeSet<ProjectKey> = self.open_windows.iter().cloned().collect();
        if let Some(key) = &self.showing {
            set.insert(key.clone());
        }
        set.into_iter().collect()
    }

    /// Opens (or activates) a project's independent file window without hiding other open windows.
    pub fn open_window(&mut self, key: ProjectKey, session_id: Option<String>) {
        if let Some(session) = session_id {
            self.last_session.insert(key.clone(), session);
        }
        let fresh_project = !self.projects.contains_key(&key);
        let newly_opened = self.open_windows.insert(key.clone());
        self.projects
            .entry(key.clone())
            .or_insert_with(|| ProjectView::new(key.clone()));
        self.showing = Some(key.clone());
        self.dirty = true;
        if fresh_project {
            self.refresh_project(&key);
            self.request_watch(&key);
        } else if newly_opened {
            self.sync_watch(&key, true);
        } else if self.projects[&key].info.is_none() {
            self.refresh_project(&key);
        }
    }

    pub fn drain_outbox(&mut self) -> Vec<Outgoing> {
        std::mem::take(&mut self.outbox)
    }

    fn send(&mut self, key: &ProjectKey, pending: Pending, request: Request) {
        self.next_ticket += 1;
        let ticket = self.next_ticket;
        self.pending.insert(ticket, (pending, Instant::now()));
        self.outbox.push(Outgoing {
            host: key.host.clone(),
            ticket,
            request,
        });
    }

    /// Opens (or shows again) a project's file browser in single-view mode (covered by unit tests).
    #[cfg(test)]
    pub fn open_project(&mut self, key: ProjectKey, session_id: Option<String>) {
        if let Some(session) = session_id {
            self.last_session.insert(key.clone(), session);
        }
        let fresh = !self.projects.contains_key(&key);
        self.projects
            .entry(key.clone())
            .or_insert_with(|| ProjectView::new(key.clone()));
        self.dirty = true;
        if self.showing.as_ref() == Some(&key) {
            if self.projects[&key].info.is_none() {
                self.refresh_project(&key);
            }
            return;
        }
        self.hide();
        self.showing = Some(key.clone());
        if fresh {
            self.refresh_project(&key);
            self.request_watch(&key);
        } else {
            self.sync_watch(&key, true);
        }
    }

    /// Refreshes the visible project after a period without change notifications.
    fn refresh_project(&mut self, key: &ProjectKey) {
        let root = key.root.clone();
        self.send(
            key,
            Pending::Project(key.clone()),
            Request::FsProject { root: root.clone() },
        );
        let mut dirs = vec![String::new()];
        dirs.extend(self.projects[key].expanded.iter().cloned());
        for dir in dirs {
            self.request_list(key, &dir);
        }
        self.request_git(key);
        if let Some(IndexState::Ready { stale, .. }) = self.index.get_mut(key) {
            *stale = true;
        }
        let tabs: Vec<_> = self.projects[key]
            .tabs
            .iter()
            .map(|tab| (tab.path.clone(), tab.mode))
            .collect();
        for (path, mode) in tabs {
            self.request_stat(key, &path);
            if mode == TabMode::Diff {
                self.request_diff(key, &path);
            }
        }
    }

    pub fn close_project(&mut self, key: &ProjectKey) {
        let was_window = self.open_windows.remove(key);
        if self.showing.as_ref() == Some(key) {
            self.hide();
            self.showing = self.open_windows.iter().next().cloned();
        } else if was_window {
            self.pending
                .retain(|_, (request, _)| request.key() != key || !request.is_view_read());
            self.outbox
                .retain(|out| self.pending.contains_key(&out.ticket));
            self.sync_watch(key, false);
        }
        self.assets.retain(|(project, _), _| project != key);
        self.disk_copies.retain(|(project, _), _| project != key);
        self.diffs.retain(|(project, _), _| project != key);
        self.index.remove(key);
        self.cancel_search(key);
        self.searches.remove(key);
        self.net_allowed.retain(|(project, _, _)| project != key);
        self.projects.remove(key);
        self.dirty = true;
    }

    /// Pauses the visible project's synchronization while retaining its tabs and edits.
    pub fn hide(&mut self) {
        let Some(key) = self.showing.take() else {
            return;
        };
        self.pending
            .retain(|_, (request, _)| request.key() != &key || !request.is_view_read());
        self.outbox
            .retain(|out| self.pending.contains_key(&out.ticket));
        self.assets.retain(|(project, _), _| project != &key);
        self.disk_copies.retain(|(project, _), state| {
            project != &key || !matches!(state, DiskCopy::Loading(_))
        });
        self.cancel_search(&key);
        self.sync_watch(&key, false);
        self.dirty = true;
    }

    fn request_list(&mut self, key: &ProjectKey, dir: &str) {
        if !self.is_visible(key) {
            return;
        }
        if let Some(project) = self.projects.get_mut(key) {
            project
                .dirs
                .entry(dir.to_owned())
                .or_insert(DirState::Loading);
        }
        self.send(
            key,
            Pending::List(key.clone(), dir.to_owned()),
            Request::FsList {
                root: key.root.clone(),
                path: dir.to_owned(),
            },
        );
    }

    fn request_git(&mut self, key: &ProjectKey) {
        if !self.is_visible(key) {
            return;
        }
        self.git_requested.insert(key.clone(), Instant::now());
        self.send(
            key,
            Pending::GitStatus(key.clone()),
            Request::GitStatus {
                root: key.root.clone(),
            },
        );
    }

    fn request_watch(&mut self, key: &ProjectKey) {
        if self.is_visible(key) {
            self.sync_watch(key, false);
        }
    }

    fn sync_watch(&mut self, key: &ProjectKey, refresh_after: bool) {
        if self.is_offline(&key.host) {
            return;
        }
        if self
            .pending
            .values()
            .any(|(pending, _)| matches!(pending, Pending::Watch(project, _) if project == key))
        {
            // The daemon handles requests concurrently. Wait for the previous change to
            // finish before sending the latest watch set, so it cannot reenable an old set.
            *self.watch_updates.entry(key.clone()).or_default() |= refresh_after;
            return;
        }
        let coalesce_ms = if key.is_remote() {
            FS_COALESCE_REMOTE_MS
        } else {
            FS_COALESCE_LOCAL_MS
        };
        let paths = if self.is_visible(key) {
            self.projects
                .get(key)
                .map_or_else(Vec::new, ProjectView::watch_paths)
        } else {
            Vec::new()
        };
        self.send(
            key,
            Pending::Watch(key.clone(), refresh_after),
            Request::FsWatch {
                root: key.root.clone(),
                paths,
                coalesce_ms,
            },
        );
    }

    fn request_stat(&mut self, key: &ProjectKey, path: &str) {
        self.send(
            key,
            Pending::Stat(key.clone(), path.to_owned()),
            Request::FsStat {
                root: key.root.clone(),
                path: path.to_owned(),
            },
        );
    }

    fn request_read(&mut self, key: &ProjectKey, path: &str, offset: u64) {
        self.send(
            key,
            Pending::Read(key.clone(), path.to_owned(), offset),
            Request::FsRead {
                root: key.root.clone(),
                path: path.to_owned(),
                offset,
                length: FS_READ_CHUNK_BYTES,
            },
        );
    }

    /// Expands or collapses a directory of the showing project.
    pub fn toggle_dir(&mut self, dir: &str) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        let Some(project) = self.projects.get_mut(&key) else {
            return;
        };
        if !project.expanded.remove(dir) {
            project.expanded.insert(dir.to_owned());
            let needs_listing = !matches!(project.dirs.get(dir), Some(DirState::Loaded { .. }));
            if needs_listing {
                self.request_list(&key, dir);
            }
        }
        self.dirty = true;
        self.request_watch(&key);
    }

    /// Shows `path` in the tree: its directories expand, the tree opens and its tab is active.
    pub fn reveal_in_tree(&mut self, path: &str) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        let Some(project) = self.projects.get_mut(&key) else {
            return;
        };
        project.tree_collapsed = false;
        if let Some(index) = project.tabs.iter().position(|t| t.path == path) {
            project.active = Some(index);
        }
        let mut dir = String::new();
        let mut missing = Vec::new();
        for part in path
            .split('/')
            .collect::<Vec<_>>()
            .split_last()
            .map(|(_, d)| d)
            .unwrap_or(&[])
        {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(part);
            if project.expanded.insert(dir.clone())
                && !matches!(project.dirs.get(&dir), Some(DirState::Loaded { .. }))
            {
                missing.push(dir.clone());
            }
        }
        for dir in missing {
            self.request_list(&key, &dir);
        }
        self.dirty = true;
        self.request_watch(&key);
    }

    pub fn collapse_all(&mut self) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        if let Some(project) = self.projects.get_mut(&key) {
            project.expanded.clear();
        }
        self.dirty = true;
        self.request_watch(&key);
    }

    pub fn toggle_tree(&mut self) {
        if let Some(project) = self.showing.clone().and_then(|k| self.projects.get_mut(&k)) {
            project.tree_collapsed = !project.tree_collapsed;
            self.dirty = true;
        }
    }

    /// Opens `path` in a tab of the showing project, or activates its tab.
    pub fn open_file(&mut self, path: &str) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        let Some(project) = self.projects.get_mut(&key) else {
            return;
        };
        let recent = self.recent.entry(key.clone()).or_default();
        recent.retain(|p| p != path);
        recent.insert(0, path.to_owned());
        recent.truncate(RECENT_MAX);
        if let Some(index) = project.tabs.iter().position(|tab| tab.path == path) {
            project.active = Some(index);
            self.dirty = true;
            return;
        }
        project.tabs.push(Tab {
            path: path.to_owned(),
            mode: TabMode::default_for(path),
            content: TabContent::Loading {
                received: Vec::new(),
                size: 0,
                version: String::new(),
            },
            flags: TabFlags::default(),
        });
        project.active = Some(project.tabs.len() - 1);
        self.dirty = true;
        self.request_stat(&key, path);
        self.request_watch(&key);
    }

    pub fn activate_tab(&mut self, index: usize) {
        if let Some(project) = self.showing.clone().and_then(|k| self.projects.get_mut(&k))
            && index < project.tabs.len()
        {
            project.active = Some(index);
            project.tabs[index].flags.reloaded = false;
            self.dirty = true;
        }
    }

    pub fn close_tab(&mut self, index: usize) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        let path = self
            .projects
            .get(&key)
            .and_then(|p| p.tabs.get(index))
            .map(|t| t.path.clone());
        if let Some(path) = path {
            self.close_tab_path(&key, &path);
        }
    }

    /// Closes the tab `path` of `key`, unsaved changes or not.
    pub fn close_tab_path(&mut self, key: &ProjectKey, path: &str) {
        let Some(project) = self.projects.get_mut(key) else {
            return;
        };
        let Some(index) = project.tabs.iter().position(|t| t.path == path) else {
            return;
        };
        let key = key.clone();
        self.close_after_save
            .remove(&(key.clone(), path.to_owned()));
        project.tabs.remove(index);
        project.active = match project.active {
            _ if project.tabs.is_empty() => None,
            Some(active) if active > index => Some(active - 1),
            Some(active) if active == index => Some(index.min(project.tabs.len() - 1)),
            other => other,
        };
        self.dirty = true;
        self.request_watch(&key);
    }

    /// Answers a ticket. Unknown tickets (already timed out) are ignored.
    pub fn on_result(&mut self, ticket: u64, result: FileResult) {
        let Some((pending, _)) = self.pending.remove(&ticket) else {
            return;
        };
        if let Pending::Insert(_, session_id, label) = pending {
            match result {
                Ok(_) => self.inserted.push((session_id, label)),
                Err(error) => self
                    .notices
                    .push(format!("没有插入到 {label}：{}", error.describe())),
            }
            return;
        }
        let key = pending.key().clone();
        if let Pending::Watch(_, refresh_after) = &pending {
            if let Some(refresh_next) = self.watch_updates.remove(&key) {
                self.sync_watch(&key, *refresh_after || refresh_next);
            } else if *refresh_after && self.is_visible(&key) && !self.is_offline(&key.host) {
                self.refresh_project(&key);
            }
            return;
        }
        if let Pending::Search(_, id) = &pending {
            if let Some(search) = self
                .searches
                .get_mut(&key)
                .filter(|search| search.id == *id)
            {
                if let Err(error) = result {
                    search.done = true;
                    search.error = Some(error.describe());
                }
            } else if result.is_ok() {
                self.send_search_cancel(&key, id.clone());
            }
            return;
        }
        if let Pending::Index(_) = pending {
            // Also kept for projects without an open browser: terminal paths use it.
            let state = match result.and_then(decode::<tarmac_proto::FileIndex>) {
                Ok(index) => IndexState::Ready {
                    paths: Arc::new(index.paths),
                    truncated: index.truncated,
                    stale: false,
                },
                Err(error) => IndexState::Failed(error.describe()),
            };
            self.index.insert(key, state);
            return;
        }
        if let Pending::Changes(_) = pending {
            let status = result.and_then(decode::<GitStatusResult>).ok();
            self.changes.answered(&key, Instant::now(), status.as_ref());
            if let Some(status) = status.filter(|status| status.available) {
                self.branches.push((key, status.branch));
            }
            return;
        }
        if !self.projects.contains_key(&key) {
            return;
        }
        match pending {
            Pending::Project(_) => self.on_project(&key, result),
            Pending::List(_, dir) => self.on_list(&key, &dir, result),
            Pending::GitStatus(_) => self.on_git(&key, result),
            Pending::Stat(_, path) => self.on_stat(&key, &path, result),
            Pending::Read(_, path, offset) => self.on_read(&key, &path, offset, result),
            Pending::Write(_, path, text) => self.on_write(&key, &path, text, result),
            Pending::Asset(_, path, offset) => self.on_asset(key, path, offset, result),
            Pending::Disk(_, path, offset) => self.on_disk(key, path, offset, result),
            // Results handled before the project check, or cancellation acknowledgements.
            Pending::Watch(..)
            | Pending::Search(..)
            | Pending::SearchCancel(_)
            | Pending::Index(_)
            | Pending::Changes(_) => {}
            Pending::Diff(_, path) => {
                let state = match result.and_then(decode::<tarmac_proto::GitDiffResult>) {
                    Ok(found) => DiffState::Ready {
                        diff: Arc::new(diff::parse_unified(&found.diff)),
                        binary: found.binary,
                        truncated: found.truncated,
                    },
                    Err(error) => DiffState::Failed(error.describe()),
                };
                self.diffs.insert((key, path), state);
            }
            Pending::Create(_, path, kind) => self.on_create(&key, &path, kind, result),
            Pending::Rename(_, from, to) => self.on_rename(&key, &from, &to, result),
            Pending::Delete(_, path) => self.on_delete(&key, &path, result),
            Pending::Insert(..) => {}
            Pending::StatForOverwrite(_, path, text) => {
                let base = match result.and_then(decode::<FileStat>) {
                    Ok(stat) => stat.version,
                    Err(error) if error.code == "not-found" => None,
                    Err(error) => {
                        self.with_tab(&key, &path, |tab| tab.flags.error = Some(error.describe()));
                        return;
                    }
                };
                self.send_write(&key, &path, text, base);
            }
        }
    }

    fn on_project(&mut self, key: &ProjectKey, result: FileResult) {
        let project = self.projects.get_mut(key).expect("checked");
        match result.and_then(decode::<ProjectInfo>) {
            Ok(info) => {
                project.error = None;
                project.git_available = info.git;
                project.info = Some(info);
            }
            Err(error) => project.error = Some(error.describe()),
        }
    }

    fn on_list(&mut self, key: &ProjectKey, dir: &str, result: FileResult) {
        let project = self.projects.get_mut(key).expect("checked");
        let state = match result.and_then(decode::<DirListing>) {
            Ok(listing) => DirState::Loaded {
                entries: sort_entries(listing.entries),
                truncated: listing.truncated,
            },
            Err(error) if error.code == "not-found" && !dir.is_empty() => {
                project.expanded.remove(dir);
                project.dirs.remove(dir);
                return;
            }
            Err(error) => DirState::Failed(error.describe()),
        };
        project.dirs.insert(dir.to_owned(), state);
    }

    fn on_git(&mut self, key: &ProjectKey, result: FileResult) {
        let project = self.projects.get_mut(key).expect("checked");
        match result.and_then(decode::<GitStatusResult>) {
            Ok(status) => {
                self.changes.seen(key, Instant::now(), &status);
                if status.available {
                    self.branches.push((key.clone(), status.branch.clone()));
                }
                project.git_available = status.available;
                project.branch = status.branch;
                project.git = status
                    .files
                    .into_iter()
                    .map(|file| (file.path, file.status))
                    .collect();
            }
            Err(_) => {
                project.git_available = false;
                project.git.clear();
            }
        }
    }

    fn set_content(&mut self, key: &ProjectKey, path: &str, content: TabContent) {
        if let Some(tab) = self
            .projects
            .get_mut(key)
            .and_then(|p| p.tabs.iter_mut().find(|t| t.path == path))
        {
            tab.content = content;
        }
    }

    fn with_tab(&mut self, key: &ProjectKey, path: &str, edit: impl FnOnce(&mut Tab)) {
        if let Some(tab) = self
            .projects
            .get_mut(key)
            .and_then(|p| p.tabs.iter_mut().find(|t| t.path == path))
        {
            edit(tab);
        }
    }

    fn tab(&self, key: &ProjectKey, path: &str) -> Option<&Tab> {
        self.projects
            .get(key)
            .and_then(|p| p.tabs.iter().find(|t| t.path == path))
    }

    fn on_stat(&mut self, key: &ProjectKey, path: &str, result: FileResult) {
        let dirty = self.tab(key, path).is_some_and(|tab| tab.flags.dirty);
        match result.and_then(decode::<FileStat>) {
            Ok(stat) if dirty && (stat.kind == EntryKind::Dir || stat.size > FS_OPEN_MAX_BYTES) => {
                self.with_tab(key, path, |tab| tab.flags.conflict = true);
            }
            Ok(stat) if stat.kind == EntryKind::Dir => {
                self.set_content(key, path, TabContent::Failed("这是一个目录".to_owned()));
            }
            Ok(stat) if stat.size > FS_OPEN_MAX_BYTES => {
                self.set_content(key, path, TabContent::TooLarge { size: stat.size });
            }
            Ok(stat) => {
                self.with_tab(key, path, |tab| tab.flags.restored = false);
                let Some(tab) = self.tab(key, path) else {
                    return;
                };
                let shown = tab.content.version().map(str::to_owned);
                self.with_tab(key, path, |tab| tab.flags.deleted = false);
                if shown.is_some() && shown == stat.version {
                    return;
                }
                if dirty {
                    // Unsaved edits are never replaced: the user decides (section 15.4).
                    self.with_tab(key, path, |tab| tab.flags.conflict = true);
                    return;
                }
                if shown.is_some() {
                    self.with_tab(key, path, |tab| tab.flags.reloaded = true);
                }
                self.set_content(
                    key,
                    path,
                    TabContent::Loading {
                        received: Vec::new(),
                        size: stat.size,
                        version: String::new(),
                    },
                );
                self.request_read(key, path, 0);
            }
            Err(error) if error.code == "not-found" => {
                let tab = self.tab(key, path);
                if tab.is_some_and(|t| t.flags.restored) {
                    // Restored tabs of files deleted meanwhile are not opened (section 15.6).
                    self.close_tab_path(key, path);
                    return;
                }
                let has_text = tab.is_some_and(|t| matches!(t.content, TabContent::Text { .. }));
                if has_text {
                    self.with_tab(key, path, |tab| tab.flags.deleted = true);
                } else {
                    self.set_content(key, path, TabContent::Missing);
                }
            }
            Err(error) if dirty => {
                self.with_tab(key, path, |tab| tab.flags.error = Some(error.describe()));
            }
            Err(error) => self.set_content(key, path, TabContent::Failed(error.describe())),
        }
    }

    /// Marks a tab as edited (the editor reported a change).
    pub fn mark_dirty(&mut self, key: &ProjectKey, path: &str) {
        self.with_tab(key, path, |tab| {
            tab.flags.dirty = true;
            tab.flags.error = None;
        });
    }

    /// The editor changed to `current`: unsaved unless it equals the text read from disk
    /// (undoing every edit makes the tab clean again). A deleted file stays unsaved.
    pub fn edited(&mut self, key: &ProjectKey, path: &str, current: &str) {
        let same = self.tab(key, path).is_some_and(|tab| {
            !tab.flags.deleted
                && matches!(&tab.content, TabContent::Text { text, .. } if text == current)
        });
        if same {
            self.with_tab(key, path, |tab| tab.flags.dirty = false);
        } else {
            self.mark_dirty(key, path);
        }
    }

    /// Size of the text read for a tab, if it is text.
    pub fn text_size(&self, key: &ProjectKey, path: &str) -> Option<u64> {
        match self.tab(key, path).map(|t| &t.content) {
            Some(TabContent::Text { size, .. }) => Some(*size),
            _ => None,
        }
    }

    /// Records that the editor now shows `version` of the tab's text.
    pub fn editor_synced(&mut self, key: &ProjectKey, path: &str, version: &str) {
        self.with_tab(key, path, |tab| {
            tab.flags.editor_version = version.to_owned()
        });
    }

    /// Whether `host` is disconnected (section 15.4).
    pub fn is_offline(&self, host: &str) -> bool {
        self.offline.contains(host)
    }

    /// The bytes of the tab `path` as they would be saved: `text` with the file's line endings
    /// and BOM, for copies on this machine.
    pub fn bytes_for(&self, key: &ProjectKey, path: &str, text: &str) -> Vec<u8> {
        match self.tab(key, path).map(|t| &t.content) {
            Some(TabContent::Text { crlf, bom, .. }) => editor::encode_for_save(text, *crlf, *bom),
            _ => text.as_bytes().to_vec(),
        }
    }

    /// Saves `text` (the editor's content) of the tab `path` in `key`.
    pub fn save(&mut self, key: &ProjectKey, path: &str, text: String) {
        if self.offline.contains(&key.host) {
            self.with_tab(key, path, |tab| {
                tab.flags.error = Some(
                    "连接已断开，重连后才能保存；改动保留在这里，也可以先另存到本机".to_owned(),
                );
            });
            return;
        }
        let key = key.clone();
        let read_only = self.projects.get(&key).is_some_and(|p| p.read_only());
        let Some(tab) = self.tab(&key, path) else {
            return;
        };
        if tab.read_only(read_only) {
            self.with_tab(&key, path, |tab| {
                tab.flags.error = Some("这个文件是只读的，不能保存".to_owned());
            });
            return;
        }
        let TabContent::Text { version, .. } = &tab.content else {
            return;
        };
        if tab.flags.overwrite {
            self.send(
                &key,
                Pending::StatForOverwrite(key.clone(), path.to_owned(), text),
                Request::FsStat {
                    root: key.root.clone(),
                    path: path.to_owned(),
                },
            );
            return;
        }
        let base = (!tab.flags.deleted).then(|| version.clone());
        self.send_write(&key, path, text, base);
    }

    /// "Save anyway" after a conflict: overwrite the disk version.
    pub fn save_overwriting(&mut self, key: &ProjectKey, path: &str, text: String) {
        self.with_tab(key, path, |tab| tab.flags.overwrite = true);
        self.save(key, path, text);
    }

    /// Saves, then closes the tab when the save succeeds.
    pub fn save_and_close(&mut self, key: &ProjectKey, path: &str, text: String) {
        self.close_after_save.insert((key.clone(), path.to_owned()));
        self.save(key, path, text);
    }

    /// Closes the project once every save sent for it succeeded (the caller saves them).
    pub fn close_project_after_saves(&mut self, key: &ProjectKey) {
        self.close_project_after_save.insert(key.clone());
        self.close_saved_project(key);
    }

    fn close_saved_project(&mut self, key: &ProjectKey) {
        if !self.close_project_after_save.contains(key) {
            return;
        }
        let saving = self
            .pending
            .values()
            .any(|(p, _)| matches!(p, Pending::Write(k, _, _) | Pending::StatForOverwrite(k, _, _) if k == key));
        let dirty = self
            .projects
            .get(key)
            .is_some_and(|p| p.tabs.iter().any(|t| t.flags.dirty));
        if !saving && !dirty {
            self.close_project_after_save.remove(key);
            self.close_project(key);
        }
    }

    /// A save is on its way for some tab.
    pub fn saving(&self) -> bool {
        self.pending
            .values()
            .any(|(p, _)| matches!(p, Pending::Write(..) | Pending::StatForOverwrite(..)))
    }

    /// Forgets queued "close when saved" requests (the user cancelled or a save failed).
    pub fn cancel_close_after_save(&mut self) {
        self.close_after_save.clear();
        self.close_project_after_save.clear();
    }

    fn send_write(&mut self, key: &ProjectKey, path: &str, text: String, base: Option<String>) {
        let Some(TabContent::Text { crlf, bom, .. }) = self.tab(key, path).map(|t| &t.content)
        else {
            return;
        };
        let data = editor::encode_for_save(&text, *crlf, *bom);
        self.send(
            key,
            Pending::Write(key.clone(), path.to_owned(), text),
            Request::FsWrite {
                root: key.root.clone(),
                path: path.to_owned(),
                data,
                base_version: base,
            },
        );
    }

    fn on_write(&mut self, key: &ProjectKey, path: &str, text: String, result: FileResult) {
        let ok = result.is_ok();
        self.on_write_result(key, path, text, result);
        let id = (key.clone(), path.to_owned());
        if ok {
            self.disk_copies.remove(&id);
        }
        if ok && self.close_after_save.remove(&id) {
            self.close_tab_path(key, path);
        } else if !ok {
            self.close_after_save.remove(&id);
            self.close_project_after_save.remove(key);
        }
        self.close_saved_project(key);
    }

    fn on_write_result(&mut self, key: &ProjectKey, path: &str, text: String, result: FileResult) {
        match result.and_then(decode::<tarmac_proto::FileWritten>) {
            Ok(written) => self.with_tab(key, path, |tab| {
                if let TabContent::Text {
                    text: shown,
                    version,
                    size,
                    crlf,
                    bom,
                    ..
                } = &mut tab.content
                {
                    *size = editor::encode_for_save(&text, *crlf, *bom).len() as u64;
                    *shown = text;
                    version.clone_from(&written.version);
                }
                tab.flags.dirty = false;
                tab.flags.conflict = false;
                tab.flags.deleted = false;
                tab.flags.overwrite = false;
                tab.flags.error = None;
                tab.flags.editor_version = written.version;
            }),
            Err(error) if matches!(error.code.as_str(), "changed" | "exists") => {
                self.with_tab(key, path, |tab| {
                    tab.flags.conflict = true;
                    tab.flags.error = Some("磁盘上的文件在你打开后被修改过，没有保存".to_owned());
                });
            }
            Err(error) => self.with_tab(key, path, |tab| tab.flags.error = Some(error.describe())),
        }
    }

    /// "Keep mine": the conflict is acknowledged and the next save overwrites the disk.
    pub fn keep_mine(&mut self, key: &ProjectKey, path: &str) {
        self.disk_copies.remove(&(key.clone(), path.to_owned()));
        self.with_tab(key, path, |tab| {
            tab.flags.conflict = false;
            tab.flags.overwrite = true;
        });
    }

    /// "Reload": unsaved changes are dropped and the disk version is read again.
    pub fn reload(&mut self, key: &ProjectKey, path: &str) {
        let key = key.clone();
        self.disk_copies.remove(&(key.clone(), path.to_owned()));
        self.with_tab(&key, path, |tab| {
            tab.flags = TabFlags::default();
            tab.content = TabContent::Loading {
                received: Vec::new(),
                size: 0,
                version: String::new(),
            };
        });
        self.request_read(&key, path, 0);
    }

    /// Switches the display mode of the active tab.
    pub fn set_mode(&mut self, mode: TabMode) {
        if let Some(project) = self.showing.clone().and_then(|k| self.projects.get_mut(&k))
            && let Some(tab) = project.active.and_then(|i| project.tabs.get_mut(i))
        {
            tab.mode = mode;
            self.dirty = true;
        }
    }

    /// Unsaved tabs of every project, for the close and exit prompts (section 15.6).
    pub fn unsaved(&self) -> Vec<(ProjectKey, String)> {
        let mut out: Vec<(ProjectKey, String)> = self
            .projects
            .values()
            .flat_map(|p| {
                p.tabs
                    .iter()
                    .filter(|t| t.flags.dirty)
                    .map(|t| (p.key.clone(), t.path.clone()))
            })
            .collect();
        out.sort();
        out
    }

    fn on_read(&mut self, key: &ProjectKey, path: &str, offset: u64, result: FileResult) {
        let chunk = match result.and_then(decode::<FileChunk>) {
            Ok(chunk) => chunk,
            Err(error) if error.code == "too-large" => {
                self.set_content(key, path, TabContent::TooLarge { size: 0 });
                return;
            }
            Err(error) if error.code == "not-found" => {
                self.set_content(key, path, TabContent::Missing);
                return;
            }
            Err(error) => {
                self.set_content(key, path, TabContent::Failed(error.describe()));
                return;
            }
        };
        let image = preview::image_format(path);
        if chunk.binary && image.is_none() {
            self.set_content(key, path, TabContent::Binary { size: chunk.size });
            return;
        }
        let Some(tab) = self
            .projects
            .get_mut(key)
            .and_then(|p| p.tabs.iter_mut().find(|t| t.path == path))
        else {
            return;
        };
        let TabContent::Loading {
            received, version, ..
        } = &mut tab.content
        else {
            return;
        };
        let restart = offset == 0 || *version != chunk.version;
        if restart {
            received.clear();
            *version = chunk.version.clone();
            if offset != 0 {
                // The file changed between parts: read it again from the start.
                self.request_read(key, path, 0);
                return;
            }
        }
        received.extend_from_slice(&chunk.data);
        let next = received.len() as u64;
        if next < chunk.size && !chunk.data.is_empty() {
            self.request_read(key, path, next);
            return;
        }
        let bytes = std::mem::take(received);
        tab.content = match image {
            Some(format) => TabContent::Image {
                image: Arc::new(gpui::Image::from_bytes(format, bytes)),
                version: chunk.version,
                size: chunk.size,
            },
            None => decode_text(bytes, chunk.version, chunk.size, chunk.bom),
        };
    }

    /// Asks for the project images a Markdown preview of `doc` shows; already known ones are
    /// not read again.
    pub fn want_assets(&mut self, key: &ProjectKey, paths: impl IntoIterator<Item = String>) {
        for path in paths {
            let id = (key.clone(), path);
            if self.assets.contains_key(&id) {
                continue;
            }
            if preview::image_format(&id.1).is_none() {
                self.assets
                    .insert(id, Asset::Failed("不是支持的图片格式".to_owned()));
                continue;
            }
            let path = id.1.clone();
            self.assets.insert(id, Asset::Loading(Vec::new()));
            self.request_asset(key, &path, 0);
        }
    }

    fn request_asset(&mut self, key: &ProjectKey, path: &str, offset: u64) {
        self.send(
            key,
            Pending::Asset(key.clone(), path.to_owned(), offset),
            Request::FsRead {
                root: key.root.clone(),
                path: path.to_owned(),
                offset,
                length: FS_READ_CHUNK_BYTES,
            },
        );
    }

    fn on_asset(&mut self, key: ProjectKey, path: String, offset: u64, result: FileResult) {
        let id = (key.clone(), path.clone());
        let chunk = match result.and_then(decode::<FileChunk>) {
            Ok(chunk) => chunk,
            Err(error) => {
                self.assets.insert(id, Asset::Failed(error.describe()));
                return;
            }
        };
        let Some(Asset::Loading(received)) = self.assets.get_mut(&id) else {
            return;
        };
        if offset == 0 {
            received.clear();
        }
        received.extend_from_slice(&chunk.data);
        let next = received.len() as u64;
        if next < chunk.size && !chunk.data.is_empty() {
            self.request_asset(&key, &path, next);
            return;
        }
        let bytes = std::mem::take(received);
        let format = preview::image_format(&path).unwrap_or(gpui::ImageFormat::Png);
        self.assets.insert(
            id,
            Asset::Ready(Arc::new(gpui::Image::from_bytes(format, bytes))),
        );
    }

    /// Reads the disk version of `path` again for its conflict diff.
    pub fn load_disk_copy(&mut self, key: &ProjectKey, path: &str) {
        self.disk_copies.insert(
            (key.clone(), path.to_owned()),
            DiskCopy::Loading(Vec::new()),
        );
        self.request_disk(key, path, 0);
    }

    fn request_disk(&mut self, key: &ProjectKey, path: &str, offset: u64) {
        self.send(
            key,
            Pending::Disk(key.clone(), path.to_owned(), offset),
            Request::FsRead {
                root: key.root.clone(),
                path: path.to_owned(),
                offset,
                length: FS_READ_CHUNK_BYTES,
            },
        );
    }

    fn on_disk(&mut self, key: ProjectKey, path: String, offset: u64, result: FileResult) {
        let id = (key.clone(), path.clone());
        let chunk = match result.and_then(decode::<FileChunk>) {
            Ok(chunk) => chunk,
            Err(error) => {
                self.disk_copies
                    .insert(id, DiskCopy::Failed(error.describe()));
                return;
            }
        };
        let Some(DiskCopy::Loading(received)) = self.disk_copies.get_mut(&id) else {
            return;
        };
        if offset == 0 {
            received.clear();
        }
        received.extend_from_slice(&chunk.data);
        let next = received.len() as u64;
        if next < chunk.size && !chunk.data.is_empty() {
            self.request_disk(&key, &path, next);
            return;
        }
        let bytes = std::mem::take(received);
        let copy = match decode_text(bytes, chunk.version, chunk.size, chunk.bom) {
            TabContent::Text { text, .. } => DiskCopy::Ready(text),
            _ => DiskCopy::Failed("无法读取".to_owned()),
        };
        self.disk_copies.insert(id, copy);
    }

    /// Whether the document `doc` of `key` may show the network image `url`.
    pub fn net_allowed(&self, key: &ProjectKey, doc: &str, url: &str) -> bool {
        self.net_allowed
            .contains(&(key.clone(), doc.to_owned(), url.to_owned()))
    }

    /// The user asked to load `url` in the document `doc`; returns true when the App has to
    /// fetch it (not fetched or fetching already).
    pub fn allow_net_image(&mut self, key: &ProjectKey, doc: &str, url: &str) -> bool {
        self.net_allowed
            .insert((key.clone(), doc.to_owned(), url.to_owned()));
        if matches!(
            self.net_images.get(url),
            Some(Asset::Ready(_) | Asset::Loading(_))
        ) {
            return false;
        }
        self.net_images
            .insert(url.to_owned(), Asset::Loading(Vec::new()));
        true
    }

    /// The fetch of a network image finished.
    pub fn net_image_done(&mut self, url: &str, result: Result<Vec<u8>, String>) {
        let asset = match result.and_then(|bytes| {
            preview::sniff_image(&bytes)
                .map(|format| Arc::new(gpui::Image::from_bytes(format, bytes)))
                .ok_or_else(|| "不是支持的图片格式".to_owned())
        }) {
            Ok(image) => Asset::Ready(image),
            Err(message) => Asset::Failed(message),
        };
        self.net_images.insert(url.to_owned(), asset);
    }

    /// A `fs-changed` event: refresh affected listings, Git status and open files.
    pub fn on_changed(&mut self, host: &str, root: &str, paths: &[String], git: bool) {
        let key = ProjectKey::new(host, root);
        if !self.is_visible(&key) {
            return;
        }
        let Some(project) = self.projects.get(&key) else {
            return;
        };
        let mut dirs: BTreeSet<String> = BTreeSet::new();
        let mut files: Vec<String> = Vec::new();
        for path in paths {
            let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned();
            if parent.is_empty() || project.expanded.contains(&parent) {
                dirs.insert(parent);
            }
            if project.expanded.contains(path) {
                dirs.insert(path.clone());
            }
            if project.tabs.iter().any(|tab| &tab.path == path) {
                files.push(path.clone());
            }
        }
        for dir in dirs {
            self.request_list(&key, &dir);
        }
        for file in files {
            self.request_stat(&key, &file);
        }
        if git || !paths.is_empty() {
            self.request_git(&key);
        }
        if let Some(IndexState::Ready { stale, .. }) = self.index.get_mut(&key) {
            *stale = true;
        }
        let diff_tabs: Vec<String> = self.projects[&key]
            .tabs
            .iter()
            .filter(|t| t.mode == TabMode::Diff && (git || paths.contains(&t.path)))
            .map(|t| t.path.clone())
            .collect();
        for path in diff_tabs {
            self.request_diff(&key, &path);
        }
    }

    /// Names in a loaded directory of the showing project, for name checks.
    pub fn dir_names(&self, dir: &str) -> Vec<String> {
        match self.showing_view().and_then(|p| p.dirs.get(dir)) {
            Some(DirState::Loaded { entries, .. }) => {
                entries.iter().map(|e| e.name.clone()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Expands `dir` of the showing project (to show a new entry in it).
    pub fn expand_dir(&mut self, dir: &str) {
        if dir.is_empty()
            || self
                .showing_view()
                .is_some_and(|p| p.expanded.contains(dir))
        {
            return;
        }
        self.toggle_dir(dir);
    }

    /// Creates a file or directory `path` in the showing project.
    pub fn create(&mut self, path: &str, kind: CreateKind) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        self.send(
            &key,
            Pending::Create(key.clone(), path.to_owned(), kind),
            Request::FsCreate {
                root: key.root.clone(),
                path: path.to_owned(),
                kind,
            },
        );
    }

    /// Renames `from` to `to` (both project paths) in the showing project.
    pub fn rename(&mut self, from: &str, to: &str) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        self.send(
            &key,
            Pending::Rename(key.clone(), from.to_owned(), to.to_owned()),
            Request::FsRename {
                root: key.root.clone(),
                from: from.to_owned(),
                to: to.to_owned(),
            },
        );
    }

    /// Deletes `path` of the showing project: to the trash, or permanently.
    pub fn delete(&mut self, path: &str, permanent: bool) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        let mode = if permanent {
            DeleteMode::Permanent
        } else {
            DeleteMode::Trash
        };
        self.send(
            &key,
            Pending::Delete(key.clone(), path.to_owned()),
            Request::FsDelete {
                root: key.root.clone(),
                path: path.to_owned(),
                mode,
            },
        );
    }

    /// Writes `text` into a session's input on `host` (section 15.5); no Enter is sent.
    pub fn insert_text(&mut self, host: &str, target: &ops::Target, text: String) {
        let key = ProjectKey::new(host, "");
        self.send(
            &key,
            Pending::Insert(key.clone(), target.session_id.clone(), target.label.clone()),
            Request::RemoteText {
                session_id: crate::remote::config::split_id(&target.session_id)
                    .1
                    .to_owned(),
                instance_id: target.instance_id.clone(),
                expect_pid: target.expect_pid,
                text,
            },
        );
    }

    fn on_create(&mut self, key: &ProjectKey, path: &str, kind: CreateKind, result: FileResult) {
        match result {
            Ok(_) => {
                self.request_list(key, ops::parent(path));
                self.request_git(key);
                if kind == CreateKind::File && self.is_visible(key) {
                    let prev = self.showing.replace(key.clone());
                    self.open_file(path);
                    if prev.as_ref() != Some(key) && prev.is_some() {
                        self.showing = prev;
                    }
                }
            }
            Err(error) => self
                .notices
                .push(format!("没有创建 {path}：{}", error.describe())),
        }
    }

    fn on_rename(&mut self, key: &ProjectKey, from: &str, to: &str, result: FileResult) {
        if let Err(error) = result {
            self.notices
                .push(format!("没有重命名 {from}：{}", error.describe()));
            return;
        }
        let Some(project) = self.projects.get_mut(key) else {
            return;
        };
        for tab in &mut project.tabs {
            if let Some(path) = ops::renamed(&tab.path, from, to) {
                tab.path = path;
            }
        }
        project.expanded = project
            .expanded
            .iter()
            .map(|dir| ops::renamed(dir, from, to).unwrap_or_else(|| dir.clone()))
            .collect();
        if let Some(recent) = self.recent.get_mut(key) {
            for path in recent.iter_mut() {
                if let Some(moved) = ops::renamed(path, from, to) {
                    *path = moved;
                }
            }
        }
        let moved: Vec<((ProjectKey, String), DiffState)> = self
            .diffs
            .iter()
            .filter(|((k, path), _)| k == key && ops::renamed(path, from, to).is_some())
            .map(|(id, state)| (id.clone(), state.clone()))
            .collect();
        for ((k, path), state) in moved {
            self.diffs.remove(&(k.clone(), path.clone()));
            if let Some(new) = ops::renamed(&path, from, to) {
                self.diffs.insert((k, new), state);
            }
        }
        self.renames
            .push((key.clone(), from.to_owned(), to.to_owned()));
        let (old_dir, new_dir) = (ops::parent(from).to_owned(), ops::parent(to).to_owned());
        self.request_list(key, &old_dir);
        if new_dir != old_dir {
            self.request_list(key, &new_dir);
        }
        self.request_git(key);
        self.request_watch(key);
        self.dirty = true;
    }

    fn on_delete(&mut self, key: &ProjectKey, path: &str, result: FileResult) {
        if let Err(error) = result {
            self.notices
                .push(format!("没有删除 {path}：{}", error.describe()));
            return;
        }
        let Some(project) = self.projects.get_mut(key) else {
            return;
        };
        // Open files keep their text and can be saved again (section 15.5).
        for tab in &mut project.tabs {
            if ops::renamed(&tab.path, path, path).is_some() {
                if matches!(tab.content, TabContent::Text { .. }) {
                    tab.flags.deleted = true;
                } else {
                    tab.content = TabContent::Missing;
                }
            }
        }
        project
            .expanded
            .retain(|dir| ops::renamed(dir, path, path).is_none());
        self.request_list(key, ops::parent(path));
        self.request_git(key);
        self.request_watch(key);
        self.dirty = true;
    }

    /// Switches the explorer between the file tree, the changes and search (section 15.2).
    /// Leaving search stops a search still running.
    pub fn set_side_view(&mut self, view: SideView) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        if view != SideView::Search {
            self.cancel_search(&key);
        }
        if let Some(project) = self.projects.get_mut(&key) {
            project.side_view = view;
            project.tree_collapsed = false;
            self.dirty = true;
        }
    }

    /// Reads the showing project's file list for quick open unless a fresh one is at hand.
    #[cfg(test)]
    pub fn want_index(&mut self) {
        if let Some(key) = self.showing.clone() {
            self.want_index_for(&key);
        }
    }

    /// Reads a project's file list unless a fresh one is at hand or on its way.
    pub fn want_index_for(&mut self, key: &ProjectKey) {
        let key = key.clone();
        let fresh = matches!(
            self.index.get(&key),
            Some(IndexState::Loading | IndexState::Ready { stale: false, .. })
        );
        if fresh {
            return;
        }
        if !matches!(self.index.get(&key), Some(IndexState::Ready { .. })) {
            self.index.insert(key.clone(), IndexState::Loading);
        }
        self.send(
            &key,
            Pending::Index(key.clone()),
            Request::FsIndex {
                root: key.root.clone(),
            },
        );
    }

    /// Opens `path` in diff mode and reads its Git diff.
    pub fn open_diff(&mut self, path: &str) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        self.open_file(path);
        self.set_mode(TabMode::Diff);
        self.request_diff(&key, path);
    }

    fn request_diff(&mut self, key: &ProjectKey, path: &str) {
        self.diffs
            .entry((key.clone(), path.to_owned()))
            .or_insert(DiffState::Loading);
        self.send(
            key,
            Pending::Diff(key.clone(), path.to_owned()),
            Request::GitDiff {
                root: key.root.clone(),
                path: path.to_owned(),
            },
        );
    }

    /// Starts a full-text search of the showing project, replacing the one running.
    pub fn start_search(&mut self, query: &str, regex: bool, case_sensitive: bool) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        self.cancel_search(&key);
        let mut search = SearchState {
            query: query.to_owned(),
            regex,
            case_sensitive,
            ..SearchState::default()
        };
        if query.is_empty() {
            search.done = true;
            self.searches.insert(key, search);
            return;
        }
        self.next_search += 1;
        search.id = format!("s{}", self.next_search);
        let id = search.id.clone();
        self.searches.insert(key.clone(), search);
        self.send(
            &key,
            Pending::Search(key.clone(), id.clone()),
            Request::FsSearch {
                root: key.root.clone(),
                search_id: id,
                query: query.to_owned(),
                regex,
                case_sensitive,
            },
        );
    }

    /// Stops the running search of `key`, if any; its hits stay.
    pub fn cancel_search(&mut self, key: &ProjectKey) {
        let Some(search) = self.searches.get_mut(key) else {
            return;
        };
        if search.done || search.id.is_empty() {
            return;
        }
        search.done = true;
        let id = std::mem::take(&mut search.id);
        if let Some(ticket) = self.pending.iter().find_map(|(&ticket, (pending, _))| {
            matches!(pending, Pending::Search(project, search_id) if project == key && search_id == &id)
                .then_some(ticket)
        }) {
            if let Some(index) = self.outbox.iter().position(|out| out.ticket == ticket) {
                self.outbox.remove(index);
                self.pending.remove(&ticket);
            }
            // If already sent, cancel after the daemon acknowledges starting the search.
            return;
        }
        self.send_search_cancel(key, id);
    }

    fn send_search_cancel(&mut self, key: &ProjectKey, id: String) {
        self.send(
            key,
            Pending::SearchCancel(key.clone()),
            Request::FsSearchCancel { search_id: id },
        );
    }

    fn search_of(&mut self, host: &str, id: &str) -> Option<&mut SearchState> {
        self.searches
            .iter_mut()
            .find(|(key, search)| key.host == host && search.id == id)
            .map(|(_, search)| search)
    }

    /// A `fs-search-hits` event.
    pub fn on_search_hits(&mut self, host: &str, id: &str, hits: Vec<tarmac_proto::SearchHit>) {
        if let Some(search) = self.search_of(host, id) {
            search.hits.extend(hits);
        }
    }

    /// A `fs-search-done` event.
    pub fn on_search_done(
        &mut self,
        host: &str,
        id: &str,
        total: u32,
        truncated: bool,
        error: Option<String>,
    ) {
        if let Some(search) = self.search_of(host, id) {
            search.done = true;
            search.total = total;
            search.truncated = truncated;
            search.error = error;
        }
    }

    /// Opens a search hit: the file, then the editor goes to the match.
    pub fn open_hit(&mut self, path: &str, line: u32, column: u32, len: u32) {
        let Some(key) = self.showing.clone() else {
            return;
        };
        self.open_file(path);
        if let Some(project) = self.projects.get_mut(&key)
            && let Some(tab) = project.active.and_then(|i| project.tabs.get_mut(i))
            && tab.mode != TabMode::Edit
        {
            // A match is shown in the editor, not in a preview or diff.
            tab.mode = TabMode::Edit;
        }
        self.cursor_target = Some(CursorTarget {
            key,
            path: path.to_owned(),
            line,
            column,
            len,
        });
    }

    /// Periodic work: refreshes every visible project's Git status when it is due and no
    /// refresh is still waiting for its answer.
    pub fn tick(&mut self, now: Instant) {
        for key in self.visible_keys() {
            if !self.projects.contains_key(&key) {
                continue;
            }
            let interval = if key.is_remote() {
                GIT_REFRESH_REMOTE
            } else {
                GIT_REFRESH_LOCAL
            };
            let due = self
                .git_requested
                .get(&key)
                .is_none_or(|sent| now.duration_since(*sent) >= interval);
            let waiting = self
                .pending
                .values()
                .any(|(pending, _)| *pending == Pending::GitStatus(key.clone()));
            if due && !waiting {
                self.request_git(&key);
            }
        }
    }

    /// Keeps the sidebar's changed-file counts of the `live` projects up to date.
    pub fn tick_changes(&mut self, live: BTreeSet<ProjectKey>, now: Instant, main_visible: bool) {
        self.changes.follow(live);
        let due = self.changes.due(now, main_visible, |key| {
            self.offline.contains(&key.host) || self.open_windows.contains(key)
        });
        for key in due {
            let root = key.root.clone();
            self.send(
                &key,
                Pending::Changes(key.clone()),
                Request::GitStatus { root },
            );
        }
    }

    /// Fails requests that waited longer than [`REQUEST_DEADLINE`].
    pub fn expire(&mut self, now: Instant) {
        let late: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, (_, sent))| now.duration_since(*sent) >= REQUEST_DEADLINE)
            .map(|(ticket, _)| *ticket)
            .collect();
        for ticket in late {
            self.on_result(ticket, Err(FileError::timeout()));
        }
    }

    /// Fails the requests of a host that went away.
    pub fn host_disconnected(&mut self, host: &str) {
        self.offline.insert(host.to_owned());
        self.watch_updates.retain(|key, _| key.host != host);
        let lost: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, (pending, _))| pending.key().host == host)
            .map(|(ticket, _)| *ticket)
            .collect();
        for ticket in lost {
            self.on_result(ticket, Err(FileError::disconnected()));
        }
        self.changes.host_disconnected(host);
        self.outbox
            .retain(|out| self.pending.contains_key(&out.ticket));
    }

    /// Resubscribes and refreshes every visible project after its host reconnects.
    pub fn host_connected(&mut self, host: &str) {
        self.offline.remove(host);
        let keys: Vec<ProjectKey> = self
            .visible_keys()
            .into_iter()
            .filter(|key| key.host == host)
            .collect();
        for key in keys {
            self.sync_watch(&key, true);
        }
    }

    /// `fileBrowser` in `ui-state.json` (section 15.6).
    pub fn to_json(&self) -> Value {
        let mut keys: Vec<&ProjectKey> = self.projects.keys().collect();
        keys.sort();
        let projects: Vec<Value> = keys
            .into_iter()
            .map(|key| {
                let project = &self.projects[key];
                let tabs: Vec<Value> = project
                    .tabs
                    .iter()
                    .take(SAVED_TABS)
                    .map(|tab| json!({ "path": tab.path, "mode": tab.mode.as_str() }))
                    .collect();
                let expanded: Vec<&String> = project.expanded.iter().take(SAVED_EXPANDED).collect();
                let mut object = json!({
                    "host": key.host,
                    "root": key.root,
                    "tabs": tabs,
                    "expanded": expanded,
                    "view": project.side_view.as_str(),
                    "treeCollapsed": project.tree_collapsed,
                });
                if let Some(active) = project.active.filter(|a| *a < SAVED_TABS) {
                    object["active"] = json!(active);
                }
                if let Some(session) = self.last_session.get(key) {
                    object["lastSession"] = json!(session);
                }
                object
            })
            .collect();
        json!({ "projects": projects })
    }

    /// Restores projects saved by [`FileBrowser::to_json`]. No file window is open after a
    /// restart, so nothing is visible and no request goes out until one opens (`open_window`).
    /// Bad entries are skipped.
    pub fn from_json(value: &Value) -> FileBrowser {
        let mut browser = FileBrowser::default();
        let projects = value
            .get("projects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in projects {
            let (Some(host), Some(root)) = (
                item.get("host").and_then(Value::as_str),
                item.get("root").and_then(Value::as_str),
            ) else {
                continue;
            };
            let key = ProjectKey::new(host, root);
            let mut project = ProjectView::new(key.clone());
            if let Some(tabs) = item.get("tabs").and_then(Value::as_array) {
                for tab in tabs.iter().take(SAVED_TABS) {
                    let Some(path) = tab.get("path").and_then(Value::as_str) else {
                        continue;
                    };
                    let mode = tab
                        .get("mode")
                        .and_then(Value::as_str)
                        .and_then(TabMode::parse)
                        .unwrap_or_else(|| TabMode::default_for(path));
                    project.tabs.push(Tab {
                        path: path.to_owned(),
                        mode,
                        content: TabContent::Loading {
                            received: Vec::new(),
                            size: 0,
                            version: String::new(),
                        },
                        flags: TabFlags {
                            restored: true,
                            ..TabFlags::default()
                        },
                    });
                }
            }
            project.active = item
                .get("active")
                .and_then(Value::as_u64)
                .map(|a| a as usize)
                .filter(|a| *a < project.tabs.len())
                .or(if project.tabs.is_empty() {
                    None
                } else {
                    Some(0)
                });
            if let Some(expanded) = item.get("expanded").and_then(Value::as_array) {
                project.expanded = expanded
                    .iter()
                    .filter_map(Value::as_str)
                    .take(SAVED_EXPANDED)
                    .map(str::to_owned)
                    .collect();
            }
            project.side_view =
                SideView::parse(item.get("view").and_then(Value::as_str).unwrap_or(""));
            project.tree_collapsed = item
                .get("treeCollapsed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(session) = item.get("lastSession").and_then(Value::as_str) {
                browser.last_session.insert(key.clone(), session.to_owned());
            }
            browser.projects.insert(key, project);
        }
        browser
    }

    /// Writes this browser into the `ui-state.json` extra fields.
    pub fn save_into(&mut self, extra: &mut Map<String, Value>) {
        extra.insert("fileBrowser".to_owned(), self.to_json());
        self.dirty = false;
    }
}

/// One visible line of the file tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeRow {
    Entry {
        depth: usize,
        path: String,
        name: String,
        is_dir: bool,
        expanded: bool,
        ignored: bool,
        outside: bool,
        git: Option<GitFileStatus>,
        has_changes: bool,
    },
    Note {
        depth: usize,
        text: String,
    },
}

/// The visible rows of a project's tree: expanded directories show their children.
pub fn tree_rows(project: &ProjectView) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    push_rows(project, "", 0, &mut rows);
    rows
}

fn push_rows(project: &ProjectView, dir: &str, depth: usize, rows: &mut Vec<TreeRow>) {
    let note = |text: &str| TreeRow::Note {
        depth,
        text: text.to_owned(),
    };
    match project.dirs.get(dir) {
        None | Some(DirState::Loading) => rows.push(note("正在加载…")),
        Some(DirState::Failed(message)) => rows.push(note(message)),
        Some(DirState::Loaded { entries, truncated }) => {
            if entries.is_empty() {
                rows.push(note("空目录"));
            }
            for entry in entries {
                let path = if dir.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{dir}/{}", entry.name)
                };
                let is_dir = entry.kind == EntryKind::Dir;
                let expanded = is_dir && project.expanded.contains(&path);
                rows.push(TreeRow::Entry {
                    depth,
                    name: entry.name.clone(),
                    is_dir,
                    expanded,
                    ignored: entry.ignored,
                    outside: entry.outside,
                    git: project.git.get(&path).copied(),
                    has_changes: is_dir && project.dir_has_changes(&path),
                    path: path.clone(),
                });
                if expanded {
                    push_rows(project, &path, depth + 1, rows);
                }
            }
            if *truncated {
                rows.push(note("只显示前 10000 项"));
            }
        }
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, FileError> {
    result_as(value).map_err(|error| FileError::new("io", error.to_string()))
}

/// Directories first, then files, each by name ignoring case.
fn sort_entries(mut entries: Vec<DirEntry>) -> Vec<DirEntry> {
    entries.sort_by(|a, b| {
        let a_dir = a.kind == EntryKind::Dir;
        let b_dir = b.kind == EntryKind::Dir;
        b_dir
            .cmp(&a_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    entries
}

/// UTF-8 (BOM stripped) becomes editable text; anything else is shown lossily, read-only.
fn decode_text(bytes: Vec<u8>, version: String, size: u64, bom: bool) -> TabContent {
    let body = if bom && bytes.starts_with(b"\xEF\xBB\xBF") {
        bytes[3..].to_vec()
    } else {
        bytes
    };
    let (text, lossy) = match String::from_utf8(body) {
        Ok(text) => (text, false),
        Err(error) => (String::from_utf8_lossy(error.as_bytes()).into_owned(), true),
    };
    TabContent::Text {
        crlf: editor::uses_crlf(&text),
        mixed: editor::mixed_line_endings(&text),
        text,
        version,
        size,
        bom,
        lossy,
    }
}

#[cfg(test)]
mod tests;
