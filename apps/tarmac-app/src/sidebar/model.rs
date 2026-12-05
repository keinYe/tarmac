//! Sidebar view models (ported from `apps/desktop/src/panels.ts` & `panels.test.ts`).

use std::collections::{HashMap, HashSet};

use tarmac_proto::{Activity, Provider, SessionInfo};

use crate::remote::config::{LOCAL_HOST, remote_id, split_id};
use crate::remote::hosts::{HostState, HostView};
use crate::state::AppState;

pub const RECENT_LIMIT: usize = 10;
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarGroup {
    pub path: String,
    pub name: String,
    pub branch: String,
    pub collapsed: bool,
    pub sessions: Vec<SessionRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentProject {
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

pub fn session_row(info: &SessionInfo, active: bool) -> SessionRow {
    let provider = info.foreground.as_ref().and_then(|fg| fg.provider);
    let activity = provider.map(|p| match &info.agent {
        Some(agent) if agent.provider == p => agent.activity,
        _ => Activity::Running,
    });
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

fn build_host_section(
    host_view: Option<&HostView>,
    infos: &[SessionInfo],
    current_id: Option<&str>,
    branches: &HashMap<String, String>,
    projects: &[String],
    collapsed: &HashSet<String>,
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
        groups: model.groups,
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
    ));
    sections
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
}
