//! Root GPUI view, global key actions, local + remote daemon pumps, pane host,
//! onboarding cards, host management modals, and close lifecycle.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    Context, Entity, FocusHandle, Focusable, IntoElement, KeyBinding, KeyDownEvent, Render, Task,
    Window, actions, div, prelude::*, px,
};
use tarmac_proto::{ServerEvent, SessionInfo};
use tokio::sync::mpsc;

use crate::cards::hooks::HookProvider;
use crate::cards::remote::{
    DialogField, DialogKeyOutcome, HostDialogState, PushPromptState, RemoveHostPromptState,
};
use crate::daemon::{DaemonBridge, DaemonCommand, DaemonUpdate, new_uuid_v4, resolve_data_dir};
use crate::files::ProjectKey;
use crate::notify::{ClickOutcome, NotificationController, resolve_click};
use crate::remote::bridge::ConnectOptions;
use crate::remote::config::{
    HostConfig, HostDraft, LOCAL_HOST, is_legacy_electron_command, new_host_id, split_id,
};
use crate::remote::hosts::{HostState, HostView, RemoteCommand, RemoteHostManager, RemoteUpdate};
use crate::sidebar::model::live_dir;
use crate::sidebar::projects::ProjectStore;
use crate::state::{AppState, ConnectionState, ExitPrompt, ProjectMenu, ProjectMenuKind};
use crate::terminal::TerminalPaneView;
use crate::time::now_ms;
use crate::usage_dashboard::{
    DashboardState, DashboardView, FilterMenu, HostAvailability, HostFilter, ProjectFilter,
    UsageQuery,
};
use crate::{cards, files, panels, sidebar, terminal, theme, titlebar};

const SYSTEM_POLL_INTERVAL: Duration = Duration::from_secs(2);
const CLEAR_RECENT_WINDOW: Duration = Duration::from_secs(4);

actions!(
    tarmac_app,
    [
        NewShell,
        ToggleHistory,
        ToggleFiles,
        SaveFile,
        GoToLine,
        CloseFileTab,
        QuickOpen,
        FindInFiles,
        RenameSelected,
        DeleteSelected
    ]
);

pub fn bind_global_keys(cx: &mut gpui::App) {
    cx.bind_keys(key_bindings());
}

fn key_bindings() -> Vec<KeyBinding> {
    vec![
        // The component Root binds Tab/Shift+Tab to focus traversal, and bindings run before the
        // terminal's key handler. Agents use them to accept suggestions and switch modes.
        KeyBinding::new("tab", gpui::NoAction, Some("Terminal")),
        KeyBinding::new("shift-tab", gpui::NoAction, Some("Terminal")),
        KeyBinding::new("ctrl-shift-n", NewShell, None),
        KeyBinding::new("ctrl-shift-h", ToggleHistory, None),
        KeyBinding::new("ctrl-shift-e", ToggleFiles, None),
        // Only inside the file browser: in a terminal Ctrl+S belongs to the shell.
        KeyBinding::new("ctrl-s", SaveFile, Some("FileBrowser")),
        KeyBinding::new("ctrl-g", GoToLine, Some("FileBrowser")),
        KeyBinding::new("ctrl-w", CloseFileTab, Some("FileBrowser")),
        KeyBinding::new("ctrl-p", QuickOpen, Some("FileBrowser")),
        KeyBinding::new("ctrl-shift-f", FindInFiles, Some("FileBrowser")),
        KeyBinding::new("f2", RenameSelected, Some("FileTree")),
        KeyBinding::new("delete", DeleteSelected, Some("FileTree")),
    ]
}

pub struct TarmacAppView {
    pub state: AppState,
    app_root: PathBuf,
    bridge: DaemonBridge,
    remote_mgr: RemoteHostManager,
    project_store: ProjectStore,
    pane_views: HashMap<String, Entity<TerminalPaneView>>,
    last_workspace_paths: HashMap<String, Vec<String>>,
    last_read_sent: Option<(String, String, u64)>,
    pending_focus: Option<String>,
    focus: FocusHandle,
    notify: NotificationController,
    notify_click_tx: mpsc::UnboundedSender<String>,
    allow_quit: bool,
    exit_pending: bool,
    pub(crate) titlebar_drag_origin: Option<gpui::Point<gpui::Pixels>>,
    pub files_ui: files::ui::FilesUi,
    dashboard: DashboardState,
    dashboard_open: bool,
    dashboard_previous_focus: Option<FocusHandle>,
    skip_file_refocus_once: bool,
    _pump: Task<()>,
    _remote_pump: Task<()>,
    _sys_poll: Task<()>,
    _notify_pump: Task<()>,
}

