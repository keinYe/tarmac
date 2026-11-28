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
use crate::notify::{ClickOutcome, NotificationController, resolve_click};
use crate::remote::bridge::ConnectOptions;
use crate::remote::config::{
    HostConfig, HostDraft, LOCAL_HOST, is_legacy_electron_command, new_host_id, split_id,
};
use crate::remote::hosts::{HostState, HostView, RemoteCommand, RemoteHostManager, RemoteUpdate};
use crate::sidebar::model::live_dir;
use crate::sidebar::projects::ProjectStore;
use crate::state::{AppState, ConnectionState, ExitPrompt};
use crate::terminal::TerminalPaneView;
use crate::time::now_ms;
use crate::{cards, panels, sidebar, terminal, theme, titlebar};

const SYSTEM_POLL_INTERVAL: Duration = Duration::from_secs(2);
const CLEAR_RECENT_WINDOW: Duration = Duration::from_secs(4);

actions!(tarmac_app, [NewShell, ToggleHistory]);

pub fn bind_global_keys(cx: &mut gpui::App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-n", NewShell, None),
        KeyBinding::new("ctrl-shift-h", ToggleHistory, None),
    ]);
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
        if !self.exit_pending {
            self.exit_pending = true;
            self.bridge.send(DaemonCommand::RequestExit);
            cx.notify();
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
                self.state.hooks_card.notice = Some("已撤销 Hooks 写入".to_owned());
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
            }
            DaemonUpdate::Reconnecting(msg) => {
                self.state.connection = ConnectionState::Reconnecting(msg);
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
            }
            RemoteUpdate::HostRemoved(hid) => {
                self.state.hosts.retain(|h| h.config.id != hid);
            }
            RemoteUpdate::SessionList { host_id, sessions } => {
                self.state.set_sessions_for_host(&host_id, sessions);
                self.notify_for_host_list(&host_id, window);
                self.after_sessions_changed(&host_id, window, cx);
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
        }
        cx.notify();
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
                let copy = (*session).clone();
                self.state.upsert_session(*session);
                self.notify_for_session(&copy, window);
                self.after_sessions_changed(host_id, window, cx);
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
                self.pane_views.insert(sid.clone(), entity.clone());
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
            .and_then(hook_provider_for_session)
            .filter(|hp| !self.state.dismissed_cards.contains(&hp.dismiss_key()));

        match target_provider {
            Some(hp) if self.state.hooks_card.provider != Some(hp) => {
                let status = self.state.hook_installer.inspect_status(hp);
                self.state.hooks_card.provider = Some(hp);
                self.state.hooks_card.status = Some(status);
                self.state.hooks_card.reset_interaction();
            }
            Some(_) => {}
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
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        if let Some(sid) = self.pending_focus.take()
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
            .on_key_down(cx.listener(Self::on_root_key_down))
            .on_action(cx.listener(|this, _: &NewShell, _, cx| {
                this.new_shell(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleHistory, _, cx| {
                this.toggle_history(cx);
            }))
            .child(titlebar::render(&self.state, window, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(sidebar::render(&self.state, window, cx))
                    .child(terminal::render(&self.state, &self.pane_views, window, cx))
                    .when(self.state.right_panel_open, |el| {
                        el.child(panels::render(&self.state, window, cx))
                    }),
            )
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
            .when_some(modal, |el, dialog| el.child(dialog))
    }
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
