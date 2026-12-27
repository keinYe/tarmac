//! Sidebar view models (ported from `apps/desktop/src/panels.ts` & `panels.test.ts`).

use std::collections::{HashMap, HashSet};

use tarmac_proto::{Activity, Provider, ReasoningEffort, SessionInfo};

use crate::files::ProjectKey;
use crate::files::changes::{ChangeCount, ChangeTracker};
use crate::remote::config::{LOCAL_HOST, remote_id, split_id};
use crate::remote::hosts::{HostState, HostView};
use crate::state::AppState;
use crate::titlebar::model::build_context_model;

pub const RECENT_LIMIT: usize = 10;
pub const UNIFIED_RECENT_LIMIT: usize = 14;
pub const APPROVAL_HINT: &str = "需要你选择，切过去处理";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Brand {
    Claude,
    Codex,
    Kimi,
    Agy,
    Shell,
}

impl Brand {
    pub fn display_name(self) -> &'static str {
        match self {
            Brand::Claude => "Claude",
            Brand::Codex => "Codex",
            Brand::Kimi => "Kimi",
            Brand::Agy => "Antigravity",
            Brand::Shell => "Shell",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub session_id: String,
    pub instance_id: String,
    pub active: bool,
    pub brand: Brand,
    pub name: String,
    pub activity: Option<Activity>,
    pub preview: String,
    pub hint: bool,
    pub unread: u64,
    pub unknown_state: bool,
    pub context_percent: Option<u8>,
    pub context_label: Option<String>,
    pub context_danger: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarGroup {
    pub path: String,
    pub name: String,
    pub branch: String,
    pub collapsed: bool,
    pub sessions: Vec<SessionRow>,
    pub changes: Option<ChangeCount>,
    /// Main work tree of a linked Git worktree (section 15.10).
    pub worktree_of: Option<String>,
    /// Linked worktrees of this project, listed below its sessions.
    pub worktrees: Vec<SidebarGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentProject {
    pub path: String,
    pub name: String,
}

/// Unified recent project entry merging local and remote hosts for the bottom sidebar section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedRecentProject {
    pub host_id: String,
    pub host_name: String,
    pub is_local: bool,
    pub host_online: bool,
    pub path: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreDecision {
    CanResume {
        provider: Provider,
        brand_label: &'static str,
        command: Vec<String>,
        cwd: String,
    },
    ShellOnly {
        reason: &'static str,
        cwd: String,
    },
    DirMissing {
        cwd: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorableRow {
    pub session_id: String,
    pub instance_id: String,
    pub active: bool,
    pub brand: Brand,
    pub project_name: String,
    pub cwd: String,
    pub decision: RestoreDecision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarModel {
    pub groups: Vec<SidebarGroup>,
    pub restorable: Vec<RestorableRow>,
    pub recent: Vec<RecentProject>,
    pub count: usize,
}

pub fn restore_decision(info: &SessionInfo) -> Option<RestoreDecision> {
    if info.alive {
        return None;
    }
    let restore = info.restore.as_ref().filter(|r| r.restorable)?;
    let cwd = if restore.cwd.is_empty() {
        info.cwd.clone()
    } else {
        restore.cwd.clone()
    };
    if cwd.is_empty() || restore.cwd_exists == Some(false) {
        return Some(RestoreDecision::DirMissing { cwd });
    }
    if restore.ambiguous {
        return Some(RestoreDecision::ShellOnly {
            reason: "存在多个会话候选或 ID 冲突，仅支持新建 Shell",
            cwd,
        });
    }
    let Some(provider) = restore.provider else {
        return Some(RestoreDecision::ShellOnly {
            reason: "普通 Shell 会话，仅支持在原目录新建 Shell",
            cwd,
        });
    };
    let Some(agent_sid) = restore.agent_session_id.as_deref() else {
        return Some(RestoreDecision::ShellOnly {
            reason: "缺少唯一的 Agent 会话 ID，仅支持新建 Shell",
            cwd,
        });
    };
    let Some(command) =
        tarmac_agents::agent(provider).resume_command(agent_sid, restore.profile.as_deref())
    else {
        let reason = if matches!(provider, Provider::Kimi | Provider::Agy) {
            "该 Agent 暂不支持续接，仅支持在原目录新建 Shell"
        } else {
            "Agent 会话 ID 无效，仅支持新建 Shell"
        };
        return Some(RestoreDecision::ShellOnly { reason, cwd });
    };
    let brand_label = match provider {
        Provider::Claude => "Claude",
        Provider::Codex => "Codex",
        Provider::Kimi => "Kimi",
        Provider::Agy => "Antigravity",
    };
    Some(RestoreDecision::CanResume {
        provider,
        brand_label,
        command,
        cwd,
    })
}

/// Splits directory name: backslashes separate only in Windows paths (`C:\...`, `\\server\...`),
/// whereas on POSIX `\` is a regular filename character.
pub fn base_name(dir: &str) -> String {
    let bytes = dir.as_bytes();
    let is_win = (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || dir.starts_with("\\\\");
    if is_win {
        let trimmed = dir.trim_end_matches(['\\', '/']);
        if trimmed.is_empty() {
            return dir.to_owned();
        }
        trimmed
            .rsplit(['\\', '/'])
            .find(|s| !s.is_empty())
            .unwrap_or(trimmed)
            .to_owned()
    } else {
        let trimmed = dir.trim_end_matches('/');
        if trimmed.is_empty() {
            return if dir.is_empty() {
                String::new()
            } else {
                "/".to_owned()
            };
        }
        trimmed
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(trimmed)
            .to_owned()
    }
}

pub fn live_dir(info: &SessionInfo) -> &str {
    info.foreground
        .as_ref()
        .map_or(info.cwd.as_str(), |fg| fg.cwd.as_str())
}

fn last_input(info: &SessionInfo) -> String {
    let Some(last) = info.history.records.last() else {
        return String::new();
    };
    for line in last.prompt.split('\n') {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    String::new()
}

/// What the session's foreground agent is doing; nothing for a plain shell.
pub fn agent_activity(info: &SessionInfo) -> Option<Activity> {
    let provider = info.foreground.as_ref()?.provider?;
    Some(match &info.agent {
        Some(agent) if agent.provider == provider => agent.activity,
        _ => Activity::Running,
    })
}

/// Whether an agent stopped working between two reports of its session, exits included.
pub fn turn_ended(before: Option<Activity>, after: Option<Activity>) -> bool {
    let busy = |activity| {
        matches!(
            activity,
            Some(Activity::Working | Activity::Permission | Activity::Running)
        )
    };
    busy(before) && !busy(after)
}

/// The agent's own session id, usable with its resume command, or why there is none.
pub fn resume_id(info: &SessionInfo) -> Result<String, &'static str> {
    let Some(provider) = info.foreground.as_ref().and_then(|fg| fg.provider) else {
        return Err("Shell 没有会话 ID");
    };
    info.agent
        .as_ref()
        .filter(|agent| agent.provider == provider)
        .map(|agent| agent.agent_session_id.clone())
        .filter(|id| !id.is_empty())
        .ok_or("尚未取得")
}

pub fn session_row(info: &SessionInfo, active: bool) -> SessionRow {
    let provider = info.foreground.as_ref().and_then(|fg| fg.provider);
    let activity = agent_activity(info);
    let hint = activity == Some(Activity::Permission);
    let brand = match provider {
        Some(Provider::Claude) => Brand::Claude,
        Some(Provider::Codex) => Brand::Codex,
        Some(Provider::Kimi) => Brand::Kimi,
        Some(Provider::Agy) => Brand::Agy,
        None => Brand::Shell,
    };
    let name = match (
        provider,
        info.foreground.as_ref().and_then(|f| f.profile.as_deref()),
    ) {
        (Some(Provider::Codex), Some(profile)) => format!("Codex · {profile}"),
        _ => brand.display_name().to_owned(),
    };
    let foreign = info
        .agent
        .as_ref()
        .is_some_and(|agent| Some(agent.provider) != provider);
    let preview = if foreign {
        String::new()
    } else if hint {
        APPROVAL_HINT.to_owned()
    } else {
        last_input(info)
    };
    let unread = if foreign { 0 } else { info.history.unread };
    let valid_ctx = (!foreign)
        .then(|| {
            info.usage
                .as_ref()
                .filter(|u| {
                    provider.is_some_and(|p| u.provider == p)
                        && info
                            .foreground
                            .as_ref()
                            .is_some_and(|fg| u.agent_run_id == fg.pid.to_string())
                })
                .and_then(|u| u.context.as_ref())
                .map(build_context_model)
        })
        .flatten();
    let (context_percent, context_label, context_danger) = match valid_ctx {
        Some(ctx) => (
            ctx.used_percent.map(|p| p.round().clamp(0.0, 100.0) as u8),
            Some(format!("Ctx {}", ctx.compact_pill)),
            ctx.warn_compact,
        ),
        None => (None, None, false),
    };
    let (model, reasoning_effort) = if foreign {
        (None, None)
    } else {
        info.agent
            .as_ref()
            .filter(|a| Some(a.provider) == provider)
            .map(|a| (a.model.clone(), a.reasoning_effort))
            .unwrap_or((None, None))
    };

    SessionRow {
        session_id: info.session_id.clone(),
        instance_id: info.instance_id.clone(),
        active,
        brand,
        name,
        activity,
        preview,
        hint,
        unread,
        unknown_state: false,
        context_percent,
        context_label,
        context_danger,
        reasoning_effort,
        model,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSidebarSection {
    pub host_id: String,
    pub title: String,
    pub address: String,
    pub is_local: bool,
    pub host_state: Option<HostState>,
    pub status_label: Option<&'static str>,
    pub error: Option<String>,
    pub can_push: bool,
    pub count: usize,
    pub groups: Vec<SidebarGroup>,
    pub restorable: Vec<RestorableRow>,
    pub recent: Vec<RecentProject>,
}

pub fn host_state_label(state: HostState) -> &'static str {
    match state {
        HostState::Connected => "已连接",
        HostState::Connecting => "连接中",
        HostState::Waiting => "重连中",
        HostState::VersionMismatch => "版本不一致",
        HostState::LegacyDaemon => "旧版协议",
        HostState::MissingBinary => "未安装",
        HostState::Stopped => "已断开",
    }
}

/// Moves each worktree below its main project, when that is listed too. Groups keep their order.
fn nest_worktrees(groups: Vec<SidebarGroup>) -> Vec<SidebarGroup> {
    let paths: HashSet<String> = groups.iter().map(|group| group.path.clone()).collect();
    let (nested, mut top): (Vec<_>, Vec<_>) = groups.into_iter().partition(|group| {
        group
            .worktree_of
            .as_ref()
            .is_some_and(|main| paths.contains(main))
    });
    for mut group in nested {
        if !group.branch.is_empty() {
            group.name = std::mem::take(&mut group.branch);
        }
        if let Some(main) = top
            .iter_mut()
            .find(|main| Some(&main.path) == group.worktree_of.as_ref())
        {
            main.worktrees.push(group);
        }
    }
    top
}

#[allow(clippy::too_many_arguments)]
fn build_host_section(
    host_view: Option<&HostView>,
    infos: &[SessionInfo],
    current_id: Option<&str>,
    branches: &HashMap<String, String>,
    projects: &[String],
    collapsed: &HashSet<String>,
    changes: &ChangeTracker,
    worktrees: &HashMap<ProjectKey, String>,
) -> HostSidebarSection {
    let (host_id, title, address, is_local, host_state, error) = match host_view {
        Some(view) => (
            view.config.id.clone(),
            view.config.name.clone(),
            view.config.address.clone(),
            false,
            Some(view.state),
            view.error.clone(),
        ),
        None => (
            LOCAL_HOST.to_owned(),
            "本机".to_owned(),
            String::new(),
            true,
            None,
            None,
        ),
    };
    let mut model = sidebar_model(infos, current_id, branches, projects, &HashSet::new());
    let disconnected = !is_local && host_state != Some(HostState::Connected);
    for group in &mut model.groups {
        let collapse_key = remote_id(&host_id, &group.path);
        group.collapsed = collapsed.contains(&collapse_key);
        let project = ProjectKey::new(host_id.clone(), group.path.clone());
        group.changes = changes.count(&project);
        group.worktree_of = worktrees.get(&project).cloned();
        if disconnected {
            for row in &mut group.sessions {
                row.unknown_state = true;
            }
        }
    }
    let can_push = matches!(
        host_state,
        Some(HostState::VersionMismatch | HostState::MissingBinary)
    );
    HostSidebarSection {
        host_id,
        title,
        address,
        is_local,
        host_state,
        status_label: host_state.map(host_state_label),
        error,
        can_push,
        count: model.count,
        groups: nest_worktrees(model.groups),
        restorable: model.restorable,
        recent: model.recent,
    }
}

pub fn host_sections_model(state: &AppState) -> Vec<HostSidebarSection> {
    let current = state.selected_session_id.as_deref();
    let mut sections = Vec::with_capacity(state.hosts.len() + 1);

    for host in &state.hosts {
        let hid = &host.config.id;
        let host_sessions: Vec<SessionInfo> = state
            .sessions
            .iter()
            .filter(|s| split_id(&s.session_id).0 == hid.as_str())
            .cloned()
            .collect();
        let host_branches: HashMap<String, String> = state
            .remote_branches
            .iter()
            .filter(|((h, _), _)| h == hid)
            .map(|((_, path), branch)| (path.clone(), branch.clone()))
            .collect();
        let projects = state
            .remote_recent_projects
            .get(hid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        sections.push(build_host_section(
            Some(host),
            &host_sessions,
            current,
            &host_branches,
            projects,
            &state.collapsed,
            &state.files.changes,
            &state.worktrees,
        ));
    }

    let local_sessions: Vec<SessionInfo> = state
        .sessions
        .iter()
        .filter(|s| split_id(&s.session_id).0 == LOCAL_HOST)
        .cloned()
        .collect();
    sections.push(build_host_section(
        None,
        &local_sessions,
        current,
        &state.branches,
        &state.recent_projects,
        &state.collapsed,
        &state.files.changes,
        &state.worktrees,
    ));
    sections
}

/// Merges local and remote recent projects into one recency-ordered list, excluding any project
/// currently open in a live session on the same host (`docs/app-rust-spec.md` §10.2).
pub fn unified_recent_projects(state: &AppState) -> Vec<UnifiedRecentProject> {
    let mut open_keys: HashSet<(String, String)> = HashSet::new();
    for s in &state.sessions {
        if s.alive {
            let host = split_id(&s.session_id).0.to_owned();
            open_keys.insert((host, live_dir(s).to_owned()));
        }
    }

    // Build per-host metadata & available recent lists.
    let mut host_lists: Vec<(String, String, bool, bool, Vec<String>)> = Vec::new();
    host_lists.push((
        LOCAL_HOST.to_owned(),
        "本机".to_owned(),
        true,
        true,
        state.recent_projects.clone(),
    ));
    for host in &state.hosts {
        let hid = &host.config.id;
        let list = state
            .remote_recent_projects
            .get(hid)
            .cloned()
            .unwrap_or_default();
        host_lists.push((
            hid.clone(),
            host.config.name.clone(),
            false,
            host.state == HostState::Connected,
            list,
        ));
    }

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut result = Vec::new();

    let push_if_valid = |host_id: &str,
                         path: &str,
                         host_lists: &[(String, String, bool, bool, Vec<String>)],
                         open_keys: &HashSet<(String, String)>,
                         seen: &mut HashSet<(String, String)>,
                         result: &mut Vec<UnifiedRecentProject>| {
        if result.len() >= UNIFIED_RECENT_LIMIT {
            return;
        }
        let key = (host_id.to_owned(), path.to_owned());
        if open_keys.contains(&key) || !seen.insert(key) {
            return;
        }
        let Some((_, host_name, is_local, host_online, _)) =
            host_lists.iter().find(|(id, _, _, _, _)| id == host_id)
        else {
            return;
        };
        result.push(UnifiedRecentProject {
            host_id: host_id.to_owned(),
            host_name: host_name.clone(),
            is_local: *is_local,
            host_online: *host_online,
            path: path.to_owned(),
            name: base_name(path),
        });
    };

    // First honor explicit cross-host touch order.
    for (hid, path) in &state.recent_order {
        let exists_in_store = host_lists
            .iter()
            .find(|(id, _, _, _, _)| id == hid)
            .is_some_and(|(_, _, _, _, list)| list.iter().any(|p| p == path));
        if exists_in_store {
            push_if_valid(hid, path, &host_lists, &open_keys, &mut seen, &mut result);
        }
    }

    // Then interleave remaining per-host recent items by recency rank.
    let max_len = host_lists.iter().map(|l| l.4.len()).max().unwrap_or(0);
    for rank in 0..max_len {
        for (hid, _, _, _, list) in &host_lists {
            if let Some(path) = list.get(rank) {
                push_if_valid(hid, path, &host_lists, &open_keys, &mut seen, &mut result);
            }
        }
    }

    result
}

pub fn sidebar_model(
    infos: &[SessionInfo],
    current_id: Option<&str>,
    branches: &HashMap<String, String>,
    projects: &[String],
    collapsed: &HashSet<String>,
) -> SidebarModel {
    let mut groups: Vec<SidebarGroup> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut open_dirs: HashSet<&str> = HashSet::new();

    let mut restorable: Vec<RestorableRow> = Vec::new();
    for info in infos {
        if !info.alive {
            if let Some(decision) = restore_decision(info) {
                let cwd = match &decision {
                    RestoreDecision::CanResume { cwd, .. }
                    | RestoreDecision::ShellOnly { cwd, .. }
                    | RestoreDecision::DirMissing { cwd } => cwd.clone(),
                };
                let brand = match &decision {
                    RestoreDecision::CanResume { provider, .. } => match provider {
                        Provider::Claude => Brand::Claude,
                        Provider::Codex => Brand::Codex,
                        Provider::Kimi => Brand::Kimi,
                        Provider::Agy => Brand::Agy,
                    },
                    RestoreDecision::ShellOnly { .. } => {
                        match info.restore.as_ref().and_then(|r| r.provider) {
                            Some(Provider::Claude) => Brand::Claude,
                            Some(Provider::Codex) => Brand::Codex,
                            Some(Provider::Kimi) => Brand::Kimi,
                            Some(Provider::Agy) => Brand::Agy,
                            None => Brand::Shell,
                        }
                    }
                    RestoreDecision::DirMissing { .. } => Brand::Shell,
                };
                restorable.push(RestorableRow {
                    session_id: info.session_id.clone(),
                    instance_id: info.instance_id.clone(),
                    active: current_id == Some(info.session_id.as_str()),
                    brand,
                    project_name: base_name(&cwd),
                    cwd,
                    decision,
                });
            }
            continue;
        }
        let path = live_dir(info).to_owned();
        open_dirs.insert(live_dir(info));
        let group_idx = match index.get(&path).copied() {
            Some(idx) => idx,
            None => {
                let idx = groups.len();
                index.insert(path.clone(), idx);
                groups.push(SidebarGroup {
                    name: base_name(&path),
                    branch: branches.get(&path).cloned().unwrap_or_default(),
                    collapsed: collapsed.contains(&path),
                    path,
                    sessions: Vec::new(),
                    changes: None,
                    worktree_of: None,
                    worktrees: Vec::new(),
                });
                idx
            }
        };
        let active = current_id == Some(info.session_id.as_str());
        groups[group_idx].sessions.push(session_row(info, active));
    }

    let recent = projects
        .iter()
        .filter(|dir| !open_dirs.contains(dir.as_str()))
        .take(RECENT_LIMIT)
        .map(|dir| RecentProject {
            path: dir.clone(),
            name: base_name(dir),
        })
        .collect();

    SidebarModel {
        count: infos.iter().filter(|i| i.alive).count(),
        groups,
        restorable,
        recent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::hosts::HostView;
    use tarmac_proto::{AgentView, Foreground, HistoryView, HookHealth, InputRecord};

    fn sample_info() -> SessionInfo {
        SessionInfo {
            session_id: "s".to_owned(),
            instance_id: "i".to_owned(),
            pid: 42,
            command: "/bin/zsh".to_owned(),
            args: vec!["-l".to_owned()],
            cwd: "/p/start".to_owned(),
            cols: 80,
            rows: 24,
            alive: true,
            exit_code: None,
            error: None,
            foreground: Some(Foreground {
                pid: 43,
                name: "codex".to_owned(),
                cwd: "/p/my-app".to_owned(),
                provider: Some(Provider::Codex),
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
                records: vec![InputRecord {
                    event_id: "e".to_owned(),
                    provider: Provider::Codex,
                    agent_session_id: "a".to_owned(),
                    seq: 1,
                    at: "2026-11-13T12:05:00Z".to_owned(),
                    prompt: "\n  first line\nsecond".to_owned(),
                    tarmac_session_id: None,
                }],
                read_seq: 0,
                unread: 2,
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
    fn session_row_follows_tui_brand_state_preview_and_unread() {
        let row = session_row(&sample_info(), false);
        assert_eq!(row.brand, Brand::Codex);
        assert_eq!(row.name, "Codex");
        assert_eq!(row.activity, Some(Activity::Running));
        assert_eq!(row.preview, "first line");
        assert!(!row.hint);
        assert_eq!(row.unread, 2);

        let mut perm = sample_info();
        perm.agent = Some(AgentView {
            provider: Provider::Codex,
            agent_session_id: "a".to_owned(),
            agent_run_id: "r".to_owned(),
            activity: Activity::Permission,
            reason: None,
            turn_id: None,
            pending_tools: Vec::new(),
            model: None,
            reasoning_effort: None,
        });
        let perm_row = session_row(&perm, false);
        assert_eq!(perm_row.activity, Some(Activity::Permission));
        assert_eq!(perm_row.preview, APPROVAL_HINT);
        assert!(perm_row.hint);

        let mut shell = sample_info();
        shell.foreground = Some(Foreground {
            pid: 42,
            name: "zsh".to_owned(),
            cwd: "/p/my-app".to_owned(),
            provider: None,
            profile: None,
        });
        let shell_row = session_row(&shell, false);
        assert_eq!(shell_row.brand, Brand::Shell);
        assert_eq!(shell_row.activity, None);
    }

    #[test]
    fn codex_profiles_and_foreign_isolation() {
        for profile in ["deepseek", "ark", "custom-work"] {
            let mut s = sample_info();
            s.foreground.as_mut().unwrap().profile = Some(profile.to_owned());
            let row = session_row(&s, false);
            assert_eq!(row.brand, Brand::Codex);
            assert_eq!(row.name, format!("Codex · {profile}"));
        }

        let mut kimi = sample_info();
        kimi.foreground.as_mut().unwrap().provider = Some(Provider::Kimi);
        kimi.agent = Some(AgentView {
            provider: Provider::Codex,
            agent_session_id: "old".to_owned(),
            agent_run_id: "43".to_owned(),
            activity: Activity::Permission,
            reason: None,
            turn_id: None,
            pending_tools: Vec::new(),
            model: None,
            reasoning_effort: None,
        });
        let row = session_row(&kimi, false);
        assert_eq!(row.brand, Brand::Kimi);
        assert_eq!(row.activity, Some(Activity::Running));
        assert_eq!(row.preview, "");
        assert_eq!(row.unread, 0);
    }

    #[test]
    fn base_name_splits_windows_and_posix_separators() {
        assert_eq!(base_name("/home/me/repo/"), "repo");
        assert_eq!(base_name("/"), "/");
        assert_eq!(base_name(r"/home/me/a\b"), r"a\b");
        assert_eq!(base_name(r"C:\Users\me\repo\"), "repo");
        assert_eq!(base_name("D:/work/项目"), "项目");
        assert_eq!(base_name(r"\\server\share\repo"), "repo");
        assert_eq!(base_name(r"C:\"), "C:");
    }

    #[test]
    fn sidebar_groups_live_sessions_and_excludes_open_projects_from_history() {
        let mut projects = vec!["/p/my-app".to_owned()];
        for i in 0..12 {
            projects.push(format!("/p/project-{i}/"));
        }
        let mut branches = HashMap::new();
        branches.insert("/p/my-app".to_owned(), "main".to_owned());
        let collapsed = HashSet::new();
        let model = sidebar_model(
            &[sample_info()],
            Some("s"),
            &branches,
            &projects,
            &collapsed,
        );
        assert_eq!(model.count, 1);
        assert_eq!(model.groups[0].name, "my-app");
        assert_eq!(model.groups[0].branch, "main");
        assert_eq!(model.recent.len(), 10);
        assert!(!model.recent.iter().any(|r| r.path == "/p/my-app"));
        assert_eq!(model.recent[0].name, "project-0");

        let mut exited = sample_info();
        exited.alive = false;
        let exited_model = sidebar_model(&[exited], Some("s"), &branches, &projects, &collapsed);
        assert!(exited_model.groups.is_empty());
        assert_eq!(exited_model.count, 0);
        assert_eq!(exited_model.recent[0].path, "/p/my-app");
    }

    #[test]
    fn remote_hosts_ordered_before_local_and_disconnected_marks_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("tarmac-app/m0");
        let mut state = AppState::new(&data_dir, "/p/local".to_owned());
        let mut hview = HostView::from_config(crate::remote::config::HostConfig {
            id: "h0000beef".to_owned(),
            name: "gpu-box".to_owned(),
            address: "10.0.0.8".to_owned(),
            user: None,
            port: None,
            command: None,
            ssh_compression: None,
        });
        hview.state = HostState::Waiting;
        state.hosts = vec![hview];

        let mut remote_s = sample_info();
        remote_s.session_id = "h0000beef:s1".to_owned();
        let local_s = sample_info();
        state.sessions = vec![local_s, remote_s];

        let sections = host_sections_model(&state);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].host_id, "h0000beef");
        assert!(!sections[0].is_local);
        assert_eq!(sections[0].status_label, Some("重连中"));
        assert!(sections[0].groups[0].sessions[0].unknown_state);
        assert_eq!(sections[1].host_id, "local");
        assert!(sections[1].is_local);
        assert!(!sections[1].groups[0].sessions[0].unknown_state);
    }

    #[test]
    fn worktrees_go_below_their_main_project_only_when_it_is_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = AppState::new(&tmp.path().join("tarmac-app/m0"), "/p".to_owned());
        let session = |id: &str, cwd: &str| {
            let mut info = sample_info();
            info.session_id = id.to_owned();
            info.cwd = cwd.to_owned();
            info.foreground = None;
            info
        };
        state.sessions = vec![
            session("a", "/p/my-app-fix"),
            session("b", "/p/my-app"),
            session("c", "/p/other-fix"),
            session("d", "/p/my-app-gone"),
        ];
        for (path, main, branch) in [
            ("/p/my-app-fix", "/p/my-app", "fix/login"),
            ("/p/my-app-gone", "/p/my-app", ""),
            ("/p/other-fix", "/p/other", "fix/other"),
        ] {
            state.apply_directory_facts(
                LOCAL_HOST,
                vec![tarmac_proto::DirectoryFacts {
                    path: path.to_owned(),
                    exists: true,
                    branch: branch.to_owned(),
                    worktree_of: Some(main.to_owned()),
                }],
            );
        }

        let section = &host_sections_model(&state)[0];
        assert_eq!(section.count, 4);
        let top: Vec<&str> = section.groups.iter().map(|g| g.path.as_str()).collect();
        assert_eq!(top, ["/p/my-app", "/p/other-fix"]);
        assert_eq!(section.groups[1].name, "other-fix");
        assert_eq!(section.groups[1].branch, "fix/other");
        assert_eq!(section.groups[1].worktree_of.as_deref(), Some("/p/other"));
        let nested: Vec<(&str, &str)> = section.groups[0]
            .worktrees
            .iter()
            .map(|g| (g.name.as_str(), g.branch.as_str()))
            .collect();
        assert_eq!(nested, [("fix/login", ""), ("my-app-gone", "")]);

        // The directory became an ordinary one.
        state.apply_directory_facts(
            LOCAL_HOST,
            vec![tarmac_proto::DirectoryFacts {
                path: "/p/my-app-fix".to_owned(),
                exists: true,
                branch: "main".to_owned(),
                worktree_of: None,
            }],
        );
        assert_eq!(host_sections_model(&state)[0].groups.len(), 3);
    }

    #[test]
    fn a_turn_ends_when_an_agent_stops_being_busy() {
        use Activity::{Exited, Idle, Permission, Running, Waiting, Working};
        for (before, after) in [
            (Some(Working), Some(Waiting)),
            (Some(Permission), Some(Idle)),
            (Some(Working), Some(Exited)),
            (Some(Running), None),
        ] {
            assert!(turn_ended(before, after), "{before:?} -> {after:?}");
        }
        for (before, after) in [
            (Some(Working), Some(Permission)),
            (Some(Permission), Some(Working)),
            (Some(Idle), Some(Working)),
            (Some(Waiting), Some(Idle)),
            (Some(Idle), None),
            (None, None),
        ] {
            assert!(!turn_ended(before, after), "{before:?} -> {after:?}");
        }
    }

    #[test]
    fn only_the_foreground_agents_own_session_id_can_be_copied() {
        let mut info = sample_info();
        info.foreground = None;
        assert_eq!(resume_id(&info), Err("Shell 没有会话 ID"));
        info.foreground = Some(tarmac_proto::Foreground {
            pid: 1,
            name: "claude".to_owned(),
            cwd: "/p".to_owned(),
            provider: Some(Provider::Claude),
            profile: None,
        });
        info.agent = None;
        assert_eq!(resume_id(&info), Err("尚未取得"));
        let agent = |provider, id: &str| {
            Some(tarmac_proto::AgentView {
                provider,
                agent_session_id: id.to_owned(),
                agent_run_id: "1".to_owned(),
                activity: Activity::Idle,
                reason: None,
                turn_id: None,
                pending_tools: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
        };
        info.agent = agent(Provider::Codex, "of-another-agent");
        assert_eq!(resume_id(&info), Err("尚未取得"));
        info.agent = agent(Provider::Claude, "abc-123");
        assert_eq!(resume_id(&info), Ok("abc-123".to_owned()));
    }

    #[test]
    fn a_session_menu_closes_with_the_instance_it_was_opened_on() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = AppState::new(&tmp.path().join("tarmac-app/m0"), "/p".to_owned());
        state.sessions = vec![sample_info()];
        let menu = |kind| {
            Some(crate::state::ProjectMenu {
                kind,
                host: LOCAL_HOST.to_owned(),
                root: "/p".to_owned(),
                x: 0.0,
                y: 0.0,
            })
        };
        let kind = crate::state::ProjectMenuKind::Session {
            session_id: state.sessions[0].session_id.clone(),
            instance_id: state.sessions[0].instance_id.clone(),
        };
        state.project_menu = menu(kind.clone());
        state.drop_stale_menu();
        assert!(state.menu_session().is_some());

        state.sessions[0].instance_id = "replaced".to_owned();
        state.drop_stale_menu();
        assert!(state.project_menu.is_none());

        state.sessions = vec![sample_info()];
        state.sessions[0].alive = false;
        state.project_menu = menu(kind);
        state.drop_stale_menu();
        assert!(state.project_menu.is_none());

        state.project_menu = menu(crate::state::ProjectMenuKind::Files);
        state.drop_stale_menu();
        assert!(state.project_menu.is_some(), "project menus stay");
    }

    #[test]
    fn restore_decision_enforces_all_anti_misresume_rules() {
        use tarmac_proto::SessionRestore;

        let mut base = sample_info();
        base.alive = false;
        assert_eq!(restore_decision(&base), None);

        // Valid Claude resume
        base.restore = Some(SessionRestore {
            cwd: "/p/app".to_owned(),
            provider: Some(Provider::Claude),
            agent_session_id: Some("sess-123".to_owned()),
            profile: None,
            ambiguous: false,
            restorable: true,
            cwd_exists: Some(true),
        });
        assert_eq!(
            restore_decision(&base),
            Some(RestoreDecision::CanResume {
                provider: Provider::Claude,
                brand_label: "Claude",
                command: vec![
                    "claude".to_owned(),
                    "--resume".to_owned(),
                    "sess-123".to_owned()
                ],
                cwd: "/p/app".to_owned(),
            })
        );

        // Codex with profile
        let mut codex = base.clone();
        codex.restore.as_mut().unwrap().provider = Some(Provider::Codex);
        codex.restore.as_mut().unwrap().profile = Some("work".to_owned());
        assert_eq!(
            restore_decision(&codex),
            Some(RestoreDecision::CanResume {
                provider: Provider::Codex,
                brand_label: "Codex",
                command: vec![
                    "codex".to_owned(),
                    "-p".to_owned(),
                    "work".to_owned(),
                    "resume".to_owned(),
                    "sess-123".to_owned(),
                ],
                cwd: "/p/app".to_owned(),
            })
        );

        // Ambiguous candidates -> ShellOnly
        let mut amb = base.clone();
        amb.restore.as_mut().unwrap().ambiguous = true;
        assert!(matches!(
            restore_decision(&amb),
            Some(RestoreDecision::ShellOnly { .. })
        ));

        // Missing session id -> ShellOnly
        let mut no_id = base.clone();
        no_id.restore.as_mut().unwrap().agent_session_id = None;
        assert!(matches!(
            restore_decision(&no_id),
            Some(RestoreDecision::ShellOnly { .. })
        ));

        // Kimi / Agy -> ShellOnly
        let mut kimi = base.clone();
        kimi.restore.as_mut().unwrap().provider = Some(Provider::Kimi);
        assert!(matches!(
            restore_decision(&kimi),
            Some(RestoreDecision::ShellOnly { .. })
        ));

        // Missing directory -> DirMissing (do not offer Shell creation)
        let mut missing_dir = base.clone();
        missing_dir.restore.as_mut().unwrap().cwd_exists = Some(false);
        assert_eq!(
            restore_decision(&missing_dir),
            Some(RestoreDecision::DirMissing {
                cwd: "/p/app".to_owned(),
            })
        );
    }

    #[test]
    fn unified_recent_projects_merges_hosts_respects_touch_order_and_marks_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("tarmac-app/m0");
        let mut state = AppState::new(&data_dir, "/p/local".to_owned());

        let mut online_host = HostView::from_config(crate::remote::config::HostConfig {
            id: "h-on".to_owned(),
            name: "ubuntu-dev".to_owned(),
            address: "10.0.0.2".to_owned(),
            user: None,
            port: None,
            command: None,
            ssh_compression: None,
        });
        online_host.state = HostState::Connected;

        let mut offline_host = HostView::from_config(crate::remote::config::HostConfig {
            id: "h-off".to_owned(),
            name: "gpu-box".to_owned(),
            address: "10.0.0.3".to_owned(),
            user: None,
            port: None,
            command: None,
            ssh_compression: None,
        });
        offline_host.state = HostState::Stopped;
        state.hosts = vec![online_host, offline_host];

        state.recent_projects = vec!["/local/open".to_owned(), "/local/old".to_owned()];
        state
            .remote_recent_projects
            .insert("h-on".to_owned(), vec!["/remote/a".to_owned()]);
        state
            .remote_recent_projects
            .insert("h-off".to_owned(), vec!["/remote/gpu".to_owned()]);
        state.record_recent_touch("h-on", "/remote/a");

        // `/local/open` has a live session so it must be excluded from unified history.
        let mut live = sample_info();
        live.foreground.as_mut().unwrap().cwd = "/local/open".to_owned();
        state.sessions = vec![live];

        let unified = unified_recent_projects(&state);
        assert_eq!(unified.len(), 3);
        assert_eq!(unified[0].host_id, "h-on");
        assert_eq!(unified[0].path, "/remote/a");
        assert!(unified[0].host_online);
        assert!(!unified[0].is_local);

        let local_item = unified.iter().find(|u| u.is_local).unwrap();
        assert_eq!(local_item.path, "/local/old");
        assert_eq!(local_item.host_name, "本机");

        let off_item = unified.iter().find(|u| u.host_id == "h-off").unwrap();
        assert!(!off_item.host_online);
        assert_eq!(off_item.host_name, "gpu-box");
    }

    #[test]
    fn session_row_populates_context_meter_and_reasoning_effort() {
        use tarmac_proto::{ContextUsage, TokenUsage};

        let mut info = sample_info();
        info.usage = Some(TokenUsage {
            provider: Provider::Codex,
            agent_session_id: "a".to_owned(),
            agent_run_id: "43".to_owned(),
            input_tokens: 1000,
            output_tokens: 100,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            total_tokens: 1100,
            scope: None,
            rate_limits: None,
            context: Some(ContextUsage {
                used_tokens: 223_000,
                limit_tokens: Some(256_000),
                used_percent: Some(87.0),
            }),
        });
        info.agent = Some(AgentView {
            provider: Provider::Codex,
            agent_session_id: "a".to_owned(),
            agent_run_id: "43".to_owned(),
            activity: Activity::Working,
            reason: None,
            turn_id: None,
            pending_tools: Vec::new(),
            model: Some("gpt-5.3-codex".to_owned()),
            reasoning_effort: Some(ReasoningEffort::XHigh),
        });
        let row = session_row(&info, true);
        assert_eq!(row.context_percent, Some(87));
        assert_eq!(row.context_label.as_deref(), Some("Ctx 87%"));
        assert!(row.context_danger);
        assert_eq!(row.reasoning_effort, Some(ReasoningEffort::XHigh));
        assert_eq!(row.model.as_deref(), Some("gpt-5.3-codex"));
    }
}