impl TarmacAppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let data_dir = resolve_data_dir();
        let app_root = data_dir.parent().unwrap_or(&data_dir).to_path_buf();
        let project_store = ProjectStore::for_data_dir(&data_dir);
        let default_cwd = std::env::current_dir()
            .ok()
            .or_else(tarmac_sys::env::home_dir)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut state = AppState::new(&data_dir, default_cwd);
        match project_store.list() {
            Ok(list) => state.recent_projects = list,
            Err(err) if state.last_error.is_none() => state.last_error = Some(err),
            Err(_) => {}
        }
        for host in &state.hosts {
            let hid = &host.config.id;
            if let Ok(list) =
                ProjectStore::from_file(app_root.join(format!("projects-{hid}.json"))).list()
            {
                state.remote_recent_projects.insert(hid.clone(), list);
            }
        }

        let initial_hosts: Vec<HostConfig> = state.hosts.iter().map(|h| h.config.clone()).collect();
        let (bridge, mut upd_rx) = DaemonBridge::start(data_dir);
        let (remote_mgr, mut rem_rx) =
            RemoteHostManager::start(new_uuid_v4(), initial_hosts, ConnectOptions::default());
        let (notify_click_tx, mut notify_click_rx) = mpsc::unbounded_channel::<String>();
        let focus = cx.focus_handle();

        let _pump = cx.spawn_in(window, async move |this, cx| {
            while let Some(update) = upd_rx.recv().await {
                let res = this.update_in(cx, |view, window, cx| {
                    view.apply_update(update, window, cx);
                });
                if res.is_err() {
                    break;
                }
            }
        });

        let _remote_pump = cx.spawn_in(window, async move |this, cx| {
            while let Some(update) = rem_rx.recv().await {
                let res = this.update_in(cx, |view, window, cx| {
                    view.apply_remote_update(update, window, cx);
                });
                if res.is_err() {
                    break;
                }
            }
        });

        let poll_bridge = bridge.clone();
        let poll_remote = remote_mgr.clone();
        let _sys_poll = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(SYSTEM_POLL_INTERVAL).await;
                let res = this.update_in(cx, |view, window, cx| {
                    view.state.files.expire(Instant::now());
                    view.state.files.tick(Instant::now());
                    view.flush_files();
                    if window.is_window_active() {
                        if matches!(view.state.connection, ConnectionState::Connected) {
                            poll_bridge.send(DaemonCommand::System);
                        }
                        let sel_host = view.state.selected_host_id().to_owned();
                        if sel_host != LOCAL_HOST && !view.state.is_host_disconnected(&sel_host) {
                            poll_remote.send(RemoteCommand::System { host_id: sel_host });
                        }
                    } else {
                        let mut changed = view.state.prev_system.take().is_some();
                        for (prev, _) in view.state.remote_system.values_mut() {
                            if prev.take().is_some() {
                                changed = true;
                            }
                        }
                        if changed {
                            cx.notify();
                        }
                    }
                });
                if res.is_err() {
                    break;
                }
            }
        });

        let _notify_pump = cx.spawn_in(window, async move |this, cx| {
            while let Some(session_id) = notify_click_rx.recv().await {
                let res = this.update_in(cx, |view, window, cx| {
                    view.handle_notification_click(&session_id, window, cx);
                });
                if res.is_err() {
                    break;
                }
            }
        });

        Self {
            state,
            app_root,
            bridge,
            remote_mgr,
            project_store,
            pane_views: HashMap::new(),
            last_workspace_paths: HashMap::new(),
            last_read_sent: None,
            pending_focus: None,
            focus,
            notify: NotificationController::new(),
            notify_click_tx,
            allow_quit: false,
            exit_pending: false,
            titlebar_drag_origin: None,
            dashboard: DashboardState::default(),
            dashboard_open: false,
            dashboard_previous_focus: None,
            skip_file_refocus_once: false,
            files_ui: {
                // Previews left by an App that did not exit cleanly.
                files::local::clean_previews(
                    &std::env::temp_dir(),
                    std::process::id(),
                    files::local::STALE_PREVIEW_AGE,
                );
                files::ui::FilesUi::default()
            },
            _pump,
            _remote_pump,
            _sys_poll,
            _notify_pump,
        }
    }

    fn host_project_store(&self, host_id: &str) -> ProjectStore {
        if host_id == LOCAL_HOST {
            self.project_store.clone()
        } else {
            ProjectStore::from_file(self.app_root.join(format!("projects-{host_id}.json")))
        }
    }

    pub fn should_close_window(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.allow_quit {
            return true;
        }
        if !self.exit_pending
            && self.files_ui.dialog.is_none()
            && self.confirm_unsaved_before_exit(cx)
        {
            self.begin_exit(cx);
        }
        false
    }

    pub fn toggle_group(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.state.collapsed.remove(&key) {
            self.state.collapsed.insert(key);
        }
        cx.notify();
    }

    pub fn toggle_notifications_muted(&mut self, cx: &mut Context<Self>) {
        self.state.toggle_notifications_muted();
        cx.notify();
    }

    fn dispatch_notifications(&self, items: Vec<tarmac_sys::notify::NotificationRequest>) {
        for req in items {
            let tx = self.notify_click_tx.clone();
            tarmac_sys::notify::send_notification(req, move |sid| {
                let _ = tx.send(sid);
            });
        }
    }

    fn handle_notification_click(
        &mut self,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.activate_window();
        cx.activate(true);
        match resolve_click(session_id, &self.state.sessions) {
            ClickOutcome::FocusSession(sid) => {
                self.select_session(sid, cx);
            }
            ClickOutcome::SessionExited(msg) => {
                self.state.toast_notice = Some((msg, Instant::now() + Duration::from_secs(4)));
                cx.notify();
            }
        }
    }

    fn host_configs(&self) -> Vec<HostConfig> {
        self.state.hosts.iter().map(|h| h.config.clone()).collect()
    }

    fn notify_for_host_list(&mut self, host_id: &str, window: &Window) {
        let host_sessions: Vec<SessionInfo> = self
            .state
            .sessions
            .iter()
            .filter(|s| split_id(&s.session_id).0 == host_id)
            .cloned()
            .collect();
        let hosts = self.host_configs();
        let items = self.notify.on_session_list(
            host_id,
            &host_sessions,
            &hosts,
            self.state.selected_session_id.as_deref(),
            window.is_window_active(),
            self.state.notifications_muted,
            now_ms().max(0) as u64,
        );
        self.dispatch_notifications(items);
    }

    fn notify_for_session(&mut self, session: &SessionInfo, window: &Window) {
        let hosts = self.host_configs();
        if let Some(req) = self.notify.on_session_info(
            session,
            &hosts,
            self.state.selected_session_id.as_deref(),
            window.is_window_active(),
            self.state.notifications_muted,
            now_ms().max(0) as u64,
        ) {
            self.dispatch_notifications(vec![req]);
        }
    }

    pub fn select_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.state.select_session(Some(session_id.clone()));
        self.remember_project_session();
        if self.state.files.showing.is_some() {
            self.state.files.hide();
            self.flush_files();
        }
        self.pending_focus = Some(session_id);
        self.sync_onboarding_cards();
        self.mark_selected_read();
        let host_id = self.state.selected_host_id().to_owned();
        if host_id != LOCAL_HOST && !self.state.is_host_disconnected(&host_id) {
            self.remote_mgr.send(RemoteCommand::System { host_id });
        }
        cx.notify();
    }

    pub fn open_shell_in(&mut self, host_id: String, cwd: String, cx: &mut Context<Self>) {
        if host_id == LOCAL_HOST {
            if !cwd.is_empty() {
                if let Ok(list) = self.project_store.touch(&cwd) {
                    self.state.recent_projects = list;
                }
                self.bridge.send(DaemonCommand::CreateSession { cwd });
            }
        } else if !self.state.is_host_disconnected(&host_id) {
            let target_cwd = if cwd.is_empty() {
                self.state
                    .host_view(&host_id)
                    .and_then(|h| h.remote_home.clone())
                    .unwrap_or_else(|| "/".to_owned())
            } else {
                if let Ok(list) = self.host_project_store(&host_id).touch(&cwd) {
                    self.state
                        .remote_recent_projects
                        .insert(host_id.clone(), list);
                }
                cwd
            };
            self.remote_mgr.send(RemoteCommand::CreateSession {
                host_id,
                cwd: target_cwd,
            });
        }
        cx.notify();
    }

    pub fn new_shell_on_host(&mut self, host_id: String, cx: &mut Context<Self>) {
        let cwd = if host_id == LOCAL_HOST {
            self.state.default_cwd.clone()
        } else {
            self.state
                .host_view(&host_id)
                .and_then(|h| h.remote_home.clone())
                .unwrap_or_default()
        };
        self.open_shell_in(host_id, cwd, cx);
    }

    pub fn new_shell(&mut self, cx: &mut Context<Self>) {
        let host_id = self.state.selected_host_id().to_owned();
        let cwd = if host_id == LOCAL_HOST {
            self.state.active_cwd()
        } else {
            self.state
                .selected_session()
                .map(|s| s.cwd.clone())
                .filter(|c| !c.is_empty())
                .or_else(|| {
                    self.state
                        .host_view(&host_id)
                        .and_then(|h| h.remote_home.clone())
                })
                .unwrap_or_default()
        };
        self.open_shell_in(host_id, cwd, cx);
    }

    pub fn resume_restored_session(
        &mut self,
        session_id: String,
        instance_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(sess) = self
            .state
            .sessions
            .iter()
            .find(|s| s.session_id == session_id && s.instance_id == instance_id)
        else {
            return;
        };
        let Some(crate::sidebar::model::RestoreDecision::CanResume {
            provider,
            command,
            cwd,
            ..
        }) = crate::sidebar::model::restore_decision(sess)
        else {
            return;
        };
        if command.is_empty() {
            return;
        }
        let host_id = split_id(&session_id).0.to_owned();
        let options = tarmac_proto::CreateOptions {
            command: command[0].clone(),
            args: command[1..].to_vec(),
            cwd,
            cols: 100,
            rows: 30,
            env: None,
            provider: Some(provider),
            origin: None,
        };
        self.create_with_options(host_id, options, cx);
        self.close_session(session_id, instance_id, cx);
    }

    pub fn recreate_shell_for_restored(
        &mut self,
        session_id: String,
        instance_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(sess) = self
            .state
            .sessions
            .iter()
            .find(|s| s.session_id == session_id && s.instance_id == instance_id)
        else {
            return;
        };
        let Some(decision) = crate::sidebar::model::restore_decision(sess) else {
            return;
        };
        let cwd = match decision {
            crate::sidebar::model::RestoreDecision::CanResume { cwd, .. }
            | crate::sidebar::model::RestoreDecision::ShellOnly { cwd, .. } => cwd,
            crate::sidebar::model::RestoreDecision::DirMissing { .. } => return,
        };
        let host_id = split_id(&session_id).0.to_owned();
        self.open_shell_in(host_id, cwd, cx);
        self.close_session(session_id, instance_id, cx);
    }

    fn create_with_options(
        &mut self,
        host_id: String,
        options: tarmac_proto::CreateOptions,
        cx: &mut Context<Self>,
    ) {
        if host_id == LOCAL_HOST {
            if !options.cwd.is_empty() {
                if let Ok(list) = self.project_store.touch(&options.cwd) {
                    self.state.recent_projects = list;
                }
                self.bridge.send(DaemonCommand::CreateWith { options });
            }
        } else if !self.state.is_host_disconnected(&host_id) {
            if !options.cwd.is_empty()
                && let Ok(list) = self.host_project_store(&host_id).touch(&options.cwd)
            {
                self.state
                    .remote_recent_projects
                    .insert(host_id.clone(), list);
            }
            self.remote_mgr
                .send(RemoteCommand::CreateWith { host_id, options });
        }
        cx.notify();
    }

    pub fn close_session(
        &mut self,
        session_id: String,
        instance_id: String,
        cx: &mut Context<Self>,
    ) {
        let (host_id, raw_sid) = split_id(&session_id);
        if host_id == LOCAL_HOST {
            self.bridge.send(DaemonCommand::CloseSession {
                session_id,
                instance_id,
            });
        } else {
            self.remote_mgr.send(RemoteCommand::CloseSession {
                host_id: host_id.to_owned(),
                session_id: raw_sid.to_owned(),
                instance_id,
            });
        }
        cx.notify();
    }

    pub fn click_clear_recent(&mut self, host_id: String, cx: &mut Context<Self>) {
        let now = Instant::now();
        let armed = self
            .state
            .clear_recent_armed
            .as_ref()
            .is_some_and(|(h, until)| h == &host_id && *until > now);
        if !armed {
            let until = now + CLEAR_RECENT_WINDOW;
            self.state.clear_recent_armed = Some((host_id, until));
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(CLEAR_RECENT_WINDOW).await;
                let _ = this.update(cx, |view, cx| {
                    if view
                        .state
                        .clear_recent_armed
                        .as_ref()
                        .is_some_and(|(_, exp)| *exp == until)
                    {
                        view.state.clear_recent_armed = None;
                        cx.notify();
                    }
                });
            })
            .detach();
            cx.notify();
            return;
        }
        self.state.clear_recent_armed = None;
        let keep = live_recent_dirs(&self.state.sessions, &host_id);
        match self.host_project_store(&host_id).clear(&keep) {
            Ok(list) => {
                if host_id == LOCAL_HOST {
                    self.state.recent_projects = list;
                } else {
                    self.state.remote_recent_projects.insert(host_id, list);
                }
            }
            Err(err) => self.state.last_error = Some(err),
        }
        cx.notify();
    }

    pub fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.state.right_panel_open = !self.state.right_panel_open;
        self.mark_selected_read();
        cx.notify();
    }

    pub fn set_brand_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.state.hovered_brand != hovered {
            self.state.hovered_brand = hovered;
            cx.notify();
        }
    }

    pub fn takeover_session(
        &mut self,
        session_id: String,
        instance_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self.state.panes.get_mut(&session_id) {
            pane.manual_retry();
            pane.attached = true;
        }
        if let Some(view) = self.pane_views.get(&session_id) {
            let iid = instance_id.clone();
            view.update(cx, |v, cx| v.prepare_for_attach(iid, cx));
        }
        let (host_id, raw_sid) = split_id(&session_id);
        if host_id == LOCAL_HOST {
            self.bridge.send(DaemonCommand::Attach {
                session_id,
                instance_id,
                if_free: false,
            });
        } else {
            self.remote_mgr.send(RemoteCommand::Attach {
                host_id: host_id.to_owned(),
                session_id: raw_sid.to_owned(),
                instance_id,
                if_free: false,
            });
        }
        cx.notify();
    }

    pub fn manual_retry_session(
        &mut self,
        session_id: String,
        instance_id: String,
        cx: &mut Context<Self>,
    ) {
        self.takeover_session(session_id, instance_id, cx);
    }

    pub fn confirm_exit_sessions(&mut self, cx: &mut Context<Self>) {
        self.state.exit_prompt = ExitPrompt::None;
        self.bridge.send(DaemonCommand::ConfirmExitSessions);
        cx.notify();
    }

    pub fn confirm_quit_app_only(&mut self, cx: &mut Context<Self>) {
        self.state.exit_prompt = ExitPrompt::None;
        self.bridge.send(DaemonCommand::ConfirmQuitAppOnly);
        cx.notify();
    }

    pub fn cancel_exit(&mut self, cx: &mut Context<Self>) {
        self.exit_pending = false;
        self.state.exit_prompt = ExitPrompt::None;
        self.bridge.send(DaemonCommand::CancelExit);
        cx.notify();
    }

    pub fn retry_legacy_upgrade(&mut self, cx: &mut Context<Self>) {
        self.state.connection = ConnectionState::Connecting;
        self.bridge.send(DaemonCommand::RetryConnect);
        cx.notify();
    }

    pub fn shutdown_legacy_daemon(&mut self, cx: &mut Context<Self>) {
        self.state.connection = ConnectionState::Connecting;
        self.bridge.send(DaemonCommand::ShutdownLegacy);
        cx.notify();
    }

    pub fn preview_hooks_card(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = self.state.hooks_card.provider else {
            return;
        };
        self.state.hooks_card.error = None;
        self.state.hooks_card.notice = None;
        match self.state.hook_installer.plan_install(provider) {
            Ok(plan) => self.state.hooks_card.preview = Some(plan),
            Err(err) => self.state.hooks_card.error = Some(err),
        }
        cx.notify();
    }

    pub fn apply_hooks_card(&mut self, cx: &mut Context<Self>) {
        let Some(preview) = self.state.hooks_card.preview.clone() else {
            return;
        };
        self.state.hooks_card.error = None;
        match self.state.hook_installer.apply(&preview) {
            Ok(applied) => {
                let target = applied.target.display().to_string();
                let status = self.state.hook_installer.inspect_status(applied.provider);
                self.state.hooks_card.status = Some(status);
                self.state.hooks_card.preview = None;
                self.state.hooks_card.applied = Some(applied);
                self.state.hooks_card.notice = Some(format!("已写入 {target}"));
            }
            Err(err) => self.state.hooks_card.error = Some(err),
        }
        cx.notify();
    }

    pub fn undo_hooks_card(&mut self, cx: &mut Context<Self>) {
        let Some(applied) = self.state.hooks_card.applied.clone() else {
            return;
        };
        self.state.hooks_card.error = None;
        match self.state.hook_installer.undo(&applied) {
            Ok(()) => {
                let status = self.state.hook_installer.inspect_status(applied.provider);
                self.state.hooks_card.status = Some(status);
                self.state.hooks_card.applied = None;
                self.state.hooks_card.notice =
                    Some(format!("已撤销 {} 写入", applied.provider.subject()));
            }
            Err(err) => self.state.hooks_card.error = Some(err),
        }
        cx.notify();
    }

    pub fn dismiss_hooks_card(&mut self, cx: &mut Context<Self>) {
        if let Some(provider) = self.state.hooks_card.provider {
            self.state.dismissed_cards.insert(provider.dismiss_key());
        }
        self.state.hooks_card.reset_interaction();
        self.state.hooks_card.applied = None;
        // Offer the card that follows (Antigravity's statusLine after its hooks).
        self.state.hooks_card.provider = None;
        self.sync_onboarding_cards();
        cx.notify();
    }

    pub fn preview_shell_rc_card(&mut self, cx: &mut Context<Self>) {
        self.state.shell_rc_card.refresh_plan();
        self.state.shell_rc_card.preview_open = true;
        cx.notify();
    }

    pub fn apply_shell_rc_card(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = self.state.shell_rc_card.apply_install() {
            self.state.shell_rc_card.error = Some(err);
        }
        cx.notify();
    }

    pub fn undo_shell_rc_card(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = self.state.shell_rc_card.undo() {
            self.state.shell_rc_card.error = Some(err);
        }
        cx.notify();
    }

    pub fn dismiss_shell_rc_card(&mut self, cx: &mut Context<Self>) {
        self.state.shell_rc_card.dismissed = true;
        self.state.shell_rc_card.preview_open = false;
        self.state.shell_rc_card.error = None;
        cx.notify();
    }

    pub fn reconnect_host(&mut self, host_id: String, cx: &mut Context<Self>) {
        self.remote_mgr.send(RemoteCommand::ReconnectHost(host_id));
        cx.notify();
    }

    pub fn disconnect_host(&mut self, host_id: String, cx: &mut Context<Self>) {
        self.remote_mgr.send(RemoteCommand::DisconnectHost(host_id));
        cx.notify();
    }

    pub fn open_add_host_dialog(&mut self, cx: &mut Context<Self>) {
        self.state.host_dialog = Some(HostDialogState::new_add());
        cx.notify();
    }

    pub fn open_edit_host_dialog(&mut self, host_id: String, cx: &mut Context<Self>) {
        if let Some(host) = self.state.host_view(&host_id) {
            self.state.host_dialog = Some(HostDialogState::new_edit(&host.config));
            cx.notify();
        }
    }

    pub fn set_host_dialog_field(&mut self, field: DialogField, cx: &mut Context<Self>) {
        if let Some(dlg) = &mut self.state.host_dialog {
            dlg.active_field = field;
            cx.notify();
        }
    }

    pub fn toggle_host_ssh_compression(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = &mut self.state.host_dialog
            && !dialog.checking
        {
            dialog.ssh_compression = !dialog.ssh_compression;
            dialog.check_result = None;
            dialog.error = None;
            cx.notify();
        }
    }

    pub fn close_host_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some(dlg) = &mut self.state.host_dialog {
            dlg.password.clear();
        }
        self.state.host_dialog = None;
        cx.notify();
    }

    pub fn check_host_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(dlg) = &mut self.state.host_dialog else {
            return;
        };
        match dlg.draft() {
            Ok(draft) => {
                dlg.checking = true;
                dlg.error = None;
                dlg.check_result = None;
                self.remote_mgr.send(RemoteCommand::CheckDraft { draft });
            }
            Err(err) => dlg.error = Some(err),
        }
        cx.notify();
    }

    pub fn save_host_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(dlg) = self.state.host_dialog.take() else {
            return;
        };
        let draft = match dlg.draft() {
            Ok(d) => d,
            Err(err) => {
                self.state.host_dialog = Some(dlg);
                if let Some(d) = &mut self.state.host_dialog {
                    d.error = Some(err);
                }
                cx.notify();
                return;
            }
        };
        let id = dlg.editing_id.unwrap_or_else(new_host_id);
        let cfg = draft.into_config(id);
        if let Some(existing) = self.state.hosts.iter_mut().find(|h| h.config.id == cfg.id) {
            existing.config = cfg;
        } else {
            self.state.hosts.push(HostView::from_config(cfg));
        }
        self.persist_hosts_and_sync();
        cx.notify();
    }

    pub fn enter_first_connect_step(&mut self, cx: &mut Context<Self>) {
        let Some(dlg) = &mut self.state.host_dialog else {
            return;
        };
        match dlg.draft() {
            Ok(draft) => {
                dlg.first_connect_step = true;
                dlg.active_field = DialogField::Password;
                dlg.probing = true;
                dlg.probe = None;
                dlg.error = None;
                self.remote_mgr.send(RemoteCommand::ProbeHostKey { draft });
            }
            Err(err) => dlg.error = Some(err),
        }
        cx.notify();
    }

    pub fn leave_first_connect_step(&mut self, cx: &mut Context<Self>) {
        if let Some(dlg) = &mut self.state.host_dialog {
            dlg.first_connect_step = false;
            dlg.password.clear();
            dlg.error = None;
            dlg.active_field = DialogField::Address;
            cx.notify();
        }
    }

    pub fn submit_first_connect(&mut self, cx: &mut Context<Self>) {
        let Some(dlg) = &mut self.state.host_dialog else {
            return;
        };
        let Some((probe, known_name)) = dlg.probe.clone() else {
            dlg.error = Some("尚未获取主机指纹".to_owned());
            cx.notify();
            return;
        };
        if dlg.password.is_empty() {
            dlg.error = Some("请输入一次性登录密码".to_owned());
            cx.notify();
            return;
        }
        match dlg.draft() {
            Ok(draft) => {
                let password = std::mem::take(&mut dlg.password);
                dlg.deploying = true;
                dlg.error = None;
                self.remote_mgr.send(RemoteCommand::TrustAndDeploy {
                    draft,
                    known_name,
                    key: probe.key,
                    password,
                });
            }
            Err(err) => dlg.error = Some(err),
        }
        cx.notify();
    }

    pub fn open_push_prompt(&mut self, host_id: String, cx: &mut Context<Self>) {
        let Some(host) = self.state.host_view(&host_id).cloned() else {
            return;
        };
        self.state.push_prompt = Some(PushPromptState {
            host_id: host_id.clone(),
            host_name: host.config.name,
            address: host.config.address,
            remote_version: host.remote_version,
            plan: None,
            in_progress: false,
            cancel_flag: None,
            error: None,
        });
        self.remote_mgr.send(RemoteCommand::PreparePush { host_id });
        cx.notify();
    }

    pub fn cancel_push_prompt(&mut self, cx: &mut Context<Self>) {
        if let Some(prompt) = &self.state.push_prompt
            && let Some(flag) = &prompt.cancel_flag
        {
            flag.store(true, Ordering::Relaxed);
        }
        self.state.push_prompt = None;
        cx.notify();
    }

    pub fn confirm_push_prompt(&mut self, cx: &mut Context<Self>) {
        let Some((host_id, plan)) = self
            .state
            .push_prompt
            .as_ref()
            .and_then(|p| p.plan.clone().map(|plan| (p.host_id.clone(), plan)))
        else {
            return;
        };
        let Some(draft) = self
            .state
            .host_view(&host_id)
            .map(|h| HostDraft::from_config(&h.config))
        else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(prompt) = &mut self.state.push_prompt {
            prompt.in_progress = true;
            prompt.error = None;
            prompt.cancel_flag = Some(cancel.clone());
        }
        self.remote_mgr.send(RemoteCommand::ExecutePush {
            host_id,
            draft,
            plan,
            cancel,
        });
        cx.notify();
    }

    pub fn open_remove_host_prompt(&mut self, host_id: String, cx: &mut Context<Self>) {
        let Some(host) = self.state.host_view(&host_id) else {
            return;
        };
        let online = matches!(
            host.state,
            HostState::Connected
                | HostState::VersionMismatch
                | HostState::MissingBinary
                | HostState::LegacyDaemon
        );
        self.state.remove_host_prompt = Some(RemoveHostPromptState {
            host_id,
            host_name: host.config.name.clone(),
            address: host.config.address.clone(),
            host_online: online,
            revoke_key: false,
            in_progress: false,
            error: None,
        });
        cx.notify();
    }

    pub fn toggle_remove_revoke_key(&mut self, cx: &mut Context<Self>) {
        if let Some(prompt) = &mut self.state.remove_host_prompt {
            prompt.revoke_key = !prompt.revoke_key;
            cx.notify();
        }
    }

    pub fn cancel_remove_host(&mut self, cx: &mut Context<Self>) {
        self.state.remove_host_prompt = None;
        cx.notify();
    }

    pub fn confirm_remove_host(&mut self, cx: &mut Context<Self>) {
        let Some((hid, should_revoke)) = self
            .state
            .remove_host_prompt
            .as_ref()
            .map(|p| (p.host_id.clone(), p.revoke_key && p.host_online))
        else {
            return;
        };
        if should_revoke
            && let Some(draft) = self
                .state
                .host_view(&hid)
                .map(|h| HostDraft::from_config(&h.config))
        {
            if let Some(prompt) = &mut self.state.remove_host_prompt {
                prompt.in_progress = true;
                prompt.error = None;
            }
            self.remote_mgr.send(RemoteCommand::RevokeKey { draft });
            cx.notify();
            return;
        }
        self.finish_remove_host(&hid);
        cx.notify();
    }

    fn finish_remove_host(&mut self, host_id: &str) {
        self.state.remove_host_prompt = None;
        self.state.hosts.retain(|h| h.config.id != host_id);
        self.state.remote_recent_projects.remove(host_id);
        self.state.remote_system.remove(host_id);
        self.state.remote_branches.retain(|(h, _), _| h != host_id);
        self.last_workspace_paths.remove(host_id);
        self.state.remove_sessions_for_host(host_id);
        self.pane_views.retain(|sid, _| split_id(sid).0 != host_id);
        self.persist_hosts_and_sync();
    }

    fn persist_hosts_and_sync(&mut self) {
        let configs: Vec<HostConfig> = self.state.hosts.iter().map(|h| h.config.clone()).collect();
        if let Err(err) = self.state.host_store.save(&configs) {
            self.state.last_error = Some(err);
        }
        self.remote_mgr.send(RemoteCommand::SyncHosts(configs));
    }

    fn apply_update(&mut self, update: DaemonUpdate, window: &mut Window, cx: &mut Context<Self>) {
        match update {
            DaemonUpdate::Connecting => {
                self.state.connection = ConnectionState::Connecting;
                self.state.last_error = None;
            }
            DaemonUpdate::Connected => {
                self.state.connection = ConnectionState::Connected;
                self.state.last_error = None;
                self.last_workspace_paths.remove(LOCAL_HOST);
                self.state.files.host_connected(LOCAL_HOST);
                self.flush_files();
            }
            DaemonUpdate::UsageCapability(supported) => {
                self.state.local_usage_supported = supported;
                if self.dashboard_open {
                    self.refresh_usage_dashboard(cx);
                }
            }
            DaemonUpdate::Reconnecting(msg) => {
                self.state.connection = ConnectionState::Reconnecting(msg);
                self.state.files.host_disconnected(LOCAL_HOST);
                if self.dashboard_open {
                    self.refresh_usage_dashboard(cx);
                }
                self.state.prev_system = None;
                self.notify.reset_host(LOCAL_HOST);
                for (sid, pane) in &mut self.state.panes {
                    if split_id(sid).0 == LOCAL_HOST {
                        pane.record_drop();
                    }
                }
                for (sid, view) in &self.pane_views {
                    if split_id(sid).0 == LOCAL_HOST {
                        view.update(cx, |v, cx| v.mark_disconnected(cx));
                    }
                }
            }
            DaemonUpdate::LegacyDaemon(msg) => {
                self.state.connection = ConnectionState::LegacyDaemon(msg);
            }
            DaemonUpdate::SessionList(list) => {
                self.state.set_sessions_for_host(LOCAL_HOST, list);
                self.notify_for_host_list(LOCAL_HOST, window);
                self.after_sessions_changed(LOCAL_HOST, window, cx);
            }
            DaemonUpdate::SessionCreated(session) => {
                self.apply_session_info(*session, true, window, cx);
            }
            DaemonUpdate::ServerEvent(ev) => {
                self.apply_server_event(LOCAL_HOST, ev, window, cx);
            }
            DaemonUpdate::WorkspaceFacts(facts) => {
                for item in facts {
                    if !item.branch.is_empty() {
                        self.state.branches.insert(item.path, item.branch);
                    } else {
                        self.state.branches.remove(&item.path);
                    }
                }
            }
            DaemonUpdate::SystemSample(sample) => {
                self.state.prev_system = self.state.curr_system.take();
                self.state.curr_system = Some(sample);
            }
            DaemonUpdate::AttachBusy {
                session_id,
                instance_id,
            } => {
                if let Some(pane) = self.state.panes.get_mut(&session_id)
                    && pane.instance_id == instance_id
                {
                    pane.record_yielded();
                }
            }
            DaemonUpdate::AttachFailed {
                session_id,
                instance_id,
                error,
            } => {
                if let Some(pane) = self.state.panes.get_mut(&session_id)
                    && pane.instance_id == instance_id
                {
                    pane.record_fault(error);
                }
            }
            DaemonUpdate::RequestError(err) => {
                self.state.last_error = Some(err);
            }
            DaemonUpdate::FileResult { ticket, result } => {
                self.state.files.on_result(ticket, result);
                self.flush_files();
                self.continue_exit_after_saves(cx);
            }
            DaemonUpdate::UsageResult { ticket, result } => {
                self.dashboard.on_usage_result(
                    LOCAL_HOST.to_owned(),
                    ticket,
                    result.map_err(|error| error.to_string()),
                );
            }
            DaemonUpdate::PromptExitSessions => {
                self.state.exit_prompt = ExitPrompt::ConfirmSessions;
            }
            DaemonUpdate::PromptExitUnavailable(reason) => {
                self.state.exit_prompt = ExitPrompt::DaemonUnavailable(reason);
            }
            DaemonUpdate::ExitCancelled => {
                self.exit_pending = false;
                self.state.exit_prompt = ExitPrompt::None;
            }
            DaemonUpdate::QuitApp => {
                files::local::clean_previews(
                    &std::env::temp_dir(),
                    std::process::id(),
                    files::local::STALE_PREVIEW_AGE,
                );
                self.allow_quit = true;
                self.state.connection = ConnectionState::ShuttingDown;
                self.remote_mgr.send(RemoteCommand::Shutdown);
                window.remove_window();
            }
        }
        cx.notify();
    }

    fn apply_remote_update(
        &mut self,
        update: RemoteUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match update {
            RemoteUpdate::HostChanged(view) => {
                let hid = view.config.id.clone();
                let was_connected = self
                    .state
                    .hosts
                    .iter()
                    .any(|h| h.config.id == hid && h.state == HostState::Connected);
                let old_usage_version = self
                    .state
                    .host_view(&hid)
                    .and_then(|host| host.usage_stats_version);
                let now_connected = view.state == HostState::Connected;
                let refresh_usage = self.dashboard_open
                    && (was_connected != now_connected
                        || old_usage_version != view.usage_stats_version);
                if now_connected && !was_connected {
                    self.state.files.host_connected(&hid);
                } else if !now_connected && was_connected {
                    self.state.files.host_disconnected(&hid);
                }
                self.flush_files();
                if view.state != HostState::Connected {
                    self.last_workspace_paths.remove(&hid);
                    self.notify.reset_host(&hid);
                    if let Some((prev, _)) = self.state.remote_system.get_mut(&hid) {
                        *prev = None;
                    }
                    for (sid, pane) in &mut self.state.panes {
                        if split_id(sid).0 == hid.as_str() {
                            pane.record_drop();
                        }
                    }
                    for (sid, pane_view) in &self.pane_views {
                        if split_id(sid).0 == hid.as_str() {
                            pane_view.update(cx, |v, cx| v.mark_disconnected(cx));
                        }
                    }
                }
                if let Some(slot) = self.state.hosts.iter_mut().find(|h| h.config.id == hid) {
                    *slot = view;
                } else {
                    self.state.hosts.push(view);
                }
                if refresh_usage {
                    self.refresh_usage_dashboard(cx);
                }
            }
            RemoteUpdate::HostRemoved(hid) => {
                self.state.hosts.retain(|h| h.config.id != hid);
                if self.dashboard_open {
                    self.refresh_usage_dashboard(cx);
                }
            }
            RemoteUpdate::SessionList { host_id, sessions } => {
                self.state.set_sessions_for_host(&host_id, sessions);
                self.notify_for_host_list(&host_id, window);
                self.after_sessions_changed(&host_id, window, cx);
            }
            RemoteUpdate::SessionCreated(session) => {
                self.apply_session_info(*session, true, window, cx);
            }
            RemoteUpdate::ServerEvent { host_id, event } => {
                self.apply_server_event(&host_id, event, window, cx);
            }
            RemoteUpdate::WorkspaceFacts { host_id, facts } => {
                for item in facts {
                    if !item.branch.is_empty() {
                        self.state
                            .remote_branches
                            .insert((host_id.clone(), item.path), item.branch);
                    } else {
                        self.state
                            .remote_branches
                            .remove(&(host_id.clone(), item.path));
                    }
                }
            }
            RemoteUpdate::SystemSample { host_id, sample } => {
                let slot = self.state.remote_system.entry(host_id).or_default();
                slot.0 = slot.1.take();
                slot.1 = Some(sample);
            }
            RemoteUpdate::AttachBusy {
                session_id,
                instance_id,
                ..
            } => {
                if let Some(pane) = self.state.panes.get_mut(&session_id)
                    && pane.instance_id == instance_id
                {
                    pane.record_yielded();
                }
            }
            RemoteUpdate::AttachFailed {
                session_id,
                instance_id,
                error,
                ..
            } => {
                if let Some(pane) = self.state.panes.get_mut(&session_id)
                    && pane.instance_id == instance_id
                {
                    pane.record_fault(error);
                }
            }
            RemoteUpdate::FileResult { ticket, result } => {
                self.state.files.on_result(ticket, result);
                self.flush_files();
                self.continue_exit_after_saves(cx);
            }
            RemoteUpdate::UploadCompleted {
                session_id,
                instance_id,
                result,
                ..
            } => {
                if let Some(view) = self.pane_views.get(&session_id)
                    && view.read(cx).instance_id == instance_id
                {
                    view.update(cx, |v, cx| v.finish_remote_upload(result, cx));
                }
            }
            RemoteUpdate::CheckFinished(res) => {
                if let Some(dlg) = &mut self.state.host_dialog {
                    dlg.checking = false;
                    dlg.check_result = Some(res);
                }
            }
            RemoteUpdate::ProbeFinished(res) => {
                if let Some(dlg) = &mut self.state.host_dialog {
                    dlg.probing = false;
                    match res {
                        Ok(pair) => dlg.probe = Some(pair),
                        Err(err) => dlg.error = Some(err),
                    }
                }
            }
            RemoteUpdate::DeployFinished(res) => {
                if let Some(dlg) = &mut self.state.host_dialog {
                    dlg.deploying = false;
                    match res {
                        Ok(()) => {
                            dlg.first_connect_step = false;
                            dlg.active_field = DialogField::Address;
                            if let Ok(draft) = dlg.draft() {
                                dlg.checking = true;
                                self.remote_mgr.send(RemoteCommand::CheckDraft { draft });
                            }
                        }
                        Err(err) => dlg.error = Some(err),
                    }
                }
            }
            RemoteUpdate::PushPrepared { host_id, result } => {
                if let Some(prompt) = &mut self.state.push_prompt
                    && prompt.host_id == host_id
                {
                    match result {
                        Ok(plan) => prompt.plan = Some(plan),
                        Err(err) => prompt.error = Some(err),
                    }
                }
            }
            RemoteUpdate::PushFinished { host_id, result } => match result {
                Ok(()) => {
                    self.state.push_prompt = None;
                    let mut config_changed = false;
                    if let Some(host) = self.state.hosts.iter_mut().find(|h| h.config.id == host_id)
                        && host
                            .config
                            .command
                            .as_deref()
                            .is_some_and(is_legacy_electron_command)
                    {
                        host.config.command = None;
                        config_changed = true;
                    }
                    if config_changed {
                        self.persist_hosts_and_sync();
                    } else {
                        self.remote_mgr.send(RemoteCommand::ReconnectHost(host_id));
                    }
                }
                Err(err) => {
                    if let Some(prompt) = &mut self.state.push_prompt
                        && prompt.host_id == host_id
                    {
                        prompt.in_progress = false;
                        prompt.cancel_flag = None;
                        prompt.error = Some(err);
                    }
                }
            },
            RemoteUpdate::RevokeFinished(res) => {
                if let Some(mut prompt) = self.state.remove_host_prompt.take() {
                    let hid = prompt.host_id.clone();
                    if let Err(err) = res {
                        prompt.in_progress = false;
                        prompt.error = Some(err);
                        self.state.remove_host_prompt = Some(prompt);
                    } else {
                        self.finish_remove_host(&hid);
                    }
                }
            }
            RemoteUpdate::RequestError(err) => {
                self.state.last_error = Some(err);
            }
            RemoteUpdate::UsageResult {
                host_id,
                ticket,
                result,
            } => {
                self.dashboard.on_usage_result(
                    host_id,
                    ticket,
                    result.map_err(|error| error.to_string()),
                );
            }
        }
        cx.notify();
    }

    fn apply_session_info(
        &mut self,
        session: SessionInfo,
        created_here: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.upsert_session(session.clone());
        if created_here {
            self.select_session(session.session_id.clone(), cx);
        }
        self.notify_for_session(&session, window);
        self.after_sessions_changed(split_id(&session.session_id).0, window, cx);
    }

    fn apply_server_event(
        &mut self,
        host_id: &str,
        ev: ServerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            ServerEvent::Info { session } => {
                self.apply_session_info(*session, false, window, cx);
            }
            ServerEvent::Resync {
                session_id, reason, ..
            } => {
                if let Some(view) = self.pane_views.get(&session_id)
                    && let Some(sess) = self
                        .state
                        .sessions
                        .iter()
                        .find(|s| s.session_id == session_id)
                {
                    let iid = sess.instance_id.clone();
                    view.update(cx, |v, cx| v.prepare_for_attach(iid, cx));
                }
                if let Some(pane) = self.state.panes.get_mut(&session_id) {
                    if reason.contains("another connection") {
                        pane.record_yielded();
                    } else {
                        pane.record_fault(reason);
                        if !pane.blocked {
                            let iid = pane.instance_id.clone();
                            pane.attached = true;
                            self.send_attach(&session_id, &iid, true);
                        }
                    }
                }
            }
            ServerEvent::Snapshot {
                session_id,
                instance_id,
                seq,
                format,
                data,
                ..
            } => {
                let matches_instance = self
                    .state
                    .panes
                    .get(&session_id)
                    .is_some_and(|p| p.instance_id == instance_id);
                if matches_instance {
                    if let Some(view) = self.pane_views.get(&session_id) {
                        let res = view
                            .update(cx, |v, cx| v.apply_snapshot(seq, format, &data, window, cx));
                        if let Some(pane) = self.state.panes.get_mut(&session_id) {
                            match res {
                                Ok(()) => pane.mark_ready(),
                                Err(err) => pane.record_fault(err),
                            }
                        }
                    } else if let Some(pane) = self.state.panes.get_mut(&session_id) {
                        pane.mark_ready();
                    }
                }
            }
            ServerEvent::Output {
                session_id,
                instance_id,
                first,
                chunks,
                ..
            } => {
                let matches_instance = self
                    .state
                    .panes
                    .get(&session_id)
                    .is_some_and(|p| p.instance_id == instance_id);
                if matches_instance && let Some(view) = self.pane_views.get(&session_id) {
                    let res = view.update(cx, |v, cx| v.apply_output(first, &chunks, window, cx));
                    if let Err(err) = res
                        && let Some(pane) = self.state.panes.get_mut(&session_id)
                    {
                        pane.record_fault(err);
                        if !pane.blocked {
                            let iid = pane.instance_id.clone();
                            pane.attached = true;
                            self.send_attach(&session_id, &iid, true);
                        }
                    }
                }
            }
            ServerEvent::Resize {
                session_id,
                instance_id,
                seq,
                cols,
                rows,
            } => {
                let matches_instance = self
                    .state
                    .panes
                    .get(&session_id)
                    .is_some_and(|p| p.instance_id == instance_id);
                if matches_instance && let Some(view) = self.pane_views.get(&session_id) {
                    let _ = view.update(cx, |v, cx| v.apply_resize(seq, cols, rows, cx));
                }
            }
            ServerEvent::FsChanged { root, paths, git } => {
                self.state.files.on_changed(host_id, &root, &paths, git);
                self.flush_files();
            }
            ServerEvent::FsSearchHits { search_id, hits } => {
                self.state.files.on_search_hits(host_id, &search_id, hits);
            }
            ServerEvent::FsSearchDone {
                search_id,
                total,
                truncated,
                error,
            } => {
                self.state
                    .files
                    .on_search_done(host_id, &search_id, total, truncated, error);
            }
        }
    }

    fn send_attach(&self, full_session_id: &str, instance_id: &str, if_free: bool) {
        let (host_id, raw_sid) = split_id(full_session_id);
        if host_id == LOCAL_HOST {
            self.bridge.send(DaemonCommand::Attach {
                session_id: full_session_id.to_owned(),
                instance_id: instance_id.to_owned(),
                if_free,
            });
        } else {
            self.remote_mgr.send(RemoteCommand::Attach {
                host_id: host_id.to_owned(),
                session_id: raw_sid.to_owned(),
                instance_id: instance_id.to_owned(),
                if_free,
            });
        }
    }

    fn after_sessions_changed(
        &mut self,
        host_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_recent_projects(host_id);
        self.sync_workspace_branches(host_id);
        self.reconcile_panes(window, cx);
        self.sync_onboarding_cards();
        self.mark_selected_read();
    }

    fn sync_recent_projects(&mut self, host_id: &str) {
        let dirs = live_recent_dirs(&self.state.sessions, host_id);
        if dirs.is_empty() {
            return;
        }
        let store = self.host_project_store(host_id);
        for dir in dirs {
            let already_tracked = if host_id == LOCAL_HOST {
                self.state.recent_projects.iter().any(|d| d == &dir)
            } else {
                self.state
                    .remote_recent_projects
                    .get(host_id)
                    .is_some_and(|list| list.iter().any(|d| d == &dir))
            };
            if already_tracked {
                continue;
            }
            if let Ok(list) = store.touch(&dir) {
                if host_id == LOCAL_HOST {
                    self.state.recent_projects = list;
                } else {
                    self.state
                        .remote_recent_projects
                        .insert(host_id.to_owned(), list);
                }
            }
        }
    }

    fn sync_workspace_branches(&mut self, host_id: &str) {
        if host_id == LOCAL_HOST {
            if !matches!(self.state.connection, ConnectionState::Connected) {
                return;
            }
        } else if self.state.is_host_disconnected(host_id) {
            return;
        }
        let mut set = BTreeSet::new();
        for s in &self.state.sessions {
            if split_id(&s.session_id).0 != host_id {
                continue;
            }
            let trimmed = s.cwd.trim();
            if !trimmed.is_empty() {
                set.insert(trimmed.to_owned());
            }
        }
        let recent = if host_id == LOCAL_HOST {
            self.state.recent_projects.as_slice()
        } else {
            self.state
                .remote_recent_projects
                .get(host_id)
                .map(Vec::as_slice)
                .unwrap_or(&[])
        };
        for dir in recent {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                set.insert(trimmed.to_owned());
            }
        }
        let paths: Vec<String> = set.into_iter().collect();
        if !paths.is_empty() && self.last_workspace_paths.get(host_id) != Some(&paths) {
            self.last_workspace_paths
                .insert(host_id.to_owned(), paths.clone());
            if host_id == LOCAL_HOST {
                self.bridge.send(DaemonCommand::Workspace { paths });
            } else {
                self.remote_mgr.send(RemoteCommand::Workspace {
                    host_id: host_id.to_owned(),
                    paths,
                });
            }
        }
    }

    fn reconcile_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let live_instances: HashMap<String, String> = self
            .state
            .sessions
            .iter()
            .filter(|s| s.alive)
            .map(|s| (s.session_id.clone(), s.instance_id.clone()))
            .collect();

        self.pane_views.retain(|sid, entity| {
            let Some(iid) = live_instances.get(sid) else {
                return false;
            };
            entity.read(cx).instance_id == *iid
        });

        let selected_id = self.state.selected_session_id.clone();
        let sessions: Vec<SessionInfo> = self.state.sessions.clone();
        for sess in &sessions {
            if !sess.alive {
                continue;
            }
            let host_id = split_id(&sess.session_id).0;
            if self.state.is_host_disconnected(host_id) {
                continue;
            }
            let is_selected = selected_id.as_deref() == Some(sess.session_id.as_str());
            let already_mounted = self.pane_views.contains_key(&sess.session_id);
            if !is_selected && !already_mounted {
                continue;
            }
            if !already_mounted {
                let sid = sess.session_id.clone();
                let iid = sess.instance_id.clone();
                let cols = sess.cols;
                let rows = sess.rows;
                let bridge = self.bridge.clone();
                let remote_mgr = (host_id != LOCAL_HOST).then(|| self.remote_mgr.clone());
                let entity = cx.new(|cx| {
                    TerminalPaneView::new(
                        sid.clone(),
                        iid,
                        cols,
                        rows,
                        bridge,
                        remote_mgr,
                        window,
                        cx,
                    )
                });
                let app = cx.entity().downgrade();
                entity.update(cx, |pane, _| pane.set_app(app));
                self.pane_views.insert(sid.clone(), entity.clone());
                // Terminal paths are checked against the project's file list (spec 15.5).
                self.want_terminal_index(&sid, false);
                if is_selected {
                    let handle = entity.read(cx).focus_handle(cx);
                    window.focus(&handle, cx);
                }
            }
            let should_attach = self
                .state
                .panes
                .get_mut(&sess.session_id)
                .is_some_and(|pane| {
                    if !pane.attached && !pane.yielded && !pane.blocked {
                        pane.attached = true;
                        true
                    } else {
                        false
                    }
                });
            if should_attach {
                let sid = sess.session_id.clone();
                let iid = sess.instance_id.clone();
                if let Some(view) = self.pane_views.get(&sid) {
                    let iid_clone = iid.clone();
                    view.update(cx, |v, cx| v.prepare_for_attach(iid_clone, cx));
                }
                self.send_attach(&sid, &iid, true);
            }
        }
    }

    fn sync_onboarding_cards(&mut self) {
        let local_sessions: Vec<SessionInfo> = self
            .state
            .sessions
            .iter()
            .filter(|s| split_id(&s.session_id).0 == LOCAL_HOST)
            .cloned()
            .collect();
        self.state.shell_rc_card.observe_sessions(&local_sessions);

        if self.state.hooks_card.preview.is_some() || self.state.hooks_card.applied.is_some() {
            return;
        }
        let target_provider = self
            .state
            .selected_session()
            .and_then(hook_provider_for_session);
        if target_provider.is_some()
            && self.state.hooks_card.provider.map(HookProvider::base) == target_provider
        {
            return;
        }
        let card = target_provider.and_then(|hp| {
            let dismissed = &self.state.dismissed_cards;
            self.state
                .hook_installer
                .card_for(hp, |card| dismissed.contains(&card.dismiss_key()))
        });
        match card {
            Some((provider, status)) => {
                self.state.hooks_card.provider = Some(provider);
                self.state.hooks_card.status = Some(status);
                self.state.hooks_card.reset_interaction();
            }
            None => {
                self.state.hooks_card.provider = None;
                self.state.hooks_card.status = None;
            }
        }
    }

    fn mark_selected_read(&mut self) {
        if !self.state.right_panel_open {
            return;
        }
        let Some(sess) = self.state.selected_session() else {
            return;
        };
        if sess.history.unread == 0 {
            return;
        }
        let Some(last_seq) = sess.history.records.last().map(|r| r.seq) else {
            return;
        };
        if last_seq <= sess.history.read_seq {
            return;
        }
        let key = (sess.session_id.clone(), sess.instance_id.clone(), last_seq);
        if self.last_read_sent.as_ref() == Some(&key) {
            return;
        }
        self.last_read_sent = Some(key.clone());
        let (host_id, raw_sid) = split_id(&key.0);
        if host_id == LOCAL_HOST {
            self.bridge.send(DaemonCommand::Read {
                session_id: key.0,
                instance_id: key.1,
                seq: key.2,
            });
        } else {
            self.remote_mgr.send(RemoteCommand::Read {
                host_id: host_id.to_owned(),
                session_id: raw_sid.to_owned(),
                instance_id: key.1,
                seq: key.2,
            });
        }
    }

    fn on_root_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dashboard_open && event.keystroke.key == "escape" {
            self.toggle_usage_dashboard(window, cx);
            cx.stop_propagation();
            return;
        }
        if event.keystroke.key == "escape"
            && self.state.host_dialog.is_none()
            && self.state.files.showing.is_some()
        {
            // Esc closes the innermost layer: dialog, go-to-line, menus, then the browser.
            let closed_palette =
                self.files_ui.palette.take().is_some() || self.files_ui.tree_edit.take().is_some();
            self.files_ui.refocus_root |= closed_palette;
            let closed_layer = closed_palette
                || self.files_ui.go_to.take().is_some()
                || self.files_ui.tab_menu.take().is_some();
            if self.files_ui.dialog.is_some() {
                self.dialog_choice("cancel", cx);
            } else if !closed_layer {
                if !self.focus.is_focused(window) {
                    // Inside the editor Esc closes its search or selection instead.
                    return;
                }
                self.show_terminal(cx);
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if let Some(dlg) = &mut self.state.host_dialog {
            match dlg.handle_key_down(event) {
                DialogKeyOutcome::Ignored => {}
                DialogKeyOutcome::Handled => {
                    cx.stop_propagation();
                    cx.notify();
                }
                DialogKeyOutcome::Paste => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        dlg.paste_text(&text);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
                DialogKeyOutcome::Close => {
                    self.close_host_dialog(cx);
                    cx.stop_propagation();
                }
            }
        }
    }
}

