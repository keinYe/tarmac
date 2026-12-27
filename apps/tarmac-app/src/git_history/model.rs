//! Pure state & ticket/outbox RPC controller for independent read-only Git History windows
//! (`docs/app-rust-spec.md` §14.3).

use std::collections::HashMap;

use tarmac_proto::{
    GIT_LOG_DEFAULT_LIMIT, GitCommitSummary, GitLogResult, GitShowResult, Request, result_as,
};

use super::graph::{GraphRow, layout_graph};
use crate::files::ProjectKey;
use crate::files::client::{FileError, FileResult};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GitScope {
    #[default]
    AllBranches,
    CurrentBranch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitLogState {
    Idle,
    Loading,
    Ready,
    Unsupported(String),
    NotRepo,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitShowState {
    Loading,
    Ready(GitShowResult),
    Error(String),
}

#[derive(Debug, Clone)]
pub struct ProjectGitHistory {
    pub scope: GitScope,
    pub branch: Option<String>,
    pub commits: Vec<GitCommitSummary>,
    pub graph: Vec<GraphRow>,
    pub next_after: Option<String>,
    pub truncated: bool,
    pub loading_more: bool,
    pub state: GitLogState,
    pub selected_hash: Option<String>,
    pub details: HashMap<String, GitShowState>,
    /// The only file shown on the right; `None` shows all of them.
    pub file_filter: Option<String>,
    /// The commit list is shown.
    pub list_open: bool,
    /// The selected commit's files are listed under it.
    pub files_open: bool,
    /// All of them, not only the first `COMMIT_FILES_SHOWN`.
    pub all_files: bool,
    /// The whole commit message is shown.
    pub body_open: bool,
}

/// Files listed under a commit before "show all".
pub const COMMIT_FILES_SHOWN: usize = 10;

impl ProjectGitHistory {
    pub fn new() -> Self {
        Self {
            scope: GitScope::AllBranches,
            branch: None,
            commits: Vec::new(),
            graph: Vec::new(),
            next_after: None,
            truncated: false,
            loading_more: false,
            state: GitLogState::Idle,
            selected_hash: None,
            details: HashMap::new(),
            file_filter: None,
            list_open: true,
            files_open: true,
            all_files: false,
            body_open: false,
        }
    }

    pub fn selected_detail(&self) -> Option<&GitShowState> {
        let hash = self.selected_hash.as_deref()?;
        self.details.get(hash)
    }

    /// How many files are listed under the selected commit.
    pub fn listed_files(&self) -> usize {
        match self.selected_detail() {
            Some(GitShowState::Ready(detail)) if self.files_open => {
                let limit = if self.all_files {
                    usize::MAX
                } else {
                    COMMIT_FILES_SHOWN
                };
                detail.files.len().min(limit)
            }
            _ => 0,
        }
    }

    fn rebuild_graph(&mut self) {
        let single_lane = self.scope == GitScope::CurrentBranch;
        self.graph = layout_graph(&self.commits, single_lane);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GitOutgoing {
    pub host: String,
    pub ticket: u64,
    pub request: Request,
}

#[derive(Debug, Clone)]
enum PendingGit {
    Log {
        key: ProjectKey,
        scope: GitScope,
        append: bool,
    },
    Show {
        key: ProjectKey,
        hash: String,
    },
}

#[derive(Debug, Default)]
pub struct GitHistoryStore {
    pub projects: HashMap<ProjectKey, ProjectGitHistory>,
    next_ticket: u64,
    pending: HashMap<u64, PendingGit>,
    outbox: Vec<GitOutgoing>,
}

impl GitHistoryStore {
    pub fn drain_outbox(&mut self) -> Vec<GitOutgoing> {
        std::mem::take(&mut self.outbox)
    }

    pub fn get(&self, key: &ProjectKey) -> Option<&ProjectGitHistory> {
        self.projects.get(key)
    }

    /// Opens or refreshes a project's read-only Git history view.
    /// If the host daemon does not advertise `gitHistoryVersion: 1`, degrades cleanly without
    /// queueing any RPC requests.
    pub fn open(&mut self, key: ProjectKey, supported: bool) {
        let fresh = !self.projects.contains_key(&key);
        self.projects
            .entry(key.clone())
            .or_insert_with(ProjectGitHistory::new);
        if fresh {
            self.refresh(&key, supported);
        } else if !supported {
            if let Some(proj) = self.projects.get_mut(&key) {
                proj.state = GitLogState::Unsupported(unsupported_message(&key));
            }
        } else if self
            .projects
            .get(&key)
            .is_some_and(|p| matches!(p.state, GitLogState::Unsupported(_) | GitLogState::Error(_)))
        {
            self.refresh(&key, true);
        }
    }

    pub fn refresh(&mut self, key: &ProjectKey, supported: bool) {
        let Some(proj) = self.projects.get_mut(key) else {
            return;
        };
        if !supported {
            proj.state = GitLogState::Unsupported(unsupported_message(key));
            proj.loading_more = false;
            return;
        }
        let scope = proj.scope;
        proj.state = GitLogState::Loading;
        proj.loading_more = false;
        proj.next_after = None;
        proj.details.clear();
        proj.file_filter = None;
        self.send(
            key,
            PendingGit::Log {
                key: key.clone(),
                scope,
                append: false,
            },
            Request::GitLog {
                root: key.root.clone(),
                all_branches: scope == GitScope::AllBranches,
                limit: Some(GIT_LOG_DEFAULT_LIMIT),
                after: None,
            },
        );
    }

    pub fn set_scope(&mut self, key: &ProjectKey, scope: GitScope, supported: bool) {
        let Some(proj) = self.projects.get_mut(key) else {
            return;
        };
        if proj.scope == scope {
            return;
        }
        proj.scope = scope;
        proj.commits.clear();
        proj.graph.clear();
        proj.selected_hash = None;
        proj.file_filter = None;
        self.refresh(key, supported);
    }

    pub fn load_more(&mut self, key: &ProjectKey, supported: bool) {
        if !supported {
            return;
        }
        let Some(proj) = self.projects.get_mut(key) else {
            return;
        };
        if proj.loading_more {
            return;
        }
        let Some(after) = proj.next_after.clone() else {
            return;
        };
        let scope = proj.scope;
        proj.loading_more = true;
        self.send(
            key,
            PendingGit::Log {
                key: key.clone(),
                scope,
                append: true,
            },
            Request::GitLog {
                root: key.root.clone(),
                all_branches: scope == GitScope::AllBranches,
                limit: Some(GIT_LOG_DEFAULT_LIMIT),
                after: Some(after),
            },
        );
    }

    /// A click on a commit: selects it, or folds and unfolds the files of the selected one.
    pub fn click_commit(&mut self, key: &ProjectKey, hash: String, supported: bool) {
        if let Some(proj) = self.projects.get_mut(key)
            && proj.selected_hash.as_deref() == Some(hash.as_str())
            && matches!(proj.details.get(&hash), Some(GitShowState::Ready(_)))
        {
            proj.files_open = !proj.files_open;
            return;
        }
        self.select_commit(key, hash, supported);
    }

    pub fn select_commit(&mut self, key: &ProjectKey, hash: String, supported: bool) {
        let Some(proj) = self.projects.get_mut(key) else {
            return;
        };
        if proj.selected_hash.as_deref() != Some(hash.as_str()) {
            proj.selected_hash = Some(hash.clone());
            proj.file_filter = None;
            proj.files_open = true;
            proj.all_files = false;
            proj.body_open = false;
        }
        if !supported {
            return;
        }
        if matches!(
            proj.details.get(&hash),
            Some(GitShowState::Ready(_) | GitShowState::Loading)
        ) {
            return;
        }
        proj.details.insert(hash.clone(), GitShowState::Loading);
        self.send(
            key,
            PendingGit::Show {
                key: key.clone(),
                hash: hash.clone(),
            },
            Request::GitShow {
                root: key.root.clone(),
                hash,
            },
        );
    }

    /// Changes how a project's window is shown: file filter, folded parts.
    pub fn update_view(&mut self, key: &ProjectKey, change: impl FnOnce(&mut ProjectGitHistory)) {
        if let Some(proj) = self.projects.get_mut(key) {
            change(proj);
        }
    }

    pub fn close(&mut self, key: &ProjectKey) {
        self.projects.remove(key);
        self.pending.retain(|_, p| match p {
            PendingGit::Log { key: k, .. } | PendingGit::Show { key: k, .. } => k != key,
        });
        self.outbox
            .retain(|out| self.pending.contains_key(&out.ticket));
    }

    pub fn on_result(&mut self, ticket: u64, result: FileResult) {
        let Some(pending) = self.pending.remove(&ticket) else {
            return;
        };
        match pending {
            PendingGit::Log { key, scope, append } => {
                let Some(proj) = self.projects.get_mut(&key) else {
                    return;
                };
                if proj.scope != scope {
                    return;
                }
                proj.loading_more = false;
                match result.and_then(|v| {
                    result_as::<GitLogResult>(v).map_err(|e| FileError::new("io", e.to_string()))
                }) {
                    Ok(log) => {
                        proj.branch = log.branch;
                        proj.next_after = log.next_after;
                        proj.truncated = log.truncated;
                        if !log.available {
                            proj.commits.clear();
                            proj.graph.clear();
                            proj.selected_hash = None;
                            proj.state = GitLogState::NotRepo;
                            return;
                        }
                        if append {
                            for c in log.commits {
                                if !proj.commits.iter().any(|old| old.hash == c.hash) {
                                    proj.commits.push(c);
                                }
                            }
                        } else {
                            proj.commits = log.commits;
                        }
                        proj.rebuild_graph();
                        proj.state = GitLogState::Ready;
                        // Keeps the selection when it is still listed (a refresh dropped its
                        // detail, so it is read again), otherwise selects the newest commit.
                        let target = proj
                            .selected_hash
                            .clone()
                            .filter(|hash| proj.commits.iter().any(|c| &c.hash == hash))
                            .or_else(|| proj.commits.first().map(|c| c.hash.clone()));
                        match target {
                            Some(hash) => self.select_commit(&key, hash, true),
                            None => proj.selected_hash = None,
                        }
                    }
                    Err(err) if err.code == "unsupported" => {
                        proj.state = GitLogState::Unsupported(err.message);
                    }
                    Err(err) if err.code == "not-git-repo" => {
                        proj.commits.clear();
                        proj.graph.clear();
                        proj.state = GitLogState::NotRepo;
                    }
                    Err(err) if append && err.code == "not-found" => {
                        // The page anchor vanished (history rewritten): reload from the top.
                        self.refresh(&key, true);
                    }
                    Err(err) => {
                        if !append {
                            proj.state = GitLogState::Error(err.describe());
                        }
                    }
                }
            }
            PendingGit::Show { key, hash } => {
                let Some(proj) = self.projects.get_mut(&key) else {
                    return;
                };
                match result.and_then(|v| {
                    result_as::<GitShowResult>(v).map_err(|e| FileError::new("io", e.to_string()))
                }) {
                    Ok(detail) => {
                        proj.details.insert(hash, GitShowState::Ready(detail));
                    }
                    Err(err) => {
                        proj.details
                            .insert(hash, GitShowState::Error(err.describe()));
                    }
                }
            }
        }
    }

    fn send(&mut self, key: &ProjectKey, pending: PendingGit, request: Request) {
        self.next_ticket = self.next_ticket.wrapping_add(1).max(1);
        let ticket = self.next_ticket;
        self.pending.insert(ticket, pending);
        self.outbox.push(GitOutgoing {
            host: key.host.clone(),
            ticket,
            request,
        });
    }
}

fn unsupported_message(key: &ProjectKey) -> String {
    if key.is_remote() {
        format!(
            "远端主机「{}」当前运行的 Tarmac daemon 版本较旧，不支持只读 Git 历史（需要 gitHistoryVersion: 1）；请升级并重启远端 daemon。",
            key.host
        )
    } else {
        "本机当前运行的 Tarmac daemon 版本较旧，不支持只读 Git 历史（需要 gitHistoryVersion: 1）；请重启或升级 daemon。".to_owned()
    }
}

pub fn short_hash(hash: &str) -> &str {
    let end = hash.len().min(7);
    &hash[..end]
}

/// Formats a compact Chinese relative timestamp (e.g., "刚刚", "12 分钟前", "3 天前").
pub fn relative_time(timestamp_sec: i64, now_sec: i64) -> String {
    let delta = now_sec.saturating_sub(timestamp_sec);
    if delta < 60 {
        "刚刚".to_owned()
    } else if delta < 3600 {
        format!("{} 分钟前", delta / 60)
    } else if delta < 86_400 {
        format!("{} 小时前", delta / 3600)
    } else if delta < 86_400 * 30 {
        format!("{} 天前", delta / 86_400)
    } else if delta < 86_400 * 365 {
        format!("{} 个月前", (delta / (86_400 * 30)).max(1))
    } else {
        format!("{} 年前", (delta / (86_400 * 365)).max(1))
    }
}

/// Formats a read-only reference string inserted into a terminal session (without trailing Enter).
pub fn commit_reference(detail: &GitShowResult, file_path: Option<&str>) -> String {
    let short = short_hash(&detail.hash);
    match file_path {
        Some(path) if !path.is_empty() => format!("{path}@{short} "),
        _ => format!("commit {short} ({}) ", detail.subject.trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tarmac_proto::{GitCommitFileStatus, GitShowFile};

    fn sample_log(hashes: &[&str], next_after: Option<&str>) -> serde_json::Value {
        let commits: Vec<GitCommitSummary> = hashes
            .iter()
            .enumerate()
            .map(|(i, h)| GitCommitSummary {
                hash: (*h).to_owned(),
                parents: hashes
                    .get(i + 1)
                    .map(|p| vec![(*p).to_owned()])
                    .unwrap_or_default(),
                refs: Vec::new(),
                author: "Jane Doe".to_owned(),
                timestamp_sec: 1_700_000_000,
                subject: format!("subject {h}"),
                on_current: true,
            })
            .collect();
        serde_json::to_value(GitLogResult {
            available: true,
            branch: Some("main".to_owned()),
            commits,
            next_after: next_after.map(str::to_owned),
            truncated: next_after.is_some(),
        })
        .unwrap()
    }

    fn sample_show(hash: &str) -> serde_json::Value {
        serde_json::to_value(GitShowResult {
            hash: hash.to_owned(),
            parents: Vec::new(),
            author: "Jane Doe".to_owned(),
            timestamp_sec: 1_700_000_000,
            subject: format!("subject {hash}"),
            body: Some("detailed body".to_owned()),
            files: vec![GitShowFile {
                path: "src/lib.rs".to_owned(),
                status: GitCommitFileStatus::M,
                added: 4,
                removed: 1,
                diff: "@@ -1,2 +1,5 @@\n-old\n+new\n".to_owned(),
                binary: false,
                truncated: false,
            }],
            truncated: false,
        })
        .unwrap()
    }

    #[test]
    fn unsupported_daemon_degrades_cleanly_without_sending_requests() {
        let mut store = GitHistoryStore::default();
        let key = ProjectKey::new("remote-1", "/srv/app");
        store.open(key.clone(), false);
        assert!(store.drain_outbox().is_empty());
        assert!(matches!(
            store.get(&key).unwrap().state,
            GitLogState::Unsupported(_)
        ));
    }

    #[test]
    fn open_auto_selects_first_commit_caches_show_paginates_and_switches_scope() {
        let mut store = GitHistoryStore::default();
        let key = ProjectKey::new("local", "/home/me/app");
        store.open(key.clone(), true);
        let out = store.drain_outbox();
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].request,
            Request::GitLog {
                all_branches: true,
                after: None,
                ..
            }
        ));

        // Deliver page 1; first commit is automatically selected and git-show is requested.
        store.on_result(
            out[0].ticket,
            Ok(sample_log(&["aaaa1111", "bbbb2222"], Some("bbbb2222"))),
        );
        let proj = store.get(&key).unwrap();
        assert_eq!(proj.state, GitLogState::Ready);
        assert_eq!(proj.commits.len(), 2);
        assert_eq!(proj.graph.len(), 2);
        assert_eq!(proj.selected_hash.as_deref(), Some("aaaa1111"));

        let show_out = store.drain_outbox();
        assert_eq!(show_out.len(), 1);
        assert!(matches!(
            &show_out[0].request,
            Request::GitShow { hash, .. } if hash == "aaaa1111"
        ));
        store.on_result(show_out[0].ticket, Ok(sample_show("aaaa1111")));
        assert!(matches!(
            store.get(&key).unwrap().selected_detail(),
            Some(GitShowState::Ready(_))
        ));

        // Re-selecting cached commit does not emit another RPC.
        store.select_commit(&key, "aaaa1111".to_owned(), true);
        assert!(store.drain_outbox().is_empty());

        // Pagination appends page 2 and deduplicates boundary commit.
        store.load_more(&key, true);
        let page2_req = store.drain_outbox();
        assert_eq!(page2_req.len(), 1);
        assert!(matches!(
            &page2_req[0].request,
            Request::GitLog { after: Some(a), .. } if a == "bbbb2222"
        ));
        store.on_result(
            page2_req[0].ticket,
            Ok(sample_log(&["bbbb2222", "cccc3333"], None)),
        );
        let proj = store.get(&key).unwrap();
        assert_eq!(proj.commits.len(), 3);
        assert_eq!(proj.graph.len(), 3);
        assert_eq!(proj.next_after, None);

        // Switching scope to CurrentBranch clears and re-queries with all_branches = false.
        store.set_scope(&key, GitScope::CurrentBranch, true);
        let scope_req = store.drain_outbox();
        assert_eq!(scope_req.len(), 1);
        assert!(matches!(
            scope_req[0].request,
            Request::GitLog {
                all_branches: false,
                ..
            }
        ));
    }

    #[test]
    fn a_second_click_folds_the_files_and_a_new_selection_starts_over() {
        let mut store = GitHistoryStore::default();
        let key = ProjectKey::new("local", "/home/me/app");
        store.open(key.clone(), true);
        let out = store.drain_outbox();
        store.on_result(
            out[0].ticket,
            Ok(sample_log(&["aaaa1111", "bbbb2222"], None)),
        );
        let show = store.drain_outbox();
        // Nothing to list, and nothing to fold, before the files are known.
        store.click_commit(&key, "aaaa1111".to_owned(), true);
        assert_eq!(store.get(&key).unwrap().listed_files(), 0);
        assert!(store.get(&key).unwrap().files_open);

        let mut detail: GitShowResult = serde_json::from_value(sample_show("aaaa1111")).unwrap();
        let file = detail.files[0].clone();
        detail.files = (0..12)
            .map(|i| GitShowFile {
                path: format!("src/f{i}.rs"),
                ..file.clone()
            })
            .collect();
        store.on_result(show[0].ticket, Ok(serde_json::to_value(detail).unwrap()));
        assert_eq!(store.get(&key).unwrap().listed_files(), COMMIT_FILES_SHOWN);
        store.update_view(&key, |proj| {
            proj.all_files = true;
            proj.body_open = true;
            proj.file_filter = Some("src/f11.rs".to_owned());
        });
        assert_eq!(store.get(&key).unwrap().listed_files(), 12);

        store.click_commit(&key, "aaaa1111".to_owned(), true);
        let proj = store.get(&key).unwrap();
        assert_eq!(proj.listed_files(), 0);
        assert_eq!(proj.file_filter.as_deref(), Some("src/f11.rs"));
        store.click_commit(&key, "aaaa1111".to_owned(), true);
        assert_eq!(store.get(&key).unwrap().listed_files(), 12);
        assert!(store.drain_outbox().is_empty());

        store.click_commit(&key, "aaaa1111".to_owned(), true);
        store.click_commit(&key, "bbbb2222".to_owned(), true);
        let proj = store.get(&key).unwrap();
        assert!(proj.files_open && !proj.all_files && !proj.body_open);
        assert_eq!(proj.file_filter, None);

        // A failed read is tried again by the next click instead of folding.
        let show = store.drain_outbox();
        store.on_result(show[0].ticket, Err(FileError::new("io", "x")));
        store.click_commit(&key, "bbbb2222".to_owned(), true);
        assert_eq!(store.drain_outbox().len(), 1);
        assert!(store.get(&key).unwrap().files_open);
    }

    #[test]
    fn refresh_rereads_the_kept_selection_and_a_vanished_anchor_reloads() {
        let mut store = GitHistoryStore::default();
        let key = ProjectKey::new("local", "/home/me/app");
        store.open(key.clone(), true);
        let out = store.drain_outbox();
        store.on_result(
            out[0].ticket,
            Ok(sample_log(&["aaaa1111", "bbbb2222"], Some("bbbb2222"))),
        );
        let show = store.drain_outbox();
        store.on_result(show[0].ticket, Ok(sample_show("aaaa1111")));
        store.select_commit(&key, "bbbb2222".to_owned(), true);
        let show = store.drain_outbox();
        store.on_result(show[0].ticket, Ok(sample_show("bbbb2222")));

        // Refresh drops the cached details; the still-listed selection is read again.
        store.refresh(&key, true);
        let reload = store.drain_outbox();
        store.on_result(
            reload[0].ticket,
            Ok(sample_log(&["cccc3333", "bbbb2222"], None)),
        );
        assert_eq!(
            store.get(&key).unwrap().selected_hash.as_deref(),
            Some("bbbb2222")
        );
        let reread = store.drain_outbox();
        assert_eq!(reread.len(), 1);
        assert!(matches!(
            &reread[0].request,
            Request::GitShow { hash, .. } if hash == "bbbb2222"
        ));
        store.on_result(reread[0].ticket, Ok(sample_show("bbbb2222")));
        assert!(matches!(
            store.get(&key).unwrap().selected_detail(),
            Some(GitShowState::Ready(_))
        ));

        // A selection that disappeared after refresh moves to the newest commit.
        store.refresh(&key, true);
        let reload = store.drain_outbox();
        store.on_result(
            reload[0].ticket,
            Ok(sample_log(&["dddd4444"], Some("dddd4444"))),
        );
        assert_eq!(
            store.get(&key).unwrap().selected_hash.as_deref(),
            Some("dddd4444")
        );
        store.drain_outbox();

        // Loading more after the anchor vanished reloads the first page.
        store.load_more(&key, true);
        let more = store.drain_outbox();
        store.on_result(
            more[0].ticket,
            Err(FileError::new(
                "not-found",
                "git-log anchor commit not found",
            )),
        );
        let reload = store.drain_outbox();
        assert_eq!(reload.len(), 1);
        assert!(matches!(
            reload[0].request,
            Request::GitLog { after: None, .. }
        ));
        assert_eq!(store.get(&key).unwrap().state, GitLogState::Loading);
    }

    #[test]
    fn non_repo_and_relative_time_and_commit_ref_behave_cleanly() {
        let mut store = GitHistoryStore::default();
        let key = ProjectKey::new("local", "/home/me/plain");
        store.open(key.clone(), true);
        let out = store.drain_outbox();
        store.on_result(
            out[0].ticket,
            Ok(json!({
                "available": false,
                "commits": [],
                "truncated": false
            })),
        );
        assert_eq!(store.get(&key).unwrap().state, GitLogState::NotRepo);

        assert_eq!(relative_time(1000, 1020), "刚刚");
        assert_eq!(relative_time(1000, 1300), "5 分钟前");
        assert_eq!(relative_time(1000, 10_000), "2 小时前");
        assert_eq!(relative_time(0, 86_400 * 4), "4 天前");

        let detail: GitShowResult = serde_json::from_value(sample_show("abcdef123456")).unwrap();
        assert_eq!(
            commit_reference(&detail, None),
            "commit abcdef1 (subject abcdef123456) "
        );
        assert_eq!(
            commit_reference(&detail, Some("src/lib.rs")),
            "src/lib.rs@abcdef1 "
        );
    }
}
