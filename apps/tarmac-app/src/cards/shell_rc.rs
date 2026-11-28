//! Shell-RC tmux guard onboarding card (`docs/app-rust-spec.md` section 10 and
//! `crates/tarmac-sys/src/shell_rc.rs`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use tarmac_agents::config::{read_existing, sha256_hex};
use tarmac_proto::{SessionInfo, ShellTakeover};
use tarmac_sys::env::home_dir;
use tarmac_sys::files::{
    create_new_private, create_private_dir_all, ensure_private_data_dir, resolves_to_itself,
    sync_directory,
};
use tarmac_sys::shell::default_shell;
use tarmac_sys::shell_rc::{Operation, RcPlan, apply_shell_rc, plan_shell_rc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRcSnapshot {
    pub target: PathBuf,
    pub before_hash: String,
    pub after_hash: String,
    pub existed_before: bool,
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ShellRcCardState {
    pub shell: String,
    pub home: Option<PathBuf>,
    pub zdotdir: Option<PathBuf>,
    pub backup_dir: PathBuf,
    pub tmux_detected: bool,
    pub plan: Option<RcPlan>,
    pub preview_open: bool,
    pub applied: Option<Vec<ShellRcSnapshot>>,
    pub dismissed: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
}

impl ShellRcCardState {
    pub fn from_app(data_dir: &Path) -> Self {
        let backup_dir = data_dir
            .parent()
            .unwrap_or(data_dir)
            .join("shell-rc-backups");
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_shell().command);
        let home = home_dir();
        let zdotdir = std::env::var_os("ZDOTDIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        Self::new(shell, home, zdotdir, backup_dir)
    }

    pub fn new(
        shell: String,
        home: Option<PathBuf>,
        zdotdir: Option<PathBuf>,
        backup_dir: PathBuf,
    ) -> Self {
        Self {
            shell,
            home,
            zdotdir,
            backup_dir,
            tmux_detected: false,
            plan: None,
            preview_open: false,
            applied: None,
            dismissed: false,
            error: None,
            notice: None,
        }
    }

    /// Recomputes cached `plan` only when tmux takeover is newly seen (avoids disk I/O during `render`).
    pub fn observe_sessions(&mut self, sessions: &[SessionInfo]) {
        let has_tmux = sessions
            .iter()
            .any(|s| s.alive && s.shell_takeover == Some(ShellTakeover::Tmux));
        if has_tmux && !self.tmux_detected && !self.dismissed {
            self.tmux_detected = true;
            self.refresh_plan();
        } else if !has_tmux && self.applied.is_none() {
            self.tmux_detected = false;
        }
    }

    pub fn should_show(&self) -> bool {
        if self.dismissed {
            return false;
        }
        self.tmux_detected || self.applied.is_some() || self.error.is_some()
    }

    pub fn has_auto_changes(&self) -> bool {
        self.plan.as_ref().is_some_and(|p| {
            p.unsupported.is_none() && p.files.iter().any(|f| !f.changes.is_empty())
        })
    }

    pub fn refresh_plan(&mut self) {
        self.error = None;
        let Some(home) = self.home.as_deref() else {
            self.plan = None;
            return;
        };
        match plan_shell_rc(
            &self.shell,
            Operation::Install,
            home,
            self.zdotdir.as_deref(),
        ) {
            Ok(plan) => self.plan = Some(plan),
            Err(err) => {
                self.plan = None;
                self.error = Some(err.to_string());
            }
        }
    }

    pub fn apply_install(&mut self) -> Result<(), String> {
        let plan = self
            .plan
            .as_ref()
            .cloned()
            .ok_or_else(|| "尚未生成 Shell 启动文件修改计划".to_owned())?;
        ensure_private_data_dir(&self.backup_dir).map_err(|e| format!("创建备份目录失败：{e}"))?;

        let pre_states: Vec<(PathBuf, String, bool)> = plan
            .files
            .iter()
            .filter(|f| !f.changes.is_empty())
            .map(|f| {
                let existed = f.target.exists();
                (f.target.clone(), f.before_hash.clone(), existed)
            })
            .collect();
        if pre_states.is_empty() {
            return Err("当前启动文件中没有可自动加固的 tmux 配置".to_owned());
        }

        let applied = apply_shell_rc(&plan, &self.backup_dir).map_err(|e| e.to_string())?;
        let mut backups = applied.backups.into_iter();
        let mut snapshots = Vec::new();
        for (target, before_hash, existed_before) in pre_states {
            let current = read_existing(&target)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "写入后目标启动文件不存在".to_owned())?;
            snapshots.push(ShellRcSnapshot {
                target,
                before_hash,
                after_hash: sha256_hex(&current.text),
                existed_before,
                backup: existed_before.then(|| backups.next()).flatten(),
            });
        }
        self.applied = Some(snapshots);
        self.preview_open = false;
        self.plan = None;
        self.error = None;
        self.notice = Some("已写入 Shell 启动文件（仅添加 # tarmac-app 标记行）".to_owned());
        Ok(())
    }

    pub fn undo(&mut self) -> Result<(), String> {
        let snapshots = self
            .applied
            .clone()
            .ok_or_else(|| "没有可撤销的修改".to_owned())?;

        for snap in &snapshots {
            let current = read_existing(&snap.target)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "启动文件已不存在，无法撤销".to_owned())?;
            if sha256_hex(&current.text) != snap.after_hash {
                return Err("启动文件已被其他程序修改，已取消撤销以避免覆盖".to_owned());
            }
            let parent = snap
                .target
                .parent()
                .ok_or_else(|| "无效的启动文件路径".to_owned())?;
            create_private_dir_all(parent).map_err(|e| e.to_string())?;
            if !resolves_to_itself(parent).map_err(|e| e.to_string())? {
                return Err("启动文件所在目录包含符号链接，已拒绝写入".to_owned());
            }
            if !snap.existed_before {
                fs::remove_file(&snap.target).map_err(|e| format!("删除新建启动文件失败：{e}"))?;
                sync_directory(parent).map_err(|e| e.to_string())?;
            } else {
                let backup = snap
                    .backup
                    .as_ref()
                    .ok_or_else(|| "缺少启动文件备份，无法安全撤销".to_owned())?;
                let original =
                    fs::read_to_string(backup).map_err(|e| format!("读取备份失败：{e}"))?;
                if sha256_hex(&original) != snap.before_hash {
                    return Err("备份校验失败，无法撤销".to_owned());
                }
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                let tmp = parent.join(format!(
                    ".tarmac-rc-undo-{}-{nanos}.tmp",
                    std::process::id()
                ));
                let res = (|| -> std::io::Result<()> {
                    let mut file = create_new_private(&tmp)?;
                    file.set_permissions(current.permissions.clone())?;
                    file.write_all(original.as_bytes())?;
                    file.sync_all()?;
                    drop(file);
                    fs::rename(&tmp, &snap.target)?;
                    sync_directory(parent)
                })();
                let _ = fs::remove_file(&tmp);
                res.map_err(|e| format!("恢复启动文件失败：{e}"))?;
            }
        }
        self.applied = None;
        self.notice = Some("已撤销 Shell 启动文件修改".to_owned());
        self.refresh_plan();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn install_writes_marker_and_undo_restores_exact_bytes() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let zshrc = home.join(".zshrc");
        let original = "export PATH=\"$HOME/bin:$PATH\"\n[ -z \"$TMUX\" ] && exec tmux\n";
        fs::write(&zshrc, original).unwrap();

        let mut card = ShellRcCardState::new(
            "/bin/zsh".to_owned(),
            Some(home),
            None,
            tmp.path().join("backups"),
        );
        card.refresh_plan();
        let plan = card.plan.as_ref().unwrap();
        assert!(plan.files.iter().any(|f| !f.changes.is_empty()));

        card.apply_install().unwrap();
        let updated = fs::read_to_string(&zshrc).unwrap();
        assert!(updated.contains("# tarmac-app"));
        assert!(card.applied.is_some());

        card.undo().unwrap();
        assert_eq!(fs::read_to_string(&zshrc).unwrap(), original);
    }

    #[test]
    fn undo_refuses_when_rc_file_modified_after_install() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let zshrc = home.join(".zshrc");
        fs::write(&zshrc, "if [ -z \"$TMUX\" ]; then tmux attach; fi\n").unwrap();

        let mut card = ShellRcCardState::new(
            "/bin/zsh".to_owned(),
            Some(home),
            None,
            tmp.path().join("backups"),
        );
        card.refresh_plan();
        card.apply_install().unwrap();

        let altered = format!("{}\n# user edit\n", fs::read_to_string(&zshrc).unwrap());
        fs::write(&zshrc, &altered).unwrap();
        assert!(card.undo().is_err());
        assert_eq!(fs::read_to_string(&zshrc).unwrap(), altered);
    }

    #[test]
    fn tmux_takeover_shows_card_even_when_only_unrecognized_lines_exist() {
        use tarmac_proto::{HistoryView, HookHealth};

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join(".zshrc"), "# bare exec\nexec tmux\n").unwrap();

        let session = SessionInfo {
            session_id: "s1".to_owned(),
            instance_id: "i1".to_owned(),
            pid: 10,
            command: "/bin/zsh".to_owned(),
            args: vec!["-l".to_owned()],
            cwd: "/tmp".to_owned(),
            cols: 80,
            rows: 24,
            alive: true,
            exit_code: None,
            error: None,
            foreground: None,
            shell_takeover: Some(ShellTakeover::Tmux),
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
        };

        let mut card = ShellRcCardState::new(
            "/bin/zsh".to_owned(),
            Some(home.clone()),
            None,
            tmp.path().join("backups"),
        );
        card.observe_sessions(std::slice::from_ref(&session));
        assert!(card.should_show());
        assert!(!card.has_auto_changes());
        let plan = card.plan.as_ref().unwrap();
        assert!(!plan.files[0].unrecognized.is_empty());

        fs::write(home.join(".zshrc"), "[ -z \"$TMUX\" ] && exec tmux\n").unwrap();
        let mut auto_card = ShellRcCardState::new(
            "/bin/zsh".to_owned(),
            Some(home),
            None,
            tmp.path().join("backups2"),
        );
        auto_card.observe_sessions(&[session]);
        assert!(auto_card.should_show());
        assert!(auto_card.has_auto_changes());
    }
}