/// Project file browser (docs/app-rust-spec.md section 15).
impl TarmacAppView {
    /// Sends queued file requests and saves the browsers when something worth keeping changed.
    fn flush_files(&mut self) {
        for out in self.state.files.drain_outbox() {
            if out.host == LOCAL_HOST {
                self.bridge.send(DaemonCommand::File {
                    ticket: out.ticket,
                    request: out.request,
                });
            } else {
                self.remote_mgr.send(RemoteCommand::File {
                    host_id: out.host,
                    ticket: out.ticket,
                    request: out.request,
                });
            }
        }
        if self.state.files.dirty {
            self.state.save_files_state();
        }
        if let Some(notice) = std::mem::take(&mut self.state.files.notices).pop() {
            self.toast(notice);
        }
        if let Some(inserted) = std::mem::take(&mut self.state.files.inserted).pop() {
            self.files_ui.insert_notice = Some(inserted);
        }
    }

    /// The project of a session: its host and the directory the sidebar groups it under.
    fn project_of(session: &SessionInfo) -> ProjectKey {
        ProjectKey::new(split_id(&session.session_id).0, live_dir(session))
    }

    /// Remembers the selected session as the one "back to terminal" returns to.
    fn remember_project_session(&mut self) {
        let Some(session) = self.state.selected_session() else {
            return;
        };
        let key = Self::project_of(session);
        let id = session.session_id.clone();
        if self.state.files.last_session.get(&key) != Some(&id) {
            self.state.files.last_session.insert(key, id);
            self.state.files.dirty = true;
        }
    }

