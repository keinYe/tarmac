//! Pure desktop notification policy controller (`docs/app-rust-spec.md` section 11).
//!
//! Decides when a session state change should emit a desktop notification and how clicks resolve,
//! keeping all timing, debounce, mute and suppression rules platform-independent and unit tested.

use std::collections::{HashMap, HashSet};

use tarmac_proto::{Activity, Provider, SessionInfo};
use tarmac_sys::notify::NotificationRequest;

use crate::remote::config::{HostConfig, LOCAL_HOST, split_id};
use crate::sidebar::model::{base_name, live_dir};

pub const DEBOUNCE_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickOutcome {
    FocusSession(String),
    SessionExited(String),
}

#[derive(Debug, Default)]
pub struct NotificationController {
    /// Last known activity per `session_id`.
    last_activity: HashMap<String, Option<Activity>>,
    /// Host namespaces that have already completed their initial baseline snapshot sync.
    seeded_hosts: HashSet<String>,
    /// Last notification timestamp and level per `session_id`.
    last_sent: HashMap<String, (Activity, u64)>,
}

impl NotificationController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drops the baseline for `host_id` so the first sync after a reconnect does not replay old
    /// waiting/permission states as fresh notifications.
    pub fn reset_host(&mut self, host_id: &str) {
        self.seeded_hosts.remove(host_id);
        self.last_activity
            .retain(|sid, _| split_id(sid).0 != host_id);
    }

    /// Evaluates an updated session list for `host_id` and returns notifications to emit.
    #[allow(clippy::too_many_arguments)]
    pub fn on_session_list(
        &mut self,
        host_id: &str,
        sessions: &[SessionInfo],
        hosts: &[HostConfig],
        selected_session_id: Option<&str>,
        window_active: bool,
        muted: bool,
        now_ms: u64,
    ) -> Vec<NotificationRequest> {
        let mut live_ids = HashSet::new();
        for s in sessions {
            live_ids.insert(s.session_id.as_str());
        }
        self.last_activity
            .retain(|sid, _| split_id(sid).0 != host_id || live_ids.contains(sid.as_str()));

        let first_seed = self.seeded_hosts.insert(host_id.to_owned());
        let mut out = Vec::new();
        for session in sessions {
            let prev = self
                .last_activity
                .insert(session.session_id.clone(), session_target_activity(session))
                .flatten();
            if first_seed {
                continue;
            }
            if let Some(req) = self.maybe_notify(
                session,
                prev,
                hosts,
                selected_session_id,
                window_active,
                muted,
                now_ms,
            ) {
                out.push(req);
            }
        }
        out
    }

    /// Evaluates a single incremental session update event.
    #[allow(clippy::too_many_arguments)]
    pub fn on_session_info(
        &mut self,
        session: &SessionInfo,
        hosts: &[HostConfig],
        selected_session_id: Option<&str>,
        window_active: bool,
        muted: bool,
        now_ms: u64,
    ) -> Option<NotificationRequest> {
        let (host_id, _) = split_id(&session.session_id);
        let next = session_target_activity(session);
        let prev = self
            .last_activity
            .insert(session.session_id.clone(), next)
            .flatten();
        if !self.seeded_hosts.contains(host_id) {
            return None;
        }
        self.maybe_notify(
            session,
            prev,
            hosts,
            selected_session_id,
            window_active,
            muted,
            now_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn maybe_notify(
        &mut self,
        session: &SessionInfo,
        prev: Option<Activity>,
        hosts: &[HostConfig],
        selected_session_id: Option<&str>,
        window_active: bool,
        muted: bool,
        now_ms: u64,
    ) -> Option<NotificationRequest> {
        let next = session_target_activity(session)?;
        if prev == Some(next) {
            return None;
        }
        if muted {
            return None;
        }
        if window_active && selected_session_id == Some(session.session_id.as_str()) {
            return None;
        }
        if let Some((last_act, last_at)) = self.last_sent.get(&session.session_id) {
            let within_debounce = now_ms.saturating_sub(*last_at) < DEBOUNCE_MS;
            let upgraded = *last_act == Activity::Waiting && next == Activity::Permission;
            if within_debounce && !upgraded {
                return None;
            }
        }
        self.last_sent
            .insert(session.session_id.clone(), (next, now_ms));
        Some(build_request(session, next, hosts))
    }
}

pub fn resolve_click(session_id: &str, sessions: &[SessionInfo]) -> ClickOutcome {
    match sessions.iter().find(|s| s.session_id == session_id) {
        Some(s) if s.alive => ClickOutcome::FocusSession(s.session_id.clone()),
        _ => ClickOutcome::SessionExited("该会话已退出".to_owned()),
    }
}

fn session_target_activity(session: &SessionInfo) -> Option<Activity> {
    if !session.alive {
        return None;
    }
    let agent = session.agent.as_ref()?;
    match agent.activity {
        Activity::Waiting | Activity::Permission => Some(agent.activity),
        _ => None,
    }
}

fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude Code",
        Provider::Codex => "Codex",
        Provider::Kimi => "Kimi",
        Provider::Agy => "Antigravity",
    }
}

