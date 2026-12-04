//! Hooks config onboarding, upgrade, backup, SHA-256 tamper protection, and undo
//! (`docs/app-rust-spec.md` section 10 and `apps/desktop/src/hooks.ts`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use tarmac_agents::agy::AgyStatusLine;
use tarmac_agents::config::{
    Action, ConfigError, HookConfig, Operation, Plan, read_existing, sha256_hex,
};
use tarmac_agents::{AgentEnv, agent};
use tarmac_proto::Provider;
use tarmac_sys::env::home_dir;
use tarmac_sys::files::{
    create_new_private, create_private_dir_all, ensure_private_data_dir, resolves_to_itself,
    sync_directory,
};

/// One onboarding card: an agent's hooks, or Antigravity's statusLine forwarding, which follows
/// its hooks (docs/app-hooks-usage.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookProvider {
    Claude,
    Kimi,
    Agy,
    AgyStatusLine,
}

impl HookProvider {
    pub fn from_provider(provider: Provider) -> Option<Self> {
        match provider {
            Provider::Claude => Some(Self::Claude),
            Provider::Kimi => Some(Self::Kimi),
            Provider::Agy => Some(Self::Agy),
            Provider::Codex => None,
        }
    }

    pub fn to_provider(self) -> Provider {
        match self {
            Self::Claude => Provider::Claude,
            Self::Kimi => Provider::Kimi,
            Self::Agy | Self::AgyStatusLine => Provider::Agy,
        }
    }

    /// The card [`Self::from_provider`] gives for the same agent.
    pub fn base(self) -> Self {
        match self {
            Self::AgyStatusLine => Self::Agy,
            other => other,
        }
    }