    pub fn open_project_files(
        &mut self,
        host_id: String,
        root: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = ProjectKey::new(host_id, root);
        let session = self
            .state
            .selected_session()
            .filter(|s| Self::project_of(s) == key)
            .map(|s| s.session_id.clone());
        self.state.project_menu = None;
        self.state.files.open_project(key, session);
        self.flush_files();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub fn close_project_files(&mut self, host_id: String, root: String, cx: &mut Context<Self>) {
        self.state.project_menu = None;
        let key = ProjectKey::new(host_id, root);
        if !self.request_close_project_files(key.clone(), cx) {
            return;
        }
        let showing = self.state.files.showing.as_ref() == Some(&key);
        self.state.files.close_project(&key);
        if showing {
            self.return_to_project_session(&key);
        }
        self.flush_files();
        cx.notify();
    }

    /// Selects the project's last used session, or its newest one.
    fn return_to_project_session(&mut self, key: &ProjectKey) {
        let remembered = self
            .state
            .files
            .last_session
            .get(key)
            .filter(|id| self.state.sessions.iter().any(|s| &s.session_id == *id))
            .cloned();
        let target = remembered.or_else(|| {
            self.state
                .sessions
                .iter()
                .rev()
                .find(|s| Self::project_of(s) == *key)
                .map(|s| s.session_id.clone())
        });
        if let Some(id) = target {
            self.state.select_session(Some(id.clone()));
            self.pending_focus = Some(id);
        } else if let Some(id) = self.state.selected_session_id.clone() {
            self.pending_focus = Some(id);
        }
    }

    pub fn show_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.state.files.showing.clone() {
            self.return_to_project_session(&key);
        }
        self.state.files.hide();
        self.flush_files();
        cx.notify();
    }