fn build_request(
    session: &SessionInfo,
    activity: Activity,
    hosts: &[HostConfig],
) -> NotificationRequest {
    let provider = session
        .agent
        .as_ref()
        .map(|a| provider_name(a.provider))
        .unwrap_or("Tarmac");
    let action_label = match activity {
        Activity::Permission => "等待授权",
        Activity::Waiting => "等待输入",
        _ => "状态变化",
    };
    let (host_id, _) = split_id(&session.session_id);
    let host_prefix = if host_id == LOCAL_HOST {
        String::new()
    } else {
        hosts
            .iter()
            .find(|h| h.id == host_id)
            .map(|h| format!("[{}] ", h.name))
            .unwrap_or_else(|| format!("[{host_id}] "))
    };
    let project = {
        let dir = live_dir(session);
        let name = base_name(dir);
        if name.is_empty() {
            "会话".to_owned()
        } else {
            name
        }
    };
    let title = format!("{host_prefix}{provider} · {action_label}");
    let body = match session
        .agent
        .as_ref()
        .and_then(|a| a.reason.as_deref())
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        Some(reason) => format!("{project}：{reason}"),
        None => project,
    };
    NotificationRequest {
        session_id: session.session_id.clone(),
        title,
        body,
        urgent: activity == Activity::Permission,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tarmac_proto::{AgentView, HistoryView, HookHealth};

    fn make_session(id: &str, alive: bool, activity: Activity) -> SessionInfo {
        SessionInfo {
            session_id: id.to_owned(),
            instance_id: "inst-1".to_owned(),
            pid: 100,
            command: "/bin/bash".to_owned(),
            args: Vec::new(),
            cwd: "/home/me/demo".to_owned(),
            cols: 80,
            rows: 24,
            alive,
            exit_code: None,
            error: None,
            foreground: None,
            shell_takeover: None,
            usage: None,
            usage_error: None,
            agent: Some(AgentView {
                provider: Provider::Claude,
                agent_session_id: "agent-1".to_owned(),
                agent_run_id: "run-1".to_owned(),
                activity,
                reason: None,
                turn_id: None,
                pending_tools: Vec::new(),
                model: None,
                reasoning_effort: None,
            }),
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
    fn initial_seed_never_notifies_then_transition_notifies() {
        let mut ctrl = NotificationController::new();
        let waiting = make_session("s1", true, Activity::Waiting);
        assert!(
            ctrl.on_session_list(LOCAL_HOST, &[waiting], &[], None, false, false, 1_000)
                .is_empty()
        );

        let working = make_session("s1", true, Activity::Working);
        assert!(
            ctrl.on_session_info(&working, &[], None, false, false, 2_000)
                .is_none()
        );

        let waiting_again = make_session("s1", true, Activity::Waiting);
        let req = ctrl
            .on_session_info(&waiting_again, &[], None, false, false, 3_000)
            .expect("should notify on transition into waiting");
        assert_eq!(req.session_id, "s1");
        assert!(!req.urgent);
        assert!(req.title.contains("等待输入"));
        assert_eq!(req.body, "demo");
    }

    #[test]
    fn suppresses_when_active_selected_or_muted() {
        let mut ctrl = NotificationController::new();
        ctrl.on_session_list(
            LOCAL_HOST,
            &[make_session("s1", true, Activity::Working)],
            &[],
            Some("s1"),
            true,
            false,
            1_000,
        );

        // Foreground + selected -> suppressed.
        assert!(
            ctrl.on_session_info(
                &make_session("s1", true, Activity::Waiting),
                &[],
                Some("s1"),
                true,
                false,
                2_000
            )
            .is_none()
        );

        // Reset to working, then muted while inactive -> suppressed.
        ctrl.on_session_info(
            &make_session("s1", true, Activity::Working),
            &[],
            None,
            false,
            true,
            3_000,
        );
        assert!(
            ctrl.on_session_info(
                &make_session("s1", true, Activity::Permission),
                &[],
                None,
                false,
                true,
                4_000
            )
            .is_none()
        );
    }

    #[test]
    fn debounces_same_state_and_allows_escalation_to_permission() {
        let mut ctrl = NotificationController::new();
        ctrl.on_session_list(
            LOCAL_HOST,
            &[make_session("s1", true, Activity::Working)],
            &[],
            None,
            false,
            false,
            1_000,
        );
        assert!(
            ctrl.on_session_info(
                &make_session("s1", true, Activity::Waiting),
                &[],
                None,
                false,
                false,
                10_000
            )
            .is_some()
        );

        ctrl.on_session_info(
            &make_session("s1", true, Activity::Working),
            &[],
            None,
            false,
            false,
            12_000,
        );
        // Within 30s debounce for Waiting again -> suppressed.
        assert!(
            ctrl.on_session_info(
                &make_session("s1", true, Activity::Waiting),
                &[],
                None,
                false,
                false,
                15_000
            )
            .is_none()
        );

        // Escalating Waiting -> Permission bypasses cooldown.
        let perm = ctrl
            .on_session_info(
                &make_session("s1", true, Activity::Permission),
                &[],
                None,
                false,
                false,
                16_000,
            )
            .expect("permission escalation notifies immediately");
        assert!(perm.urgent);
        assert!(perm.title.contains("等待授权"));

        // Same urgency after cooldown expires sends again.
        ctrl.on_session_info(
            &make_session("s1", true, Activity::Working),
            &[],
            None,
            false,
            false,
            20_000,
        );
        assert!(
            ctrl.on_session_info(
                &make_session("s1", true, Activity::Permission),
                &[],
                None,
                false,
                false,
                50_000
            )
            .is_some()
        );
    }

    #[test]
    fn remote_host_label_and_click_resolution() {
        let mut ctrl = NotificationController::new();
        let host = HostConfig {
            id: "srv1".to_owned(),
            name: "DevBox".to_owned(),
            address: "dev@example".to_owned(),
            user: None,
            port: Some(22),
            command: None,
            ssh_compression: None,
        };
        let s_work = make_session("srv1:s1", true, Activity::Working);
        assert!(
            ctrl.on_session_list(
                "srv1",
                &[s_work],
                std::slice::from_ref(&host),
                None,
                false,
                false,
                1_000
            )
            .is_empty()
        );
        let s_wait = make_session("srv1:s1", true, Activity::Waiting);
        let req = ctrl
            .on_session_info(&s_wait, &[host], None, false, false, 2_000)
            .unwrap();
        assert!(req.title.starts_with("[DevBox] "));

        assert_eq!(
            resolve_click("srv1:s1", &[s_wait]),
            ClickOutcome::FocusSession("srv1:s1".to_owned())
        );
        let s_dead = make_session("srv1:s1", false, Activity::Exited);
        assert_eq!(
            resolve_click("srv1:s1", &[s_dead]),
            ClickOutcome::SessionExited("该会话已退出".to_owned())
        );
        assert_eq!(
            resolve_click("srv1:missing", &[]),
            ClickOutcome::SessionExited("该会话已退出".to_owned())
        );
    }
}
