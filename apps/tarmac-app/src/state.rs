//! Shared application state, persisted UI selection (`ui-state.json`) and per-pane recovery
//! limits (`docs/app-rust-spec.md` sections 4.2 and 10.3).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Map, Value};
use tarmac_proto::{DirectoryFacts, SessionInfo, SystemSample};
use tarmac_sys::files::{create_new_private, create_private_dir_all, sync_directory};

use crate::cards::hooks::{HookInstaller, HooksCardState};
use crate::cards::remote::{HostDialogState, PushPromptState, RemoveHostPromptState};
use crate::cards::shell_rc::ShellRcCardState;
use crate::files::{FileBrowser, ProjectKey, diff::DiffLayout};
use crate::remote::config::{HostStore, LOCAL_HOST, split_id};
use crate::remote::hosts::{HostState, HostView};
use crate::theme::{ThemeMode, ThemePalette};

/// Stops auto-retrying a session after this many consecutive stream or connection faults so one bad
/// session cannot keep the App reconnecting indefinitely.
pub const PANE_RETRIES: u8 = 3;

pub const UI_STATE_FILE: &str = "ui-state.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected,
    Reconnecting(String),
    /// Connected endpoint speaks an earlier protocol (v3 or v4); wait for explicit user choice
    /// (spec sections 4.3 and 14.1).
    LegacyDaemon(String),
    ShuttingDown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitPrompt {
    None,
    ConfirmSessions,
    DaemonUnavailable(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitlebarPopover {
    Context,
    Tokens,
    Quota,
    System,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InspectorTab {
    #[default]
    History,
    Diagnostics,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPaneState {
    pub session_id: String,
    pub instance_id: String,
    pub attached: bool,
    pub ready: bool,
    pub yielded: bool,
    pub faults: u8,
    pub drops: u8,
    pub blocked: bool,
    pub last_error: Option<String>,
}

impl SessionPaneState {
    pub fn new(session_id: impl Into<String>, instance_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            instance_id: instance_id.into(),
            attached: false,
            ready: false,
            yielded: false,
            faults: 0,
            drops: 0,
            blocked: false,
            last_error: None,
        }
    }

    pub fn mark_ready(&mut self) {
        self.attached = true;
        self.ready = true;
        self.yielded = false;
        self.faults = 0;
        self.drops = 0;
        self.blocked = false;
        self.last_error = None;
    }

    pub fn record_fault(&mut self, error: impl Into<String>) {
        self.attached = false;
        self.ready = false;
        self.faults = self.faults.saturating_add(1);
        self.last_error = Some(error.into());
        if self.faults >= PANE_RETRIES {
            self.blocked = true;
        }
    }

    pub fn record_drop(&mut self) {
        if self.attached && !self.ready {
            self.drops = self.drops.saturating_add(1);
            if self.drops >= PANE_RETRIES {
                self.blocked = true;
            }
        }
        self.attached = false;
        self.ready = false;
    }

    pub fn record_yielded(&mut self) {
        self.attached = false;
        self.ready = false;
        self.yielded = true;
    }

    pub fn manual_retry(&mut self) {
        self.faults = 0;
        self.drops = 0;
        self.blocked = false;
        self.yielded = false;
        self.last_error = None;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiState {
    pub selected_session_id: Option<String>,
    pub notifications_muted: bool,
    pub theme_mode: ThemeMode,
    pub diff_layout: DiffLayout,
    pub extra: Map<String, Value>,
}

/// Reads and writes `<data_dir_parent>/ui-state.json`, preserving unknown fields and never silently
/// overwriting a corrupt file.
#[derive(Debug, Clone)]
pub struct UiStateStore {
    path: PathBuf,
}

impl UiStateStore {
    pub fn for_data_dir(data_dir: &Path) -> Self {
        let root = data_dir.parent().unwrap_or(data_dir);
        Self {
            path: root.join(UI_STATE_FILE),
        }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<UiState, String> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(UiState::default());
            }
            Err(err) => return Err(format!("读取界面状态失败：{err}")),
        };
        let mut obj: Map<String, Value> =
            serde_json::from_str(&raw).map_err(|err| format!("界面状态格式无效：{err}"))?;
        let selected_session_id = obj
            .remove("selectedSessionId")
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.is_empty());
        let notifications_muted = obj
            .remove("notificationsMuted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let theme_mode = obj
            .remove("themeMode")
            .and_then(|v| v.as_str().and_then(ThemeMode::parse))
            .unwrap_or(ThemeMode::Dark);
        let diff_layout = obj
            .remove("diffLayout")
            .and_then(|v| v.as_str().and_then(DiffLayout::parse))
            .unwrap_or_default();
        obj.remove("v");
        Ok(UiState {
            selected_session_id,
            notifications_muted,
            theme_mode,
            diff_layout,
            extra: obj,
        })
    }

    pub fn save(&self, state: &UiState) -> Result<(), String> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| "无效的界面状态路径".to_owned())?;
        create_private_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;

        let mut obj = state.extra.clone();
        obj.insert("v".to_owned(), Value::from(1));
        match &state.selected_session_id {
            Some(id) if !id.is_empty() => {
                obj.insert("selectedSessionId".to_owned(), Value::String(id.clone()));
            }
            _ => {
                obj.remove("selectedSessionId");
            }
        }
        if state.notifications_muted {
            obj.insert("notificationsMuted".to_owned(), Value::Bool(true));
        } else {
            obj.remove("notificationsMuted");
        }
        obj.insert(
            "themeMode".to_owned(),
            Value::String(state.theme_mode.as_str().to_owned()),
        );
        obj.insert(
            "diffLayout".to_owned(),
            Value::String(state.diff_layout.as_str().to_owned()),
        );
        let body =
            serde_json::to_string_pretty(&obj).map_err(|e| format!("序列化界面状态失败：{e}"))?;
        let tmp = parent.join(format!("{UI_STATE_FILE}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let write_res = (|| -> std::io::Result<()> {
            let mut file = create_new_private(&tmp)?;
            file.write_all(body.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&tmp, &self.path)?;
            sync_directory(parent)
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_res.map_err(|e| format!("写入界面状态失败：{e}"))
    }
}

pub struct AppState {
    pub connection: ConnectionState,
    pub sessions: Vec<SessionInfo>,
    pub selected_session_id: Option<String>,
    pub panes: HashMap<String, SessionPaneState>,
    pub collapsed: HashSet<String>,
    pub branches: HashMap<String, String>,
    pub recent_projects: Vec<String>,
    pub clear_recent_armed: Option<(String, Instant)>,
    pub prev_system: Option<SystemSample>,
    pub curr_system: Option<SystemSample>,
    pub dismissed_cards: HashSet<String>,
    pub hook_installer: HookInstaller,
    pub hooks_card: HooksCardState,
    pub shell_rc_card: ShellRcCardState,
    pub host_store: HostStore,
    pub hosts: Vec<HostView>,
    pub remote_recent_projects: HashMap<String, Vec<String>>,
    /// Most-recently-used `(host_id, path)` pairs across local and remote hosts for unified history.
    pub recent_order: Vec<(String, String)>,
    pub remote_branches: HashMap<(String, String), String>,
    /// Main work tree of each project that is a linked Git worktree (section 15.10).
    pub worktrees: HashMap<ProjectKey, String>,
    pub remote_system: HashMap<String, (Option<SystemSample>, Option<SystemSample>)>,
    pub local_usage_supported: bool,
    pub local_git_history_supported: bool,
    pub host_dialog: Option<HostDialogState>,
    pub push_prompt: Option<PushPromptState>,
    pub remove_host_prompt: Option<RemoveHostPromptState>,
    pub hovered_brand: bool,
    pub open_popover: Option<TitlebarPopover>,
    pub inspector_tab: InspectorTab,
    pub expanded_history_ids: HashSet<String>,
    pub right_panel_open: bool,
    pub notifications_muted: bool,
    pub theme_mode: ThemeMode,
    /// The diff layout both secondary windows use when they are wide enough (section 15.11).
    pub diff_layout: DiffLayout,
    pub toast_notice: Option<(String, Instant)>,
    pub exit_prompt: ExitPrompt,
    pub last_error: Option<String>,
    pub default_cwd: String,
    pub ui_store: UiStateStore,
    pub ui_extra: Map<String, Value>,
    /// Project file browsers (spec section 15), restored from `ui-state.json`.
    pub files: FileBrowser,
    /// Context menu for a project or session in the sidebar.
    pub project_menu: Option<ProjectMenu>,
    /// `ui-state.json` could not be read at start: it is left untouched (spec section 4.2).
    ui_store_unreadable: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectMenu {
    pub kind: ProjectMenuKind,
    pub host: String,
    pub root: String,
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectMenuKind {
    Files,
    History,
    /// One live session of the project (section 10.5).
    Session {
        session_id: String,
        instance_id: String,
    },
}

impl AppState {
    pub fn new(data_dir: &Path, default_cwd: String) -> Self {
        let ui_store = UiStateStore::for_data_dir(data_dir);
        let mut selected_session_id = None;
        let mut notifications_muted = false;
        let mut theme_mode = ThemeMode::Dark;
        let mut diff_layout = DiffLayout::default();
        let mut last_error = None;
        let mut ui_extra = Map::new();
        let mut ui_store_unreadable = false;
        match ui_store.load() {
            Ok(loaded) => {
                selected_session_id = loaded.selected_session_id;
                notifications_muted = loaded.notifications_muted;
                theme_mode = loaded.theme_mode;
                diff_layout = loaded.diff_layout;
                ui_extra = loaded.extra;
            }
            Err(err) => {
                last_error = Some(err);
                ui_store_unreadable = true;
            }
        }
        let host_store = HostStore::for_data_dir(data_dir);
        let hosts = match host_store.load() {
            Ok(list) => list.into_iter().map(HostView::from_config).collect(),
            Err(err) => {
                if last_error.is_none() {
                    last_error = Some(err);
                }
                Vec::new()
            }
        };
        Self {
            connection: ConnectionState::Connecting,
            sessions: Vec::new(),
            selected_session_id,
            panes: HashMap::new(),
            collapsed: HashSet::new(),
            branches: HashMap::new(),
            recent_projects: Vec::new(),
            clear_recent_armed: None,
            prev_system: None,
            curr_system: None,
            dismissed_cards: HashSet::new(),
            hook_installer: HookInstaller::from_app(data_dir),
            hooks_card: HooksCardState::default(),
            shell_rc_card: ShellRcCardState::from_app(data_dir),
            host_store,
            hosts,
            remote_recent_projects: HashMap::new(),
            recent_order: Vec::new(),
            remote_branches: HashMap::new(),
            worktrees: HashMap::new(),
            remote_system: HashMap::new(),
            local_usage_supported: false,
            local_git_history_supported: false,
            host_dialog: None,
            push_prompt: None,
            remove_host_prompt: None,
            hovered_brand: false,
            open_popover: None,
            inspector_tab: InspectorTab::History,
            expanded_history_ids: HashSet::new(),
            right_panel_open: false,
            notifications_muted,
            theme_mode,
            diff_layout,
            toast_notice: None,
            exit_prompt: ExitPrompt::None,
            last_error,
            default_cwd,
            ui_store,
            files: ui_extra
                .get("fileBrowser")
                .map(FileBrowser::from_json)
                .unwrap_or_default(),
            ui_extra,
            project_menu: None,
            ui_store_unreadable,
        }
    }

    pub fn set_sessions_for_host(&mut self, host_id: &str, host_sessions: Vec<SessionInfo>) {
        for s in &host_sessions {
            self.reconcile_pane(s);
        }
        self.sessions
            .retain(|s| split_id(&s.session_id).0 != host_id);
        self.sessions.extend(host_sessions);
        if let Some(selected) = &self.selected_session_id
            && !self.sessions.iter().any(|s| &s.session_id == selected)
        {
            self.selected_session_id = self.sessions.first().map(|s| s.session_id.clone());
        } else if self.selected_session_id.is_none() {
            self.selected_session_id = self.sessions.first().map(|s| s.session_id.clone());
        }
    }

    pub fn remove_sessions_for_host(&mut self, host_id: &str) {
        self.sessions
            .retain(|s| split_id(&s.session_id).0 != host_id);
        self.panes.retain(|sid, _| split_id(sid).0 != host_id);
        if self
            .selected_session_id
            .as_deref()
            .is_some_and(|sid| split_id(sid).0 == host_id)
        {
            self.select_session(self.sessions.first().map(|s| s.session_id.clone()));
        }
    }

    pub fn selected_host_id(&self) -> &str {
        self.selected_session_id
            .as_deref()
            .map(|id| split_id(id).0)
            .unwrap_or(LOCAL_HOST)
    }

    pub fn host_view(&self, host_id: &str) -> Option<&HostView> {
        self.hosts.iter().find(|h| h.config.id == host_id)
    }

    pub fn set_branch(&mut self, host_id: &str, path: String, branch: String) {
        match (host_id == LOCAL_HOST, branch.is_empty()) {
            (true, false) => {
                self.branches.insert(path, branch);
            }
            (true, true) => {
                self.branches.remove(&path);
            }
            (false, false) => {
                self.remote_branches
                    .insert((host_id.to_owned(), path), branch);
            }
            (false, true) => {
                self.remote_branches.remove(&(host_id.to_owned(), path));
            }
        }
    }

    pub fn apply_directory_facts(&mut self, host_id: &str, facts: Vec<DirectoryFacts>) {
        for item in facts {
            let key = ProjectKey::new(host_id, item.path.clone());
            match item.worktree_of {
                Some(main) => self.worktrees.insert(key, main),
                None => self.worktrees.remove(&key),
            };
            self.set_branch(host_id, item.path, item.branch);
        }
    }

    /// The session an open session menu acts on, while that very instance is still running.
    pub fn menu_session(&self) -> Option<&SessionInfo> {
        let ProjectMenuKind::Session {
            session_id,
            instance_id,
        } = &self.project_menu.as_ref()?.kind
        else {
            return None;
        };
        self.sessions
            .iter()
            .find(|s| s.alive && s.session_id == *session_id && s.instance_id == *instance_id)
    }

    /// Closes a session menu whose session ended or was replaced (section 10.5).
    pub fn drop_stale_menu(&mut self) {
        let for_session = self
            .project_menu
            .as_ref()
            .is_some_and(|menu| matches!(menu.kind, ProjectMenuKind::Session { .. }));
        if for_session && self.menu_session().is_none() {
            self.project_menu = None;
        }
    }

    pub fn is_host_disconnected(&self, host_id: &str) -> bool {
        if host_id == LOCAL_HOST {
            return false;
        }
        self.host_view(host_id)
            .is_some_and(|h| h.state != HostState::Connected)
    }

    pub fn has_connected_remote(&self) -> bool {
        self.hosts.iter().any(|h| h.state == HostState::Connected)
    }

    pub fn upsert_session(&mut self, info: SessionInfo) {
        self.reconcile_pane(&info);
        if let Some(existing) = self
            .sessions
            .iter_mut()
            .find(|s| s.session_id == info.session_id)
        {
            *existing = info;
        } else {
            let sid = info.session_id.clone();
            self.sessions.push(info);
            if self.selected_session_id.is_none() {
                self.selected_session_id = Some(sid);
            }
        }
    }

    fn reconcile_pane(&mut self, info: &SessionInfo) {
        match self.panes.get_mut(&info.session_id) {
            Some(pane) if pane.instance_id != info.instance_id => {
                *pane = SessionPaneState::new(&info.session_id, &info.instance_id);
            }
            Some(_) => {}
            None => {
                self.panes.insert(
                    info.session_id.clone(),
                    SessionPaneState::new(&info.session_id, &info.instance_id),
                );
            }
        }
    }

    pub fn select_session(&mut self, session_id: Option<String>) {
        self.selected_session_id = session_id;
        self.save_ui_state();
    }

    pub fn palette(&self) -> ThemePalette {
        ThemePalette::for_mode(self.theme_mode)
    }

    pub fn toggle_theme_mode(&mut self) {
        self.theme_mode = self.theme_mode.toggle();
        self.save_ui_state();
    }

    pub fn toggle_popover(&mut self, popover: TitlebarPopover) {
        self.open_popover = if self.open_popover == Some(popover) {
            None
        } else {
            Some(popover)
        };
    }

    pub fn close_popover(&mut self) {
        self.open_popover = None;
    }

    pub fn record_recent_touch(&mut self, host_id: &str, path: &str) {
        if path.is_empty() {
            return;
        }
        self.recent_order
            .retain(|(h, p)| !(h == host_id && p == path));
        self.recent_order
            .insert(0, (host_id.to_owned(), path.to_owned()));
        if self.recent_order.len() > 64 {
            self.recent_order.truncate(64);
        }
    }

    pub fn toggle_notifications_muted(&mut self) {
        self.notifications_muted = !self.notifications_muted;
        self.save_ui_state();
    }

    pub fn set_diff_layout(&mut self, layout: DiffLayout) {
        self.diff_layout = layout;
        self.save_ui_state();
    }

    /// Saves the file browsers into `ui-state.json`.
    pub fn save_files_state(&mut self) {
        self.files.save_into(&mut self.ui_extra);
        self.save_ui_state();
    }

    fn save_ui_state(&self) {
        if self.ui_store_unreadable {
            return;
        }
        let _ = self.ui_store.save(&UiState {
            selected_session_id: self.selected_session_id.clone(),
            notifications_muted: self.notifications_muted,
            theme_mode: self.theme_mode,
            diff_layout: self.diff_layout,
            extra: self.ui_extra.clone(),
        });
    }

    pub fn selected_session(&self) -> Option<&SessionInfo> {
        let id = self.selected_session_id.as_deref()?;
        self.sessions.iter().find(|s| s.session_id == id)
    }

    pub fn active_cwd(&self) -> String {
        self.selected_session()
            .map(|s| s.cwd.clone())
            .filter(|cwd| !cwd.is_empty())
            .unwrap_or_else(|| self.default_cwd.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn ui_state_store_missing_roundtrip_preserves_unknown_fields_and_rejects_corrupt() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("tarmac-app").join("m0");
        let store = UiStateStore::for_data_dir(&data_dir);
        assert_eq!(store.load().unwrap(), UiState::default());

        let mut extra = Map::new();
        extra.insert("customFlag".to_owned(), Value::Bool(true));
        store
            .save(&UiState {
                selected_session_id: Some("sess-1".to_owned()),
                notifications_muted: true,
                theme_mode: ThemeMode::Light,
                diff_layout: DiffLayout::Split,
                extra,
            })
            .unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.selected_session_id.as_deref(), Some("sess-1"));
        assert!(loaded.notifications_muted);
        assert_eq!(loaded.theme_mode, ThemeMode::Light);
        assert_eq!(loaded.diff_layout, DiffLayout::Split);
        assert_eq!(loaded.extra.get("customFlag"), Some(&Value::Bool(true)));

        // A legacy or invalid themeMode or diffLayout falls back without failing the load.
        fs::write(
            store.path(),
            r#"{"v":1,"themeMode":"unknown","diffLayout":3,"keep":1}"#,
        )
        .unwrap();
        let fallback = store.load().unwrap();
        assert_eq!(fallback.theme_mode, ThemeMode::Dark);
        assert_eq!(fallback.diff_layout, DiffLayout::Unified);
        assert_eq!(fallback.extra.get("keep"), Some(&Value::from(1)));

        // Corrupt JSON must error without overwriting the file.
        fs::write(store.path(), "{broken").unwrap();
        assert!(store.load().is_err());
        assert_eq!(fs::read_to_string(store.path()).unwrap(), "{broken");

        // An App started over it reports the error and never rewrites it, even when the
        // selection or the file browsers change.
        let mut state = AppState::new(&data_dir, String::new());
        assert!(state.last_error.is_some());
        state.select_session(Some("sess-2".to_owned()));
        state
            .files
            .open_project(crate::files::ProjectKey::new("local", "/p"), None);
        state.save_files_state();
        assert_eq!(fs::read_to_string(store.path()).unwrap(), "{broken");
    }

    #[test]
    fn pane_retries_block_after_three_faults_or_drops_until_manual_retry() {
        let mut pane = SessionPaneState::new("s1", "i1");
        pane.record_fault("bad snapshot");
        pane.record_fault("bad snapshot");
        assert!(!pane.blocked);
        pane.record_fault("bad snapshot");
        assert!(pane.blocked);

        pane.manual_retry();
        assert!(!pane.blocked);
        assert_eq!(pane.faults, 0);

        for _ in 0..PANE_RETRIES {
            pane.attached = true;
            pane.ready = false;
            pane.record_drop();
        }
        assert!(pane.blocked);

        pane.mark_ready();
        assert!(!pane.blocked);
        assert_eq!(pane.drops, 0);
    }
}