    pub fn toggle_usage_dashboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dashboard_open {
            self.dashboard_open = false;
            self.skip_file_refocus_once = self.state.files.showing.is_some();
            if let Some(focus) = self.dashboard_previous_focus.take() {
                window.focus(&focus, cx);
            } else if let Some(session) = self.state.selected_session()
                && let Some(pane) = self.pane_views.get(&session.session_id)
            {
                window.focus(&pane.read(cx).focus_handle(cx), cx);
            }
        } else {
            self.dashboard_previous_focus = window.focused(cx);
            self.dashboard_open = true;
            window.focus(&self.focus, cx);
            self.refresh_usage_dashboard(cx);
        }
        cx.notify();
    }

    fn dashboard_targets(&self) -> Vec<(String, HostAvailability)> {
        let local = match &self.state.connection {
            ConnectionState::Connected if self.state.local_usage_supported => {
                HostAvailability::Ready
            }
            ConnectionState::Connected | ConnectionState::LegacyDaemon(_) => {
                HostAvailability::Unsupported
            }
            ConnectionState::Connecting | ConnectionState::Reconnecting(_) => {
                HostAvailability::Connecting
            }
            ConnectionState::ShuttingDown => HostAvailability::Offline,
        };
        let mut targets = vec![(LOCAL_HOST.to_owned(), local)];
        for host in &self.state.hosts {
            let availability = match &host.state {
                HostState::Connected
                    if host.usage_stats_version == Some(tarmac_proto::USAGE_STATS_VERSION) =>
                {
                    HostAvailability::Ready
                }
                HostState::Connected
                | HostState::LegacyDaemon
                | HostState::VersionMismatch
                | HostState::MissingBinary => HostAvailability::Unsupported,
                HostState::Connecting | HostState::Waiting => HostAvailability::Connecting,
                HostState::Stopped => HostAvailability::Offline,
            };
            targets.push((host.config.id.clone(), availability));
        }
        targets
    }

    fn send_usage_query(&self, query: UsageQuery) {
        if query.host_id == LOCAL_HOST {
            self.bridge.send(DaemonCommand::UsageRequest {
                ticket: query.ticket,
                request: query.request,
            });
        } else {
            self.remote_mgr.send(RemoteCommand::UsageRequest {
                host_id: query.host_id,
                ticket: query.ticket,
                request: query.request,
            });
        }
    }

    fn refresh_usage_dashboard(&mut self, cx: &mut Context<Self>) {
        self.dashboard.refresh_today(jiff::Timestamp::now());
        let targets = self.dashboard_targets();
        let mut queries = self.dashboard.request_summary(&targets);
        if self.dashboard.open_filter == Some(FilterMenu::Project) {
            queries.extend(self.dashboard.request_projects(&targets));
        }
        for query in queries {
            self.send_usage_query(query);
        }
        cx.notify();
    }

    pub fn dashboard_refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_usage_dashboard(cx);
    }

    pub fn dashboard_set_view(
        &mut self,
        view: DashboardView,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dashboard.view = view;
        self.dashboard.open_filter = None;
        self.refresh_usage_dashboard(cx);
    }

    pub fn dashboard_select_date(
        &mut self,
        date: jiff::civil::Date,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dashboard.select_date(date);
        self.dashboard.view = DashboardView::Day;
        self.dashboard.open_filter = None;
        self.refresh_usage_dashboard(cx);
    }

    pub fn dashboard_shift_period(
        &mut self,
        direction: i64,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dashboard.refresh_today(jiff::Timestamp::now());
        self.dashboard.shift_period(direction);
        self.refresh_usage_dashboard(cx);
    }

    pub fn dashboard_toggle_filter(&mut self, menu: FilterMenu, cx: &mut Context<Self>) {
        self.dashboard.open_filter = (self.dashboard.open_filter != Some(menu)).then_some(menu);
        if self.dashboard.open_filter == Some(FilterMenu::Project) {
            let targets = self.dashboard_targets();
            for query in self.dashboard.request_projects(&targets) {
                self.send_usage_query(query);
            }
        }
        cx.notify();
    }

    pub fn dashboard_load_more_projects(&mut self, host_id: &str, cx: &mut Context<Self>) {
        if let Some(query) = self.dashboard.load_project_page(host_id) {
            self.send_usage_query(query);
            cx.notify();
        }
    }

    pub fn dashboard_set_host(
        &mut self,
        filter: HostFilter,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dashboard.host_filter = filter;
        let project_host = match &self.dashboard.project_filter {
            ProjectFilter::Project { host_id, .. } | ProjectFilter::UnknownHost(host_id) => {
                Some(host_id.as_str())
            }
            ProjectFilter::All | ProjectFilter::Unknown => None,
        };
        if let Some(host_id) = project_host {
            let same_host = match &self.dashboard.host_filter {
                HostFilter::All => true,
                HostFilter::Local => host_id == LOCAL_HOST,
                HostFilter::Remote(selected) => host_id == selected,
            };
            if !same_host {
                self.dashboard.project_filter = ProjectFilter::All;
            }
        }
        self.dashboard.open_filter = None;
        self.refresh_usage_dashboard(cx);
    }

    pub fn dashboard_set_project(
        &mut self,
        filter: ProjectFilter,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project_host = match &filter {
            ProjectFilter::Project { host_id, .. } | ProjectFilter::UnknownHost(host_id) => {
                Some(host_id)
            }
            ProjectFilter::All | ProjectFilter::Unknown => None,
        };
        if let Some(host_id) = project_host {
            self.dashboard.host_filter = if host_id == LOCAL_HOST {
                HostFilter::Local
            } else {
                HostFilter::Remote(host_id.clone())
            };
        }
        self.dashboard.project_filter = filter;
        self.dashboard.open_filter = None;
        self.refresh_usage_dashboard(cx);
    }

    pub fn dashboard_set_provider(
        &mut self,
        provider: Option<tarmac_proto::Provider>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dashboard.provider_filter = provider;
        self.dashboard.open_filter = None;
        self.refresh_usage_dashboard(cx);
    }

    pub fn dashboard_load_more(&mut self, host_id: &str, cx: &mut Context<Self>) {
        if let Some(query) = self.dashboard.load_more_day(host_id) {
            self.send_usage_query(query);
            cx.notify();
        }
    }

    pub fn toggle_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.files.showing.is_some() {
            self.show_terminal(cx);
            return;
        }
        let Some(key) = self.state.selected_session().map(Self::project_of) else {
            self.state.toast_notice = Some((
                "先在左栏选择一个会话".to_owned(),
                Instant::now() + Duration::from_secs(3),
            ));
            cx.notify();
            return;
        };
        self.open_project_files(key.host, key.root, window, cx);
    }

    pub fn files_toggle_dir(&mut self, path: &str, cx: &mut Context<Self>) {
        self.state.files.toggle_dir(path);
        self.flush_files();
        cx.notify();
    }

    pub fn files_open_file(&mut self, path: &str, cx: &mut Context<Self>) {
        self.state.files.open_file(path);
        self.flush_files();
        cx.notify();
    }

    pub fn files_activate_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.state.files.activate_tab(index);
        self.flush_files();
        cx.notify();
    }

    pub fn files_close_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.state.files.close_tab(index);
        self.flush_files();
        cx.notify();
    }

    pub fn files_toggle_tree(&mut self, cx: &mut Context<Self>) {
        self.state.files.toggle_tree();
        self.flush_files();
        cx.notify();
    }

    pub fn files_collapse_all(&mut self, cx: &mut Context<Self>) {
        self.state.files.collapse_all();
        self.flush_files();
        cx.notify();
    }

    pub fn open_project_menu(
        &mut self,
        kind: ProjectMenuKind,
        host_id: String,
        root: String,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.state.project_menu = Some(ProjectMenu {
            kind,
            host: host_id,
            root,
            x: f32::from(position.x),
            y: f32::from(position.y),
        });
        cx.notify();
    }

    fn render_project_menu(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let menu = self.state.project_menu.clone()?;
        let item = |id: &'static str, label: &'static str, enabled: bool| {
            div()
                .id(id)
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(5.0))
                .text_size(px(12.5))
                .text_color(theme::color(if enabled {
                    theme::TEXT
                } else {
                    theme::FAINT
                }))
                .when(enabled, |el| {
                    el.cursor_pointer().hover(|s| s.bg(theme::accent_tint()))
                })
                .child(label)
        };
        let list = div()
            .id("project-menu")
            .min_w(px(180.0))
            .p(px(5.0))
            .rounded(px(8.0))
            .bg(theme::color(theme::RAISE))
            .border_1()
            .border_color(theme::color(theme::LINE))
            .shadow_lg()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let list = match menu.kind {
            ProjectMenuKind::Files => {
                let key = ProjectKey::new(menu.host.clone(), menu.root.clone());
                let open = self.state.files.is_open(&key);
                let (h1, r1) = (menu.host.clone(), menu.root.clone());
                let (h2, r2) = (menu.host, menu.root.clone());
                let root_text = menu.root;
                list.child(item("pm-open", "浏览文件", true).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.open_project_files(h1.clone(), r1.clone(), window, cx);
                    },
                )))
                .child(item("pm-close", "关闭文件浏览", open).when(open, |el| {
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        this.close_project_files(h2.clone(), r2.clone(), cx);
                    }))
                }))
                .child(div().h(px(1.0)).my(px(4.0)).bg(theme::color(theme::LINE)))
                .child(item("pm-copy", "复制项目路径", true).on_click(cx.listener(
                    move |this, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(root_text.clone()));
                        this.state.project_menu = None;
                        cx.notify();
                    },
                )))
            }
            ProjectMenuKind::History => {
                let enabled = !self.state.is_host_disconnected(&menu.host);
                list.child(
                    item("pm-new-shell", "新建 Shell", enabled).when(enabled, |el| {
                        el.on_click(cx.listener(move |this, _, _, cx| {
                            this.state.project_menu = None;
                            this.open_shell_in(menu.host.clone(), menu.root.clone(), cx);
                        }))
                    }),
                )
            }
        };
        Some(
            gpui::deferred(
                div()
                    .id("project-menu-backdrop")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .occlude()
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.state.project_menu = None;
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        cx.listener(|this, _, _, cx| {
                            this.state.project_menu = None;
                            cx.notify();
                        }),
                    )
                    .child(
                        gpui::anchored()
                            .position(gpui::point(px(menu.x), px(menu.y)))
                            .snap_to_window_with_margin(px(8.0))
                            .child(list),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }
}