    /// The card offered once this one has nothing to do.
    pub fn followup(self) -> Option<Self> {
        (self == Self::Agy).then_some(Self::AgyStatusLine)
    }

    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Kimi => "kimi",
            Self::Agy | Self::AgyStatusLine => "agy",
        }
    }

    /// Names this card's dismissal and backup directory.
    fn key(self) -> &'static str {
        match self {
            Self::AgyStatusLine => "agy-statusline",
            other => other.cli_name(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Kimi => "Kimi",
            Self::Agy | Self::AgyStatusLine => "Antigravity",
        }
    }

    /// What the card configures, for its title.
    pub fn subject(self) -> &'static str {
        match self {
            Self::AgyStatusLine => "statusLine",
            _ => "Hooks",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::AgyStatusLine => {
                "将 statusLine 转发给 Tarmac 以显示额度；原有状态栏命令经 --forward 保留输出。命令带 # tarmac-app 标记；写入前会先展示将改动的路径与条目，并保留原文件备份。"
            }
            _ => {
                "安装带 # tarmac-app 标记的本地 hook，以显示精确状态、工具审批提醒与输入历史；写入前会先展示将改动的路径与条目，并保留原文件备份。"
            }
        }
    }

    pub fn dismiss_key(self) -> String {
        format!("hooks:{}", self.key())
    }

    fn config(self) -> Option<&'static dyn HookConfig> {
        match self {
            Self::AgyStatusLine => Some(&AgyStatusLine),
            other => agent(other.to_provider()).hooks(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookStatus {
    Missing,
    Stale,
    Current,
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookPlanView {
    pub provider: HookProvider,
    pub plan: Plan,
    pub requires_agent_trust: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookApplied {
    pub provider: HookProvider,
    pub target: PathBuf,
    pub before_hash: Option<String>,
    pub after_hash: String,
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct HookInstaller {
    cli_path: Option<PathBuf>,
    backup_root: PathBuf,
    env: AgentEnv,
}

impl HookInstaller {
    pub fn new(cli_path: Option<PathBuf>, backup_root: PathBuf, env: AgentEnv) -> Self {
        Self {
            cli_path,
            backup_root,
            env,
        }
    }

    pub fn from_app(data_dir: &Path) -> Self {
        let explicit = std::env::var("TARMAC_PACKAGED_CLI").ok();
        let current_exe = std::env::current_exe().ok();
        let cli_path = Self::resolve_packaged_cli(explicit.as_deref(), current_exe.as_deref());
        let backup_root = data_dir
            .parent()
            .unwrap_or(data_dir)
            .join("hook-config-backups");
        let home = home_dir().unwrap_or_else(|| data_dir.to_path_buf());
        let cwd = std::env::current_dir().unwrap_or_else(|_| home.clone());
        let mut env = AgentEnv::new(home, cwd);
        for (k, v) in std::env::vars() {
            env.vars.insert(k, v);
        }
        Self::new(cli_path, backup_root, env)
    }

    /// Resolves the packaged `tarmac` binary for hooks config; dev Cargo builds return `None`
    /// unless `TARMAC_PACKAGED_CLI` is explicitly set so development runs never rewrite real agent configs.
    pub fn resolve_packaged_cli(
        explicit: Option<&str>,
        current_exe: Option<&Path>,
    ) -> Option<PathBuf> {
        if let Some(raw) = explicit {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let p = PathBuf::from(trimmed);
            return p.is_file().then_some(p);
        }
        let exe = current_exe?;
        let dir = exe.parent()?;
        if is_cargo_target_dir(dir) {
            return None;
        }
        for name in ["tarmac", "tarmac.exe"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    pub fn backup_dir(&self, provider: HookProvider) -> PathBuf {
        self.backup_root.join(provider.key())
    }

    pub fn command_for(&self, provider: HookProvider) -> Option<String> {
        let cli = self.cli_path.as_ref()?;
        let path_str = cli.to_string_lossy();
        let quoted = if path_str.contains(' ') {
            format!("\"{path_str}\"")
        } else {
            path_str.into_owned()
        };
        let subcommand = match provider {
            HookProvider::AgyStatusLine => "statusline",
            _ => "hook",
        };
        Some(format!("{quoted} {subcommand} {}", provider.cli_name()))
    }

    pub fn inspect_status(&self, provider: HookProvider) -> HookStatus {
        let Some(cmd) = self.command_for(provider) else {
            return HookStatus::Unavailable(
                "仅打包安装版支持写入本机 hooks 配置（可用 TARMAC_PACKAGED_CLI 指定 CLI）"
                    .to_owned(),
            );
        };
        let Some(hooks) = provider.config() else {
            return HookStatus::Unavailable("当前 agent 不支持自动配置 hooks".to_owned());
        };
        let dir = hooks.directory(&self.env);
        let plan = match hooks.plan(&dir, Operation::Install, Some(&cmd)) {
            Ok(plan) => plan,
            Err(ConfigError::Missing) => {
                return match provider {
                    HookProvider::Kimi => HookStatus::Unavailable(
                        "未找到 config.toml；Tarmac 不会新建 Kimi 配置文件".into(),
                    ),
                    HookProvider::AgyStatusLine => HookStatus::Unavailable(
                        "未找到 settings.json；Tarmac 不会新建 Antigravity 配置文件".into(),
                    ),
                    _ => HookStatus::Missing,
                };
            }
            Err(err) => return HookStatus::Unavailable(err.to_string()),
        };

        // Current when installing again would remove and re-add exactly the same entries.
        let entries = |action: Action| {
            let mut entries: Vec<(&str, &str)> = plan
                .changes
                .iter()
                .filter(|c| c.action == action)
                .map(|c| (c.event.as_str(), c.command.as_str()))
                .collect();
            entries.sort_unstable();
            entries
        };
        let removed = entries(Action::Remove);
        if removed.is_empty() {
            HookStatus::Missing
        } else if removed == entries(Action::Add) {
            HookStatus::Current
        } else {
            HookStatus::Stale
        }
    }

    /// The card for an agent's session: its hooks, then the card that follows them, skipping
    /// dismissed ones. The first with something to install or upgrade wins; otherwise the first
    /// not dismissed, whose card stays hidden.
    pub fn card_for(
        &self,
        provider: HookProvider,
        dismissed: impl Fn(HookProvider) -> bool,
    ) -> Option<(HookProvider, HookStatus)> {
        let mut fallback = None;
        for card in [Some(provider), provider.followup()].into_iter().flatten() {
            if dismissed(card) {
                continue;
            }
            let status = self.inspect_status(card);
            if matches!(status, HookStatus::Missing | HookStatus::Stale) {
                return Some((card, status));
            }
            fallback.get_or_insert((card, status));
        }
        fallback
    }

    pub fn plan_install(&self, provider: HookProvider) -> Result<HookPlanView, String> {
        let cmd = self
            .command_for(provider)
            .ok_or_else(|| "仅打包安装版支持自动写入本机 hooks 配置".to_owned())?;
        let hooks = provider
            .config()
            .ok_or_else(|| "当前 agent 不支持自动配置 hooks".to_owned())?;
        let dir = hooks.directory(&self.env);
        let plan = hooks
            .plan(&dir, Operation::Install, Some(&cmd))
            .map_err(|e| e.to_string())?;
        Ok(HookPlanView {
            provider,
            requires_agent_trust: plan.requires_agent_trust,
            plan,
        })
    }

    pub fn apply(&self, preview: &HookPlanView) -> Result<HookApplied, String> {
        let hooks = preview
            .provider
            .config()
            .ok_or_else(|| "当前 agent 不支持自动配置 hooks".to_owned())?;
        let backup_dir = self.backup_dir(preview.provider);
        ensure_private_data_dir(&backup_dir).map_err(|e| format!("创建备份目录失败：{e}"))?;
        let applied = hooks
            .apply(&preview.plan, &backup_dir)
            .map_err(|e| e.to_string())?;
        let existing = read_existing(&applied.target)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "写入后未找到目标配置文件".to_owned())?;
        let after_hash = sha256_hex(&existing.text);
        Ok(HookApplied {
            provider: preview.provider,
            target: applied.target,
            before_hash: preview.plan.before_hash.clone(),
            after_hash,
            backup: applied.backup,
        })
    }

    pub fn undo(&self, applied: &HookApplied) -> Result<(), String> {
        let current = read_existing(&applied.target)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "目标配置文件已不存在，无法撤销".to_owned())?;
        if sha256_hex(&current.text) != applied.after_hash {
            return Err("配置文件在安装后已被其他程序修改，已取消撤销以避免覆盖".to_owned());
        }
        let parent = applied
            .target
            .parent()
            .ok_or_else(|| "无效的配置文件路径".to_owned())?;
        create_private_dir_all(parent).map_err(|e| e.to_string())?;
        if !resolves_to_itself(parent).map_err(|e| e.to_string())? {
            return Err("配置目录包含符号链接，已拒绝写入".to_owned());
        }
        match (&applied.before_hash, &applied.backup) {
            (None, None) => {
                fs::remove_file(&applied.target)
                    .map_err(|e| format!("移除新建配置文件失败：{e}"))?;
                sync_directory(parent).map_err(|e| e.to_string())?;
                Ok(())
            }
            (Some(expected_hash), Some(backup_path)) => {
                let original = fs::read_to_string(backup_path)
                    .map_err(|e| format!("读取备份文件失败：{e}"))?;
                if sha256_hex(&original) != *expected_hash {
                    return Err("备份文件校验失败，无法撤销".to_owned());
                }
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                let tmp = parent.join(format!(".tarmac-undo-{}-{nanos}.tmp", std::process::id()));
                let res = (|| -> std::io::Result<()> {
                    let mut file = create_new_private(&tmp)?;
                    file.set_permissions(current.permissions.clone())?;
                    file.write_all(original.as_bytes())?;
                    file.sync_all()?;
                    drop(file);
                    fs::rename(&tmp, &applied.target)?;
                    sync_directory(parent)
                })();
                let _ = fs::remove_file(&tmp);
                res.map_err(|e| format!("恢复备份失败：{e}"))
            }
            _ => Err("缺少备份信息，无法安全撤销".to_owned()),
        }
    }
}

fn is_cargo_target_dir(dir: &Path) -> bool {
    let comps: Vec<String> = dir
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    comps
        .windows(2)
        .any(|w| w[0] == "target" && matches!(w[1].as_str(), "debug" | "release"))
        || comps
            .windows(3)
            .any(|w| w[0] == "target" && matches!(w[2].as_str(), "debug" | "release"))
}

#[derive(Debug, Clone, Default)]
pub struct HooksCardState {
    pub provider: Option<HookProvider>,
    pub status: Option<HookStatus>,
    pub preview: Option<HookPlanView>,
    pub applied: Option<HookApplied>,
    pub error: Option<String>,
    pub notice: Option<String>,
}

impl HooksCardState {
    pub fn reset_interaction(&mut self) {
        self.preview = None;
        self.error = None;
        self.notice = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn test_env(home: &Path) -> AgentEnv {
        AgentEnv {
            home: home.to_path_buf(),
            cwd: home.to_path_buf(),
            vars: BTreeMap::new(),
        }
    }

    #[test]
    fn resolves_cli_only_outside_cargo_target_unless_explicitly_overridden() {
        let tmp = tempdir().unwrap();
        let pkg_dir = tmp.path().join("bundle");
        fs::create_dir_all(&pkg_dir).unwrap();
        let pkg_app = pkg_dir.join("tarmac-app");
        let pkg_cli = pkg_dir.join("tarmac");
        fs::write(&pkg_app, b"").unwrap();
        fs::write(&pkg_cli, b"").unwrap();

        assert_eq!(
            HookInstaller::resolve_packaged_cli(None, Some(&pkg_app)),
            Some(pkg_cli.clone())
        );

        let cargo_dir = tmp.path().join("target").join("debug");
        fs::create_dir_all(&cargo_dir).unwrap();
        let dev_app = cargo_dir.join("tarmac-app");
        let dev_cli = cargo_dir.join("tarmac");
        fs::write(&dev_app, b"").unwrap();
        fs::write(&dev_cli, b"").unwrap();

        assert_eq!(
            HookInstaller::resolve_packaged_cli(None, Some(&dev_app)),
            None
        );
        assert_eq!(
            HookInstaller::resolve_packaged_cli(Some(""), Some(&pkg_app)),
            None
        );
        assert_eq!(
            HookInstaller::resolve_packaged_cli(Some(pkg_cli.to_str().unwrap()), Some(&dev_app)),
            Some(pkg_cli)
        );
    }

    #[test]
    fn unavailable_when_no_packaged_cli_and_never_touches_config() {
        let tmp = tempdir().unwrap();
        let installer = HookInstaller::new(None, tmp.path().join("backups"), test_env(tmp.path()));
        assert!(matches!(
            installer.inspect_status(HookProvider::Claude),
            HookStatus::Unavailable(_)
        ));
        assert!(installer.plan_install(HookProvider::Claude).is_err());
        assert!(!tmp.path().join(".claude/settings.json").exists());
    }

    #[test]
    fn installs_fresh_claude_hooks_and_undo_deletes_created_file() {
        let tmp = tempdir().unwrap();
        let cli = tmp.path().join("tarmac");
        fs::write(&cli, b"bin").unwrap();
        let installer =
            HookInstaller::new(Some(cli), tmp.path().join("backups"), test_env(tmp.path()));

        assert_eq!(
            installer.inspect_status(HookProvider::Claude),
            HookStatus::Missing
        );
        let plan = installer.plan_install(HookProvider::Claude).unwrap();
        assert!(plan.plan.before_hash.is_none());
        let applied = installer.apply(&plan).unwrap();
        assert!(applied.target.exists());
        assert_eq!(
            installer.inspect_status(HookProvider::Claude),
            HookStatus::Current
        );

        installer.undo(&applied).unwrap();
        assert!(!applied.target.exists());
        assert_eq!(
            installer.inspect_status(HookProvider::Claude),
            HookStatus::Missing
        );
    }

    #[test]
    fn upgrades_stale_hooks_with_backup_and_undo_restores_exact_bytes() {
        let tmp = tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let original = "{\n  \"theme\": \"dark\",\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"/old/tarmac hook claude # tarmac-app\"\n          }\n        ]\n      }\n    ]\n  }\n}\n";
        let settings = claude_dir.join("settings.json");
        fs::write(&settings, original).unwrap();

        let cli = tmp.path().join("new").join("tarmac");
        fs::create_dir_all(cli.parent().unwrap()).unwrap();
        fs::write(&cli, b"bin").unwrap();
        let installer =
            HookInstaller::new(Some(cli), tmp.path().join("backups"), test_env(tmp.path()));

        assert_eq!(
            installer.inspect_status(HookProvider::Claude),
            HookStatus::Stale
        );
        let plan = installer.plan_install(HookProvider::Claude).unwrap();
        assert!(!plan.requires_agent_trust);
        let applied = installer.apply(&plan).unwrap();
        assert!(applied.backup.as_ref().is_some_and(|p| p.exists()));
        assert_eq!(
            installer.inspect_status(HookProvider::Claude),
            HookStatus::Current
        );

        let updated = fs::read_to_string(&settings).unwrap();
        assert!(updated.contains("\"theme\": \"dark\""));
        assert!(!updated.contains("/old/tarmac"));

        installer.undo(&applied).unwrap();
        assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    }

    #[test]
    fn agy_statusline_card_follows_its_hooks_and_undo_restores_the_settings() {
        let tmp = tempdir().unwrap();
        let cli = tmp.path().join("tarmac");
        fs::write(&cli, b"bin").unwrap();
        let installer = HookInstaller::new(
            Some(cli.clone()),
            tmp.path().join("backups"),
            test_env(tmp.path()),
        );
        let none = |_: HookProvider| false;
        let base = format!("{} statusline agy", cli.display());
        assert_eq!(
            installer.command_for(HookProvider::AgyStatusLine),
            Some(base.clone())
        );
        assert_ne!(
            HookProvider::AgyStatusLine.dismiss_key(),
            HookProvider::Agy.dismiss_key()
        );
        assert_ne!(
            installer.backup_dir(HookProvider::AgyStatusLine),
            installer.backup_dir(HookProvider::Agy)
        );

        // Hooks come first.
        assert_eq!(
            installer.card_for(HookProvider::Agy, none),
            Some((HookProvider::Agy, HookStatus::Missing))
        );
        let hooks = installer.plan_install(HookProvider::Agy).unwrap();
        installer.apply(&hooks).unwrap();

        // Without settings.json the statusLine card has nothing it may do.
        assert!(matches!(
            installer.inspect_status(HookProvider::AgyStatusLine),
            HookStatus::Unavailable(_)
        ));
        assert_eq!(
            installer.card_for(HookProvider::Agy, none),
            Some((HookProvider::Agy, HookStatus::Current))
        );

        let directory = tmp.path().join(".gemini/antigravity-cli");
        fs::create_dir_all(&directory).unwrap();
        let settings = directory.join("settings.json");
        let original = "{\n  \"statusLine\": {\n    \"type\": \"command\",\n    \"command\": \"echo old\"\n  }\n}\n";
        fs::write(&settings, original).unwrap();
        assert_eq!(
            installer.card_for(HookProvider::Agy, none),
            Some((HookProvider::AgyStatusLine, HookStatus::Missing))
        );
        // Dismissing either card leaves the other.
        let statusline_dismissed = |card: HookProvider| card == HookProvider::AgyStatusLine;
        assert_eq!(
            installer.card_for(HookProvider::Agy, statusline_dismissed),
            Some((HookProvider::Agy, HookStatus::Current))
        );
        let hooks_dismissed = |card: HookProvider| card == HookProvider::Agy;
        assert_eq!(
            installer.card_for(HookProvider::Agy, hooks_dismissed),
            Some((HookProvider::AgyStatusLine, HookStatus::Missing))
        );
        assert_eq!(installer.card_for(HookProvider::Agy, |_| true), None);

        let plan = installer.plan_install(HookProvider::AgyStatusLine).unwrap();
        let applied = installer.apply(&plan).unwrap();
        assert_eq!(applied.target, settings);
        assert!(
            fs::read_to_string(&settings)
                .unwrap()
                .contains(&format!("{base} --forward 'echo old' # tarmac-app"))
        );
        assert_eq!(
            installer.inspect_status(HookProvider::AgyStatusLine),
            HookStatus::Current
        );

        // Another install path makes it stale; undo puts the exact original bytes back.
        let moved = tmp.path().join("moved").join("tarmac");
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::write(&moved, b"bin").unwrap();
        let upgraded = HookInstaller::new(
            Some(moved),
            tmp.path().join("backups"),
            test_env(tmp.path()),
        );
        assert_eq!(
            upgraded.inspect_status(HookProvider::AgyStatusLine),
            HookStatus::Stale
        );
        installer.undo(&applied).unwrap();
        assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    }

    #[test]
    fn apply_and_undo_refuse_when_target_file_changed_externally() {
        let tmp = tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings = claude_dir.join("settings.json");
        fs::write(&settings, "{\"theme\": \"light\"}\n").unwrap();

        let cli = tmp.path().join("tarmac");
        fs::write(&cli, b"bin").unwrap();
        let installer =
            HookInstaller::new(Some(cli), tmp.path().join("backups"), test_env(tmp.path()));

        let plan = installer.plan_install(HookProvider::Claude).unwrap();
        fs::write(&settings, "{\"theme\": \"edited-by-user\"}\n").unwrap();
        assert!(installer.apply(&plan).is_err());

        let fresh_plan = installer.plan_install(HookProvider::Claude).unwrap();
        let applied = installer.apply(&fresh_plan).unwrap();
        let tampered = format!(
            "{}\n// external edit\n",
            fs::read_to_string(&settings).unwrap()
        );
        fs::write(&settings, &tampered).unwrap();
        assert!(installer.undo(&applied).is_err());
        assert_eq!(fs::read_to_string(&settings).unwrap(), tampered);
    }
}