impl Focusable for TarmacAppView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TarmacAppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(sess) = self.state.selected_session()
            && sess.alive
            && !self
                .state
                .is_host_disconnected(split_id(&sess.session_id).0)
            && !self.pane_views.contains_key(&sess.session_id)
        {
            self.reconcile_panes(window, cx);
        }
        if self.state.files.showing.is_some() {
            self.files_ui.sync(&mut self.state.files, window, cx);
            if self.files_ui.palette_stale(&self.state.files) {
                self.files_ui.rank_palette(&self.state.files, cx);
            }
            if self
                .state
                .files
                .showing_view()
                .is_some_and(|p| p.side_view == files::SideView::Search)
            {
                self.files_ui
                    .sync_search_input(&self.state.files, window, cx);
            }
            self.prepare_markdown(cx);
            self.flush_files();
            if !self.dashboard_open {
                // Keys such as Esc reach the file browser through the root view. Focus is taken
                // back only when it is nowhere or on a terminal that is hidden now; an editor or
                // input that just took it is not on screen yet and must keep it.
                self.pending_focus = None;
                let restore_focus = std::mem::take(&mut self.skip_file_refocus_once);
                let stray = match window.focused(cx) {
                    None => true,
                    Some(focused) => self
                        .pane_views
                        .values()
                        .any(|pane| pane.read(cx).focus_handle(cx) == focused),
                };
                if !restore_focus && (stray || std::mem::take(&mut self.files_ui.refocus_root)) {
                    window.focus(&self.focus, cx);
                }
            }
        } else if !self.dashboard_open
            && let Some(sid) = self.pending_focus.take()
            && let Some(view) = self.pane_views.get(&sid)
        {
            let handle = view.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }

        let modal = cards::render(&self.state, window, cx);
        let now = Instant::now();
        if self
            .state
            .toast_notice
            .as_ref()
            .is_some_and(|(_, until)| *until <= now)
        {
            self.state.toast_notice = None;
        }
        let toast = self.state.toast_notice.as_ref().map(|(msg, _)| msg.clone());

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::color(theme::BG))
            .text_color(theme::color(theme::TEXT))
            .font_family(theme::FONT_UI)
            .track_focus(&self.focus)
            // The root keeps focus between clicks in the file browser; Ctrl+S must work there.
            .when(self.state.files.showing.is_some(), |el| {
                el.key_context("FileBrowser")
            })
            .when(self.state.project_menu.is_some(), |el| {
                el.capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" && this.state.host_dialog.is_none() {
                        this.state.project_menu = None;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
            })
            .on_key_down(cx.listener(Self::on_root_key_down))
            .on_action(cx.listener(|this, _: &NewShell, _, cx| {
                this.new_shell(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleHistory, _, cx| {
                this.toggle_history(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleFiles, window, cx| {
                this.toggle_files(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveFile, _, cx| {
                this.files_save_active(cx);
            }))
            .on_action(cx.listener(|this, _: &GoToLine, window, cx| {
                this.files_go_to_line(window, cx);
            }))
            .on_action(cx.listener(|this, _: &QuickOpen, window, cx| {
                this.files_quick_open(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FindInFiles, window, cx| {
                this.files_find_in_files(window, cx);
            }))
            .on_action(
                cx.listener(|this, open: &files::ui::OpenTerminalPath, window, cx| {
                    this.open_terminal_path(
                        &open.session,
                        &open.path,
                        (open.line > 0).then_some(open.line),
                        (open.column > 0).then_some(open.column),
                        window,
                        cx,
                    );
                }),
            )
            .on_action(cx.listener(|this, op: &files::ui::FileOp, window, cx| {
                this.files_op(op, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RenameSelected, window, cx| {
                if let Some(path) = this.files_ui.tree_selected.clone() {
                    this.files_op(
                        &files::ui::FileOp {
                            op: "rename".to_owned(),
                            path,
                            session: String::new(),
                        },
                        window,
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &DeleteSelected, window, cx| {
                if let Some(path) = this.files_ui.tree_selected.clone() {
                    this.files_op(
                        &files::ui::FileOp {
                            op: "delete".to_owned(),
                            path,
                            session: String::new(),
                        },
                        window,
                        cx,
                    );
                }
            }))
            .on_action(cx.listener(|this, _: &CloseFileTab, _, cx| {
                if let Some(index) = this.state.files.showing_view().and_then(|p| p.active) {
                    this.files_request_close_tab(index, cx);
                }
            }))
            .child(titlebar::render(
                &self.state,
                self.dashboard_open,
                window,
                cx,
            ))
            .child(if self.dashboard_open {
                crate::usage_dashboard::render(&self.dashboard, &self.state, window, cx)
            } else {
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(sidebar::render(&self.state, window, cx))
                    .child(if self.state.files.showing.is_some() {
                        files::view::render(&self.state, &self.files_ui, window, cx)
                    } else {
                        terminal::render(&self.state, &self.pane_views, window, cx)
                            .into_any_element()
                    })
                    .when(
                        self.state.right_panel_open && self.state.files.showing.is_none(),
                        |el| el.child(panels::render(&self.state, window, cx)),
                    )
                    .into_any_element()
            })
            .when_some(toast, |el, msg| {
                el.child(
                    div()
                        .absolute()
                        .right(px(16.0))
                        .bottom(px(16.0))
                        .px(px(12.0))
                        .py(px(8.0))
                        .rounded(px(6.0))
                        .bg(theme::color(theme::RAISE))
                        .border_1()
                        .border_color(theme::color(theme::LINE))
                        .text_size(px(12.0))
                        .text_color(theme::color(theme::TEXT))
                        .child(msg),
                )
            })
            .when_some(self.render_project_menu(cx), |el, menu| el.child(menu))
            .when_some(self.render_files_overlays(cx), |el, overlay| {
                el.child(overlay)
            })
            .when_some(modal, |el, dialog| el.child(dialog))
    }
}

/// Editing, previews and unsaved changes in the file browser (spec sections 15.3 to 15.6).
impl TarmacAppView {
    fn toast(&mut self, message: impl Into<String>) {
        self.state.toast_notice = Some((message.into(), Instant::now() + Duration::from_secs(4)));
    }

    /// The showing project and its active tab's path.
    fn active_file(&self) -> Option<(ProjectKey, String)> {
        let project = self.state.files.showing_view()?;
        Some((project.key.clone(), project.active_tab()?.path.clone()))
    }

    /// Loads the project images the active Markdown preview needs.
    fn prepare_markdown(&mut self, cx: &mut Context<Self>) {
        let Some((key, doc)) = self.active_file() else {
            return;
        };
        let Some(tab) = self.state.files.showing_view().and_then(|p| p.active_tab()) else {
            return;
        };
        if !files::extension(&doc).eq_ignore_ascii_case("md")
            || !matches!(tab.mode, files::TabMode::Preview | files::TabMode::Split)
        {
            return;
        }
        let source = match (&tab.content, tab.flags.dirty) {
            (_, true) => self.files_ui.text(&key, &doc, cx).unwrap_or_default(),
            (files::TabContent::Text { text, .. }, false) => text.clone(),
            _ => return,
        };
        let paths: Vec<String> = files::preview::image_refs(&source)
            .into_iter()
            .filter(|image| !files::preview::is_network(&image.uri))
            .filter_map(|image| files::preview::resolve_relative(&doc, &image.uri))
            .collect();
        self.state.files.want_assets(&key, paths);
    }

    pub fn files_save_active(&mut self, cx: &mut Context<Self>) {
        let Some((key, path)) = self.active_file() else {
            return;
        };
        let Some(text) = self.files_ui.text(&key, &path, cx) else {
            return;
        };
        self.state.files.save(&key, &path, text);
        self.flush_files();
        cx.notify();
    }

    pub fn files_set_mode(&mut self, mode: files::TabMode, cx: &mut Context<Self>) {
        self.state.files.set_mode(mode);
        self.flush_files();
        cx.notify();
    }

    /// Sessions offered by "insert reference to" for a file on `host` (section 15.5).
    pub fn files_targets(&self, host: &str) -> Vec<files::ops::Target> {
        files::ops::targets(&self.state.sessions, host, |id| {
            self.state.panes.get(id).is_some_and(|pane| pane.yielded)
        })
    }

    /// The tree's right-click menu for `path` (a file or directory), or for the tree itself.
    pub fn files_tree_menu(
        &mut self,
        path: Option<String>,
        is_dir: bool,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use files::ui::FileOp;
        let Some(project) = self.state.files.showing_view() else {
            return;
        };
        let read_only = project.read_only();
        let remote = project.key.is_remote();
        let host = project.key.host.clone();
        let dir = match &path {
            Some(path) if is_dir => path.clone(),
            Some(path) => files::ops::parent(path).to_owned(),
            None => String::new(),
        };
        let mut menu = gpui_component::native_menu::NativeMenu::new()
            .menu_with_disabled("新建文件", read_only, FileOp::boxed("new-file", &dir, ""))
            .menu_with_disabled("新建文件夹", read_only, FileOp::boxed("new-dir", &dir, ""));
        if let Some(path) = &path {
            self.files_ui.tree_selected = Some(path.clone());
            let mut insert = gpui_component::native_menu::NativeMenu::new();
            let targets = self.files_targets(&host);
            if targets.is_empty() {
                insert = insert.menu_with_disabled("没有会话", true, FileOp::boxed("", "", ""));
            }
            for target in targets {
                let label = match target.disabled {
                    Some(reason) => format!("{}（{reason}）", target.label),
                    None => target.label.clone(),
                };
                insert = insert.menu_with_disabled(
                    label,
                    target.disabled.is_some(),
                    FileOp::boxed("insert", path, &target.session_id),
                );
            }
            menu = menu
                .separator()
                .menu_with_disabled("重命名    F2", read_only, FileOp::boxed("rename", path, ""))
                .menu_with_disabled(
                    "删除    Delete",
                    read_only,
                    FileOp::boxed("delete", path, ""),
                )
                .separator()
                .menu("复制路径", FileOp::boxed("copy-path", path, ""))
                .menu("复制相对路径", FileOp::boxed("copy-relative", path, ""))
                .submenu("插入路径到", insert)
                .separator()
                .menu_with_disabled(
                    "在文件管理器中显示",
                    remote,
                    FileOp::boxed("reveal", path, ""),
                )
                .menu_with_disabled(
                    "用默认程序打开",
                    remote,
                    FileOp::boxed("open-system", path, ""),
                );
        }
        menu.show(position, window, cx);
        cx.notify();
    }

    /// The editor's selected lines (1-based, inclusive) of a tab, when text is selected.
    fn selected_lines(&self, key: &ProjectKey, path: &str, cx: &gpui::App) -> Option<(u32, u32)> {
        use gpui_component::input::RopeExt;
        let state = self.files_ui.editor(key, path)?.read(cx);
        let range = state.selected_range();
        if range.is_empty() {
            return None;
        }
        let start = state.text().offset_to_position(range.start);
        let end = state.text().offset_to_position(range.end);
        // A selection of whole lines ends at the start of the next one.
        let last = if end.character == 0 && end.line > start.line {
            end.line - 1
        } else {
            end.line
        };
        Some((start.line + 1, last + 1))
    }

    /// Runs a file operation chosen in a menu or by key (section 15.5).
    pub fn files_op(
        &mut self,
        op: &files::ui::FileOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use tarmac_proto::CreateKind;
        let Some(project) = self.state.files.showing_view() else {
            return;
        };
        let key = project.key.clone();
        let trash = project.info.as_ref().is_some_and(|info| info.trash);
        let read_only = project.read_only();
        let path = op.path.clone();
        let absolute = || {
            if key.is_remote() {
                files::ops::absolute(&key.root, &path)
            } else {
                Self::local_path(&key, &path).display().to_string()
            }
        };
        match op.op.as_str() {
            "new-file" | "new-dir" if !read_only => {
                let kind = if op.op == "new-file" {
                    CreateKind::File
                } else {
                    CreateKind::Dir
                };
                self.state.files.set_side_view(files::SideView::Files);
                self.state.files.expand_dir(&path);
                self.files_ui
                    .start_tree_edit(key, path, None, kind, window, cx);
            }
            "rename" if !read_only && !path.is_empty() => {
                self.state.files.set_side_view(files::SideView::Files);
                let dir = files::ops::parent(&path).to_owned();
                self.files_ui
                    .start_tree_edit(key, dir, Some(path), CreateKind::File, window, cx);
            }
            "delete" if !read_only && !path.is_empty() => {
                let is_dir =
                    project
                        .dirs
                        .get(files::ops::parent(&path))
                        .is_some_and(|dir| match dir {
                            files::DirState::Loaded { entries, .. } => entries.iter().any(|e| {
                                e.kind == tarmac_proto::EntryKind::Dir
                                    && files::ops::child(files::ops::parent(&path), &e.name) == path
                            }),
                            _ => false,
                        });
                self.files_ui.dialog = Some(files::ui::FilesDialog::Delete {
                    key,
                    path,
                    is_dir,
                    permanent: !trash,
                });
            }
            "copy-path" => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(absolute()));
                self.toast("已复制路径");
            }
            "copy-relative" => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(path.clone()));
                self.toast("已复制相对路径");
            }
            "copy-path-lines" => {
                let mut text = absolute();
                match self.selected_lines(&key, &path, cx) {
                    Some((a, b)) if a == b => text.push_str(&format!(":{a}")),
                    Some((a, b)) => text.push_str(&format!(":{a}-{b}")),
                    None => {
                        let line = self
                            .files_ui
                            .editor(&key, &path)
                            .map(|e| e.read(cx).cursor_position().line + 1);
                        if let Some(line) = line {
                            text.push_str(&format!(":{line}"));
                        }
                    }
                }
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                self.toast("已复制路径和行号");
            }
            "reveal" | "open-system" if !key.is_remote() => {
                let full = Self::local_path(&key, &path);
                if op.op == "reveal" {
                    cx.reveal_path(&full);
                } else {
                    cx.open_with_system(&full);
                }
            }
            "insert" | "insert-ref" => {
                let Some(target) = self
                    .files_targets(&key.host)
                    .into_iter()
                    .find(|t| t.session_id == op.session)
                else {
                    return;
                };
                if let Some(reason) = target.disabled {
                    self.toast(format!("不能插入到 {}：{reason}", target.label));
                    cx.notify();
                    return;
                }
                let lines = if op.op == "insert-ref" {
                    self.selected_lines(&key, &path, cx)
                } else {
                    None
                };
                let text = files::ops::reference(&key.root, &path, lines, &target.root);
                self.state.files.insert_text(&key.host, &target, text);
                self.flush_files();
            }
            _ => {}
        }
        cx.notify();
    }

    /// Enter in the tree's name input: checks the name, then creates or renames.
    pub fn files_commit_tree_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.files_ui.tree_edit else {
            return;
        };
        let name = edit.input.read(cx).value().trim().to_owned();
        let siblings = self.state.files.dir_names(&edit.dir);
        let current = edit
            .rename
            .as_deref()
            .map(|path| path.rsplit('/').next().unwrap_or(path));
        if let Err(error) = files::ops::check_name(&name, &siblings, current) {
            edit.error = Some(error);
            cx.notify();
            return;
        }
        let edit = self.files_ui.tree_edit.take().expect("edit checked above");
        let target = files::ops::child(&edit.dir, &name);
        match &edit.rename {
            Some(from) if *from == target => {}
            Some(from) => self.state.files.rename(from, &target),
            None => self.state.files.create(&target, edit.kind),
        }
        self.files_ui.tree_selected = Some(target);
        if let Some(focus) = &self.files_ui.tree_focus {
            window.focus(focus, cx);
        }
        self.flush_files();
        cx.notify();
    }

    /// The project path of a terminal path of `session`: relative to the session's
    /// directory, inside it.
    fn terminal_project_path(&self, session_id: &str, path: &str) -> Option<(ProjectKey, String)> {
        let session = self
            .state
            .sessions
            .iter()
            .find(|s| s.session_id == session_id && s.alive)?;
        let clean = path.trim_start_matches("./");
        if clean.is_empty() || clean.split('/').any(|part| part == ".." || part.is_empty()) {
            return None;
        }
        Some((Self::project_of(session), clean.to_owned()))
    }

    /// Whether a path shown in a session's terminal is a file of its project; `None` while
    /// the project's file list is not at hand.
    pub fn terminal_path_known(&self, session_id: &str, path: &str) -> Option<bool> {
        let Some((key, path)) = self.terminal_project_path(session_id, path) else {
            return Some(false);
        };
        match self.state.files.index.get(&key) {
            Some(files::IndexState::Ready { paths, .. }) => Some(paths.contains(&path)),
            Some(files::IndexState::Failed(_)) => Some(false),
            _ => None,
        }
    }

    /// Reads the file list of a session's project, for terminal paths. `refresh` reads it
    /// again when no file browser of the project watches it for changes.
    pub fn want_terminal_index(&mut self, session_id: &str, refresh: bool) {
        let Some(session) = self
            .state
            .sessions
            .iter()
            .find(|s| s.session_id == session_id)
        else {
            return;
        };
        let key = Self::project_of(session);
        if refresh
            && !self.state.files.is_open(&key)
            && let Some(files::IndexState::Ready { stale, .. }) =
                self.state.files.index.get_mut(&key)
        {
            *stale = true;
        }
        self.state.files.want_index_for(&key);
        self.flush_files();
    }

    /// Ctrl+click or "open in file browser" on a terminal path: its project opens with the
    /// file shown at the line.
    pub fn open_terminal_path(
        &mut self,
        session_id: &str,
        path: &str,
        line: Option<u32>,
        column: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((key, path)) = self.terminal_project_path(session_id, path) else {
            return;
        };
        if self.terminal_path_known(session_id, &path) != Some(true) {
            self.toast(format!("项目里没有 {path}"));
            cx.notify();
            return;
        }
        self.state
            .files
            .last_session
            .insert(key.clone(), session_id.to_owned());
        self.open_project_files(key.host.clone(), key.root.clone(), window, cx);
        match line {
            Some(line) => {
                let column = column.map_or(0, |c| c.saturating_sub(1));
                self.state.files.open_hit(&path, line, column, 0);
            }
            None => self.state.files.open_file(&path),
        }
        self.flush_files();
        cx.notify();
    }

    /// "Switch to" on the insert notice: the session the text went to.
    pub fn files_switch_to(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.files_ui.insert_notice = None;
        self.select_session(session_id, cx);
    }

    /// Ctrl+P: quick open on the showing project.
    pub fn files_quick_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.files.showing.is_none() {
            return;
        }
        self.state.files.want_index();
        self.flush_files();
        self.files_ui.open_palette(&self.state.files, window, cx);
        cx.notify();
    }

    pub fn files_rank_palette(&mut self, cx: &mut Context<Self>) {
        self.files_ui.rank_palette(&self.state.files, cx);
        cx.notify();
    }

    pub fn files_palette_move(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(palette) = &mut self.files_ui.palette
            && !palette.results.is_empty()
        {
            let last = palette.results.len() as isize - 1;
            palette.selected = (palette.selected as isize + delta).clamp(0, last) as usize;
            cx.notify();
        }
    }

    pub fn files_palette_open(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(palette) = self.files_ui.palette.take() else {
            return;
        };
        self.files_ui.refocus_root = true;
        if let Some(found) = palette.results.get(index) {
            self.state.files.open_file(&found.path);
            self.flush_files();
        }
        cx.notify();
    }

    pub fn files_palette_open_selected(&mut self, cx: &mut Context<Self>) {
        let index = self.files_ui.palette.as_ref().map_or(0, |p| p.selected);
        self.files_palette_open(index, cx);
    }

    /// Ctrl+Shift+F: the search view with its box focused.
    pub fn files_find_in_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.files_set_side_view(files::SideView::Search, window, cx);
        if let Some(input) = self.files_ui.search_input.clone() {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    pub fn files_set_side_view(
        &mut self,
        view: files::SideView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.files.set_side_view(view);
        if view == files::SideView::Search {
            self.files_ui
                .sync_search_input(&self.state.files, window, cx);
        }
        self.flush_files();
        cx.notify();
    }

    /// Runs the search box's query; `regex` and `case` switch the options when given.
    pub fn files_run_search(
        &mut self,
        regex: Option<bool>,
        case: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.state.files.showing.clone() else {
            return;
        };
        let previous = self.state.files.searches.get(&key);
        let regex = regex.unwrap_or_else(|| previous.is_some_and(|s| s.regex));
        let case = case.unwrap_or_else(|| previous.is_some_and(|s| s.case_sensitive));
        let query = self.files_ui.search_query(cx);
        self.state.files.start_search(&query, regex, case);
        self.flush_files();
        cx.notify();
    }

    pub fn files_open_hit(
        &mut self,
        path: &str,
        line: u32,
        column: u32,
        len: u32,
        cx: &mut Context<Self>,
    ) {
        self.state.files.open_hit(path, line, column, len);
        self.flush_files();
        cx.notify();
    }

    pub fn files_open_diff(&mut self, path: &str, cx: &mut Context<Self>) {
        self.state.files.open_diff(path);
        self.files_ui.diff_hunk = 0;
        self.flush_files();
        cx.notify();
    }

    /// "Previous／next change" in the Git diff view.
    pub fn files_diff_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some((key, path)) = self.active_file() else {
            return;
        };
        let Some(files::DiffState::Ready { diff, .. }) = self.state.files.diffs.get(&(key, path))
        else {
            return;
        };
        if diff.hunks.is_empty() {
            return;
        }
        let last = diff.hunks.len() as isize - 1;
        let next = (self.files_ui.diff_hunk as isize + delta).clamp(0, last) as usize;
        self.files_ui.diff_hunk = next;
        self.files_ui
            .diff_scroll
            .scroll_to_item(diff.hunks[next], gpui::ScrollStrategy::Top);
        cx.notify();
    }

    /// "View diff" on a conflict: reads the disk version and shows it against the editor.
    pub fn files_toggle_conflict_diff(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.active_file() else {
            return;
        };
        if self.files_ui.conflict_diff.as_ref() == Some(&id) {
            self.files_ui.conflict_diff = None;
        } else {
            self.state.files.load_disk_copy(&id.0, &id.1);
            self.files_ui.conflict_diff = Some(id);
            self.flush_files();
        }
        cx.notify();
    }

    /// Ctrl+G: "go to line" for the active text tab.
    pub fn files_go_to_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((key, path)) = self.active_file() else {
            return;
        };
        if let Some(editor) = self.files_ui.editor(&key, &path).cloned() {
            self.files_ui.open_go_to(editor, window, cx);
            cx.notify();
        }
    }

    /// "Save anyway" after a save found the file changed on disk.
    pub fn files_save_anyway(&mut self, cx: &mut Context<Self>) {
        let Some((key, path)) = self.active_file() else {
            return;
        };
        let Some(text) = self.files_ui.text(&key, &path, cx) else {
            return;
        };
        self.state.files.save_overwriting(&key, &path, text);
        self.flush_files();
        cx.notify();
    }

    pub fn files_keep_mine(&mut self, cx: &mut Context<Self>) {
        if let Some((key, path)) = self.active_file() {
            self.state.files.keep_mine(&key, &path);
            cx.notify();
        }
    }

    pub fn files_reload(&mut self, cx: &mut Context<Self>) {
        if let Some((key, path)) = self.active_file() {
            self.state.files.reload(&key, &path);
            self.flush_files();
            cx.notify();
        }
    }

    pub fn files_zoom(&mut self, zoom: files::ui::ImageZoom, cx: &mut Context<Self>) {
        if let Some(id) = self.active_file() {
            self.files_ui.zoom.insert(id, zoom);
            cx.notify();
        }
    }

    fn local_path(key: &ProjectKey, path: &str) -> PathBuf {
        PathBuf::from(&key.root).join(path)
    }

    /// Opens a local file with its default program, or shows it in the file manager.
    pub fn files_open_with_system(&mut self, path: &str, reveal: bool, cx: &mut Context<Self>) {
        let Some(key) = self.state.files.showing.clone() else {
            return;
        };
        if key.is_remote() {
            return;
        }
        let full = Self::local_path(&key, path);
        if reveal {
            cx.reveal_path(&full);
        } else {
            cx.open_with_system(&full);
        }
    }

    /// "Open in browser" for a local HTML file (remote files come with 0.4.0's F7).
    pub fn files_open_in_browser(&mut self, cx: &mut Context<Self>) {
        let Some((key, path)) = self.active_file() else {
            return;
        };
        let Some(tab) = self.state.files.showing_view().and_then(|p| p.active_tab()) else {
            return;
        };
        let dirty = tab.flags.dirty;
        if key.is_remote() {
            // The disk version goes to a private temporary copy; linked files do not.
            let files::TabContent::Text { text, .. } = &tab.content else {
                return;
            };
            let bytes = self.state.files.bytes_for(&key, &path, text);
            match files::local::write_preview(
                &std::env::temp_dir(),
                std::process::id(),
                &key.host,
                &path,
                &bytes,
            ) {
                Ok(copy) => cx.open_with_system(&copy),
                Err(error) => {
                    self.toast(format!("无法写入预览副本：{error}"));
                    cx.notify();
                    return;
                }
            }
        } else {
            cx.open_with_system(&Self::local_path(&key, &path));
        }
        if dirty {
            self.toast("浏览器打开的是磁盘上的版本，未保存的改动不在其中");
            cx.notify();
        }
    }

    /// "Save a copy here" while the host is unreachable: the editor's text with the file's
    /// line endings, to a path chosen in a save dialog or, without one, to Downloads.
    pub fn files_save_copy(&mut self, cx: &mut Context<Self>) {
        let Some((key, path)) = self.active_file() else {
            return;
        };
        let text = match self.files_ui.text(&key, &path, cx) {
            Some(text) => text,
            None => match self.state.files.showing_view().and_then(|p| p.active_tab()) {
                Some(tab) => match &tab.content {
                    files::TabContent::Text { text, .. } => text.clone(),
                    _ => return,
                },
                None => return,
            },
        };
        let bytes = self.state.files.bytes_for(&key, &path, &text);
        let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
        let Some(fallback) = files::local::fallback_dir() else {
            self.toast("找不到主目录，无法另存");
            cx.notify();
            return;
        };
        let chosen = cx.prompt_for_new_path(&fallback, Some(&name));
        cx.spawn(async move |this, cx| {
            let outcome = match chosen.await {
                Ok(Ok(Some(target))) => files::local::write_chosen(&target, &bytes)
                    .map(|()| Some(target))
                    .map_err(|e| e.to_string()),
                Ok(Ok(None)) => Ok(None),
                // No dialog on this desktop: keep the copy in Downloads under a free name.
                _ => files::local::save_copy(&fallback, &name, &bytes)
                    .map(Some)
                    .map_err(|e| e.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                match outcome {
                    Ok(Some(saved)) => this.toast(format!("已另存到 {}", saved.display())),
                    Ok(None) => {}
                    Err(error) => this.toast(format!("另存失败：{error}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A link clicked in a Markdown preview.
    pub fn files_markdown_link(
        &mut self,
        key: &ProjectKey,
        doc: &str,
        url: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(image) = url.strip_prefix(files::preview::LOAD_IMAGE_SCHEME) {
            if self.state.files.allow_net_image(key, doc, image) {
                self.fetch_net_image(image.to_owned(), cx);
            }
            cx.notify();
            return;
        }
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            cx.open_url(url);
            return;
        }
        if self.state.files.showing.as_ref() == Some(key)
            && let Some(path) = files::preview::resolve_relative(doc, url)
        {
            self.state.files.open_file(&path);
            self.flush_files();
            cx.notify();
        }
    }

    fn fetch_net_image(&mut self, url: String, cx: &mut Context<Self>) {
        let target = if url.starts_with("//") {
            format!("https:{url}")
        } else {
            url.clone()
        };
        let task = cx.background_spawn(async move { fetch_image(&target) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.state.files.net_image_done(&url, result);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn files_open_tab_menu(
        &mut self,
        path: String,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.files_ui.tab_menu = Some(files::ui::TabMenu {
            path,
            x: f32::from(position.x),
            y: f32::from(position.y),
        });
        cx.notify();
    }

    /// Closes a tab of the showing project, asking first when it has unsaved changes.
    pub fn files_request_close_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(project) = self.state.files.showing_view() else {
            return;
        };
        let Some(tab) = project.tabs.get(index) else {
            return;
        };
        if tab.flags.dirty {
            self.files_ui.dialog = Some(files::ui::FilesDialog::CloseTab {
                key: project.key.clone(),
                path: tab.path.clone(),
            });
            cx.notify();
            return;
        }
        self.files_close_tab(index, cx);
    }

    fn tab_menu_action(&mut self, action: &str, path: &str, cx: &mut Context<Self>) {
        self.files_ui.tab_menu = None;
        let Some(project) = self.state.files.showing_view() else {
            return;
        };
        let key = project.key.clone();
        match action {
            "close" => {
                if let Some(index) = project.tabs.iter().position(|t| t.path == path) {
                    self.files_request_close_tab(index, cx);
                }
            }
            "close-others" => {
                let others: Vec<(String, bool)> = project
                    .tabs
                    .iter()
                    .filter(|t| t.path != path)
                    .map(|t| (t.path.clone(), t.flags.dirty))
                    .collect();
                let kept = others.iter().filter(|(_, dirty)| *dirty).count();
                for (other, dirty) in others {
                    if !dirty {
                        self.state.files.close_tab_path(&key, &other);
                    }
                }
                if kept > 0 {
                    self.toast(format!("{kept} 个有未保存改动的标签没有关闭"));
                }
            }
            "copy-path" => {
                let full = if key.is_remote() {
                    format!("{}/{}", key.root.trim_end_matches('/'), path)
                } else {
                    Self::local_path(&key, path).display().to_string()
                };
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(full));
                self.toast("已复制路径");
            }
            "copy-relative" => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(path.to_owned()));
                self.toast("已复制相对路径");
            }
            "locate" => self.state.files.reveal_in_tree(path),
            _ => {}
        }
        self.flush_files();
        cx.notify();
    }

    /// Asks about unsaved tabs before closing a project's file browser.
    fn request_close_project_files(&mut self, key: ProjectKey, cx: &mut Context<Self>) -> bool {
        let paths: Vec<String> = self
            .state
            .files
            .unsaved()
            .into_iter()
            .filter(|(k, _)| *k == key)
            .map(|(_, path)| path)
            .collect();
        if paths.is_empty() {
            return true;
        }
        self.files_ui.dialog = Some(files::ui::FilesDialog::CloseProject { key, paths });
        cx.notify();
        false
    }

    /// Asks about unsaved tabs before quitting; true when there are none.
    fn confirm_unsaved_before_exit(&mut self, cx: &mut Context<Self>) -> bool {
        let items: Vec<(ProjectKey, String, bool)> = self
            .state
            .files
            .unsaved()
            .into_iter()
            .map(|(key, path)| (key, path, true))
            .collect();
        if items.is_empty() {
            return true;
        }
        self.files_ui.dialog = Some(files::ui::FilesDialog::Exit { items });
        cx.notify();
        false
    }

    fn dialog_choice(&mut self, choice: &str, cx: &mut Context<Self>) {
        let Some(dialog) = self.files_ui.dialog.take() else {
            return;
        };
        use files::ui::FilesDialog;
        match (dialog, choice) {
            (_, "cancel") => {
                self.state.files.cancel_close_after_save();
                self.files_ui.exit_after_saves = false;
            }
            (FilesDialog::CloseTab { key, path }, "save") => {
                if let Some(text) = self.files_ui.text(&key, &path, cx) {
                    self.state.files.save_and_close(&key, &path, text);
                }
            }
            (FilesDialog::CloseTab { key, path }, "discard") => {
                self.state.files.close_tab_path(&key, &path);
            }
            (FilesDialog::CloseProject { key, paths }, "save") => {
                for path in &paths {
                    if let Some(text) = self.files_ui.text(&key, path, cx) {
                        self.state.files.save(&key, path, text);
                    }
                }
                let showing = self.state.files.showing.as_ref() == Some(&key);
                self.state.files.close_project_after_saves(&key);
                if showing && !self.state.files.is_open(&key) {
                    self.return_to_project_session(&key);
                }
            }
            (FilesDialog::CloseProject { key, .. }, "discard") => {
                let showing = self.state.files.showing.as_ref() == Some(&key);
                self.state.files.close_project(&key);
                if showing {
                    self.return_to_project_session(&key);
                }
            }
            (FilesDialog::Exit { items }, "toggle") => {
                self.files_ui.dialog = Some(FilesDialog::Exit { items });
            }
            (FilesDialog::Exit { items }, "save") => {
                for (key, path, checked) in &items {
                    if *checked && let Some(text) = self.files_ui.text(key, path, cx) {
                        self.state.files.save(key, path, text);
                    }
                }
                self.files_ui.exit_after_saves = true;
                self.flush_files();
                self.continue_exit_after_saves(cx);
            }
            (FilesDialog::Exit { .. }, "discard") => self.begin_exit(cx),
            (
                FilesDialog::Delete {
                    key,
                    path,
                    permanent,
                    ..
                },
                "save",
            ) => {
                if self.state.files.showing.as_ref() == Some(&key) {
                    self.state.files.delete(&path, permanent);
                }
            }
            (other, _) => self.files_ui.dialog = Some(other),
        }
        self.flush_files();
        cx.notify();
    }

    fn toggle_exit_item(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(files::ui::FilesDialog::Exit { items }) = &mut self.files_ui.dialog
            && let Some(item) = items.get_mut(index)
        {
            item.2 = !item.2;
            cx.notify();
        }
    }

    /// Exit waits for the saves chosen in the unsaved dialog; a failed save stops it.
    fn continue_exit_after_saves(&mut self, cx: &mut Context<Self>) {
        if !self.files_ui.exit_after_saves || self.state.files.saving() {
            return;
        }
        self.files_ui.exit_after_saves = false;
        let failed = self
            .state
            .files
            .projects
            .values()
            .flat_map(|p| p.tabs.iter())
            .filter(|t| t.flags.error.is_some() || t.flags.conflict)
            .count();
        if failed > 0 {
            self.toast(format!("{failed} 个文件没有保存成功，已取消退出"));
            cx.notify();
            return;
        }
        self.begin_exit(cx);
    }

    /// Goes on to the exit confirmation of section 10.3.
    fn begin_exit(&mut self, cx: &mut Context<Self>) {
        if !self.exit_pending {
            self.exit_pending = true;
            self.bridge.send(DaemonCommand::RequestExit);
        }
        cx.notify();
    }

    fn render_files_overlays(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if let Some(dialog) = &self.files_ui.dialog {
            return Some(self.render_files_dialog(dialog, cx));
        }
        if let Some(palette) = &self.files_ui.palette {
            return Some(self.render_palette(palette, cx));
        }
        let menu = self.files_ui.tab_menu.clone()?;
        let item = |id: &'static str, label: &'static str, path: String| {
            div()
                .id(id)
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .text_size(px(12.5))
                .hover(|s| s.bg(theme::color(theme::LINE)))
                .on_click(cx.listener(move |this, _, _, cx| this.tab_menu_action(id, &path, cx)))
                .child(label)
        };
        let path = menu.path.clone();
        Some(
            gpui::deferred(
                div()
                    .id("tab-menu-backdrop")
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.files_ui.tab_menu = None;
                            cx.notify();
                        }),
                    )
                    .child(
                        gpui::anchored()
                            .position(gpui::point(px(menu.x), px(menu.y)))
                            .snap_to_window()
                            .child(
                                div()
                                    .id("tab-menu")
                                    .occlude()
                                    .flex()
                                    .flex_col()
                                    .p(px(4.0))
                                    .min_w(px(180.0))
                                    .rounded(px(7.0))
                                    .border_1()
                                    .border_color(theme::color(theme::LINE))
                                    .bg(theme::color(theme::RAISE))
                                    .text_color(theme::color(theme::TEXT))
                                    .child(item("close", "关闭", path.clone()))
                                    .child(item("close-others", "关闭其他", path.clone()))
                                    .child(item("copy-path", "复制路径", path.clone()))
                                    .child(item("copy-relative", "复制相对路径", path.clone()))
                                    .child(item("locate", "在文件树中定位", path)),
                            ),
                    ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// Quick open: input, ranked paths with matched characters highlighted, key hints.
    fn render_palette(
        &self,
        palette: &files::ui::Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let key = self.state.files.showing.clone();
        let index = key.as_ref().and_then(|k| self.state.files.index.get(k));
        let note = match index {
            None | Some(files::IndexState::Loading) => Some("正在读取文件列表…".to_owned()),
            Some(files::IndexState::Failed(error)) => Some(format!("无法读取文件列表：{error}")),
            Some(files::IndexState::Ready {
                truncated: true, ..
            }) => Some("文件太多，只在前 5 万个文件中查找".to_owned()),
            _ => None,
        };
        let empty = palette.results.is_empty()
            && note.is_none()
            && !palette.input.read(cx).value().is_empty();
        let mut list = div().flex().flex_col().py(px(4.0));
        for (index, found) in palette.results.iter().enumerate() {
            let selected = index == palette.selected;
            let (dir, name) = found
                .path
                .rsplit_once('/')
                .unwrap_or(("", found.path.as_str()));
            let name_start = found.path.chars().count() - name.chars().count();
            // Matched characters are highlighted, in the name and in the directory.
            let spans = |text: &str, offset: usize| {
                let mut row = div().flex().flex_row();
                let mut run = String::new();
                let mut run_hit = false;
                for (i, c) in text.chars().enumerate() {
                    let hit = found.positions.contains(&(offset + i));
                    if hit != run_hit && !run.is_empty() {
                        row = row.child(span(std::mem::take(&mut run), run_hit));
                    }
                    run_hit = hit;
                    run.push(c);
                }
                if !run.is_empty() {
                    row = row.child(span(run, run_hit));
                }
                row
            };
            fn span(text: String, hit: bool) -> gpui::Div {
                div()
                    .when(hit, |el| {
                        el.text_color(theme::color(theme::ACCENT))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                    })
                    .child(text)
            }
            list = list.child(
                div()
                    .id(("palette-row", index))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .px(px(12.0))
                    .py(px(5.0))
                    .cursor_pointer()
                    .when(selected, |el| el.bg(theme::accent_tint()))
                    .hover(|s| s.bg(theme::color(theme::LINE)))
                    .on_click(cx.listener(move |this, _, _, cx| this.files_palette_open(index, cx)))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(13.0))
                            .text_color(theme::color(theme::TEXT))
                            .child(spans(name, name_start)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(11.5))
                            .text_color(theme::color(theme::FAINT))
                            .child(spans(dir, 0)),
                    ),
            );
        }
        let scope = key.map(|k| k.name()).unwrap_or_default();
        let hint = |keys: &'static str, label: &'static str| {
            div()
                .flex()
                .flex_row()
                .gap(px(4.0))
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_color(theme::color(theme::DIM))
                        .child(keys),
                )
                .child(label)
        };
        gpui::deferred(
            div()
                .id("palette-scrim")
                .absolute()
                .inset_0()
                .flex()
                .flex_col()
                .items_center()
                .pt(px(72.0))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.files_ui.palette = None;
                        this.files_ui.refocus_root = true;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("palette")
                        .occlude()
                        .w(px(580.0))
                        .max_h(px(460.0))
                        .flex()
                        .flex_col()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(theme::color(theme::LINE))
                        .bg(theme::color(theme::RAISE))
                        .text_color(theme::color(theme::TEXT))
                        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            match event.keystroke.key.as_str() {
                                "up" => this.files_palette_move(-1, cx),
                                "down" => this.files_palette_move(1, cx),
                                _ => return,
                            }
                            cx.stop_propagation();
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .p(px(10.0))
                                .border_b_1()
                                .border_color(theme::color(theme::LINE))
                                .child(
                                    div()
                                        .flex_1()
                                        .child(gpui_component::input::Input::new(&palette.input)),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme::color(theme::FAINT))
                                        .child(scope),
                                ),
                        )
                        .when_some(note, |el, note| {
                            el.child(
                                div()
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .text_size(px(12.0))
                                    .text_color(theme::color(theme::FAINT))
                                    .child(note),
                            )
                        })
                        .when(empty, |el| {
                            el.child(
                                div()
                                    .px(px(12.0))
                                    .py(px(8.0))
                                    .text_size(px(12.5))
                                    .text_color(theme::color(theme::FAINT))
                                    .child("没有匹配的文件"),
                            )
                        })
                        .child(
                            div()
                                .id("palette-list")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .child(list),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(16.0))
                                .px(px(12.0))
                                .py(px(6.0))
                                .border_t_1()
                                .border_color(theme::color(theme::LINE))
                                .text_size(px(11.5))
                                .text_color(theme::color(theme::FAINT))
                                .child(hint("↑ ↓", "选择"))
                                .child(hint("Enter", "打开"))
                                .child(hint("Esc", "关闭")),
                        ),
                ),
        )
        .with_priority(2)
        .into_any_element()
    }

    fn render_files_dialog(
        &self,
        dialog: &files::ui::FilesDialog,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use files::ui::FilesDialog;
        let button = |id: &'static str, label: &'static str, primary: bool| {
            div()
                .id(id)
                .px(px(12.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(12.5))
                .border_1()
                .border_color(theme::color(theme::LINE))
                .when(primary, |el| {
                    el.bg(theme::accent_tint())
                        .border_color(theme::color(theme::ACCENT))
                })
                .hover(|s| s.bg(theme::color(theme::LINE)))
                .on_click(cx.listener(move |this, _, _, cx| this.dialog_choice(id, cx)))
                .child(label)
        };
        let (title, detail, list): (String, String, gpui::Div) = match dialog {
            FilesDialog::Delete {
                path,
                is_dir,
                permanent,
                ..
            } => {
                let what = if *is_dir { "文件夹" } else { "文件" };
                let name = path.rsplit('/').next().unwrap_or(path);
                if *permanent {
                    (
                        format!("永久删除{what}「{name}」？"),
                        "这里没有回收站，删除后无法恢复。".to_owned(),
                        div(),
                    )
                } else {
                    (
                        format!("把{what}「{name}」移到回收站？"),
                        path.clone(),
                        div(),
                    )
                }
            }
            FilesDialog::CloseTab { path, .. } => {
                ("保存对文件的修改吗？".to_owned(), path.clone(), div())
            }
            FilesDialog::CloseProject { key, paths } => (
                format!("{} 有未保存的文件", key.name()),
                "关闭文件浏览前，选择保存或放弃这些改动：".to_owned(),
                paths
                    .iter()
                    .fold(div().flex().flex_col().gap(px(2.0)), |el, p| {
                        el.child(
                            div()
                                .font_family(theme::FONT_MONO)
                                .text_size(px(12.0))
                                .child(p.clone()),
                        )
                    }),
            ),
            FilesDialog::Exit { items } => (
                "退出前保存文件吗？".to_owned(),
                "以下文件有未保存的改动，勾选的会先保存：".to_owned(),
                items.iter().enumerate().fold(
                    div().flex().flex_col().gap(px(2.0)),
                    |el, (index, (key, path, checked))| {
                        el.child(
                            div()
                                .id(("exit-item", index))
                                .flex()
                                .flex_row()
                                .gap(px(8.0))
                                .cursor_pointer()
                                .text_size(px(12.0))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_exit_item(index, cx)
                                }))
                                .child(if *checked { "☑" } else { "☐" })
                                .child(div().text_color(theme::color(theme::DIM)).child(key.name()))
                                .child(div().font_family(theme::FONT_MONO).child(path.clone())),
                        )
                    },
                ),
            ),
        };
        let (save, discard) = match dialog {
            FilesDialog::CloseTab { .. } => ("保存", Some("不保存")),
            FilesDialog::CloseProject { .. } => ("全部保存并关闭", Some("不保存，关闭")),
            FilesDialog::Exit { .. } => ("保存所选并退出", Some("不保存，退出")),
            FilesDialog::Delete {
                permanent: true, ..
            } => ("永久删除", None),
            FilesDialog::Delete { .. } => ("移到回收站", None),
        };
        gpui::deferred(
            div()
                .id("files-dialog-scrim")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme::scrim())
                .occlude()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .p(px(18.0))
                        .w(px(440.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(theme::color(theme::LINE))
                        .bg(theme::color(theme::RAISE))
                        .text_color(theme::color(theme::TEXT))
                        .child(div().text_size(px(15.0)).child(title))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme::color(theme::DIM))
                                .child(detail),
                        )
                        .child(list)
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .justify_end()
                                .gap(px(8.0))
                                .pt(px(6.0))
                                .child(button("cancel", "取消", false))
                                .when_some(discard, |el, discard| {
                                    el.child(button("discard", discard, false))
                                })
                                .child(button("save", save, true)),
                        ),
                ),
        )
        .with_priority(2)
        .into_any_element()
    }
}

/// Network images are limited to 10 MB and 20 seconds.
const NET_IMAGE_MAX_BYTES: u64 = 10 * 1024 * 1024;

fn fetch_image(url: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("下载失败：{e}"))?;
    let response = client
        .get(url)
        .send()
        .map_err(|e| format!("下载失败：{e}"))?;
    if !response.status().is_success() {
        return Err(format!("下载失败：HTTP {}", response.status().as_u16()));
    }
    let mut bytes = Vec::new();
    response
        .take(NET_IMAGE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("下载失败：{e}"))?;
    if bytes.len() as u64 > NET_IMAGE_MAX_BYTES {
        return Err("图片超过 10 MB，没有加载".to_owned());
    }
    Ok(bytes)
}

fn live_recent_dirs(sessions: &[SessionInfo], host_id: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    for session in sessions {
        if !session.alive || split_id(&session.session_id).0 != host_id {
            continue;
        }
        let trimmed = live_dir(session).trim();
        if !trimmed.is_empty() && !dirs.iter().any(|d| d == trimmed) {
            dirs.push(trimmed.to_owned());
        }
    }
    dirs
}

fn hook_provider_for_session(session: &SessionInfo) -> Option<HookProvider> {
    if split_id(&session.session_id).0 != LOCAL_HOST || !session.alive {
        return None;
    }
    let provider = session
        .foreground
        .as_ref()
        .and_then(|fg| fg.provider)
        .or_else(|| session.agent.as_ref().map(|a| a.provider))?;
    HookProvider::from_provider(provider)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tarmac_proto::{Foreground, HistoryView, HookHealth, Provider};

    #[test]
    fn terminal_keeps_tab_from_root_focus_traversal() {
        // Stand-in for the component Root's focus-traversal bindings.
        let mut bindings = vec![
            KeyBinding::new("tab", NewShell, Some("Root")),
            KeyBinding::new("shift-tab", NewShell, Some("Root")),
        ];
        bindings.extend(key_bindings());
        let keymap = gpui::Keymap::new(bindings);
        let root = gpui::KeyContext::parse("Root").unwrap();
        let terminal = gpui::KeyContext::parse("Terminal").unwrap();
        for key in ["tab", "shift-tab"] {
            let input = [gpui::Keystroke::parse(key).unwrap()];
            let (outside, _) = keymap.bindings_for_input(&input, std::slice::from_ref(&root));
            assert_eq!(outside.len(), 1, "{key} outside the terminal");
            let (inside, _) = keymap.bindings_for_input(&input, &[root.clone(), terminal.clone()]);
            assert!(inside.is_empty(), "{key} inside the terminal");
        }
    }

    fn sample_session(session_id: &str, alive: bool, provider: Option<Provider>) -> SessionInfo {
        SessionInfo {
            session_id: session_id.to_owned(),
            instance_id: "inst".to_owned(),
            pid: 100,
            command: "/bin/zsh".to_owned(),
            args: vec!["-l".to_owned()],
            cwd: "/tmp".to_owned(),
            cols: 80,
            rows: 24,
            alive,
            exit_code: None,
            error: None,
            foreground: Some(Foreground {
                pid: 101,
                name: "claude".to_owned(),
                cwd: "/tmp".to_owned(),
                provider,
                profile: None,
            }),
            shell_takeover: None,
            usage: None,
            usage_error: None,
            agent: None,
            hooks: HookHealth {
                configured: false,
                verified: false,
                source: None,
                config_error: None,
                last_success_at: None,
                error: None,
            },
            history: HistoryView {
                records: Vec::new(),
                read_seq: 0,
                unread: 0,
                captured_since: None,
                error: None,
                display_note: None,
            },
            origin: None,
            title: None,
            restore: None,
        }
    }

    #[test]
    fn hook_provider_reads_foreground_before_hooks_exist_and_skips_remote_or_exited() {
        let local_claude = sample_session("s1", true, Some(Provider::Claude));
        assert_eq!(
            hook_provider_for_session(&local_claude),
            Some(HookProvider::Claude)
        );

        let local_codex = sample_session("s2", true, Some(Provider::Codex));
        assert_eq!(hook_provider_for_session(&local_codex), None);

        let remote_claude = sample_session("h1:s1", true, Some(Provider::Claude));
        assert_eq!(hook_provider_for_session(&remote_claude), None);

        let exited_claude = sample_session("s3", false, Some(Provider::Claude));
        assert_eq!(hook_provider_for_session(&exited_claude), None);
    }

    #[test]
    fn live_recent_dirs_excludes_exited_and_other_hosts_and_uses_live_dir() {
        let mut exited_local = sample_session("s-dead", false, None);
        exited_local.cwd = "/home/me/dead".to_owned();
        exited_local.foreground = None;

        let mut alive_fg = sample_session("s-fg", true, None);
        alive_fg.cwd = "/home/me/initial".to_owned();
        alive_fg.foreground.as_mut().unwrap().cwd = "/home/me/fg".to_owned();

        let mut alive_dup_cwd = sample_session("s-dup", true, None);
        alive_dup_cwd.cwd = "/home/me/fg".to_owned();
        alive_dup_cwd.foreground = None;

        let mut alive_fallback = sample_session("s-shell", true, None);
        alive_fallback.cwd = "/home/me/shell".to_owned();
        alive_fallback.foreground = None;

        let mut remote_alive = sample_session("h1:r1", true, None);
        remote_alive.cwd = "/home/me/remote".to_owned();
        remote_alive.foreground = None;

        let sessions = vec![
            exited_local,
            alive_fg,
            alive_dup_cwd,
            alive_fallback,
            remote_alive,
        ];
        assert_eq!(
            live_recent_dirs(&sessions, LOCAL_HOST),
            vec!["/home/me/fg".to_owned(), "/home/me/shell".to_owned()]
        );
        assert_eq!(
            live_recent_dirs(&sessions, "h1"),
            vec!["/home/me/remote".to_owned()]
        );
    }
}
