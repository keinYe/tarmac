use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use tarmac_agents::config::{Operation as HookOp, Plan as HookPlan};
use tarmac_agents::{agent, kimi};
use tarmac_proto::{Platform, Provider, default_data_dir};
use tarmac_sys::env::home_dir;
use tarmac_sys::files::ensure_private_data_dir;
use tarmac_sys::shell_rc::{Operation as RcOp, RcPlan, apply_shell_rc, plan_shell_rc};

fn option<'a>(args: &'a [String], flag: &str) -> Result<Option<&'a str>, String> {
    let mut found: Option<&'a str> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            let val = args
                .get(i + 1)
                .ok_or_else(|| format!("{flag} needs a value"))?;
            if found.is_some() {
                return Err(format!("{flag} given more than once"));
            }
            found = Some(val.as_str());
            i += 2;
        } else {
            i += 1;
        }
    }
    Ok(found)
}

fn parse_provider(raw: Option<&str>) -> Result<Provider, String> {
    match raw {
        Some("claude") => Ok(Provider::Claude),
        Some("codex") => Ok(Provider::Codex),
        Some("kimi") => Ok(Provider::Kimi),
        Some("agy") => Ok(Provider::Agy),
        _ => Err("provider must be claude, codex, kimi or agy".to_owned()),
    }
}

fn default_backup_dir() -> PathBuf {
    let home = home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = default_data_dir(Platform::current(), |k| std::env::var(k).ok(), &home);
    PathBuf::from(base).join("hook-config-backups")
}

#[derive(Serialize)]
struct ApplyJson {
    target: PathBuf,
    changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<PathBuf>,
}

#[derive(Serialize)]
struct RcApplyJson {
    changed: Vec<PathBuf>,
    backups: Vec<PathBuf>,
}

pub fn run_config(args: &[String]) -> Result<(), String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err("config requires snippet, plan, install or uninstall".to_owned());
    };
    match sub.as_str() {
        "snippet" => {
            if option(rest, "--provider")? != Some("kimi") {
                return Err("config snippet supports --provider kimi".to_owned());
            }
            let cmd = option(rest, "--command")?.unwrap_or("");
            let text = kimi::config_snippet(cmd).map_err(|e| e.to_string())?;
            print!("{text}");
            Ok(())
        }
        "plan" => {
            let dir = option(rest, "--dir")?.ok_or_else(|| {
                "--dir is required; no user configuration is selected by default".to_owned()
            })?;
            let op = match option(rest, "--operation")?.unwrap_or("install") {
                "install" => HookOp::Install,
                "uninstall" => HookOp::Uninstall,
                _ => return Err("operation must be install or uninstall".to_owned()),
            };
            let provider = parse_provider(option(rest, "--provider")?)?;
            if provider == Provider::Kimi {
                return Err("Kimi uses explicit TOML hooks; see docs/app-hooks-usage.md".to_owned());
            }
            let command = option(rest, "--command")?;
            let hooks = agent(provider)
                .hooks()
                .ok_or_else(|| "provider has no JSON hook config".to_owned())?;
            let plan = hooks
                .plan(Path::new(dir), op, command)
                .map_err(|e| e.to_string())?;
            let json = serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?;
            println!("{json}");
            Ok(())
        }
        "install" | "uninstall" => {
            let filename = option(rest, "--plan")?.ok_or_else(|| {
                "--plan is required; inspect config plan before applying it".to_owned()
            })?;
            let raw = fs::read_to_string(filename).map_err(|e| e.to_string())?;
            let plan: HookPlan = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            let expected = if sub == "install" {
                HookOp::Install
            } else {
                HookOp::Uninstall
            };
            if plan.operation != expected {
                return Err("plan operation does not match command".to_owned());
            }
            let backup_dir = match option(rest, "--backup-dir")? {
                Some(dir) => {
                    if !Path::new(dir).is_absolute() {
                        return Err("--backup-dir must be an absolute directory".to_owned());
                    }
                    PathBuf::from(dir)
                }
                None => default_backup_dir(),
            };
            ensure_private_data_dir(&backup_dir).map_err(|e| e.to_string())?;
            let hooks = agent(plan.provider)
                .hooks()
                .ok_or_else(|| "provider has no JSON hook config".to_owned())?;
            let applied = hooks.apply(&plan, &backup_dir).map_err(|e| e.to_string())?;
            let json = serde_json::to_string(&ApplyJson {
                target: applied.target,
                changed: applied.changed,
                backup: applied.backup,
            })
            .map_err(|e| e.to_string())?;
            println!("{json}");
            Ok(())
        }
        _ => Err("config subcommand must be snippet, plan, install or uninstall".to_owned()),
    }
}

pub fn run_shell_rc(args: &[String]) -> Result<(), String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err("shell-rc requires plan, install or uninstall".to_owned());
    };
    match sub.as_str() {
        "plan" => {
            let op = match option(rest, "--operation")?.unwrap_or("install") {
                "install" => RcOp::Install,
                "uninstall" => RcOp::Uninstall,
                _ => return Err("operation must be install or uninstall".to_owned()),
            };
            let shell = option(rest, "--shell")?
                .map(str::to_owned)
                .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.is_empty()))
                .unwrap_or_else(|| "/bin/sh".to_owned());
            let home = home_dir().ok_or_else(|| "HOME directory is not set".to_owned())?;
            let zdotdir = std::env::var_os("ZDOTDIR")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute());
            let plan =
                plan_shell_rc(&shell, op, &home, zdotdir.as_deref()).map_err(|e| e.to_string())?;
            let json = serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?;
            println!("{json}");
            Ok(())
        }
        "install" | "uninstall" => {
            let filename = option(rest, "--plan")?;
            let backups = option(rest, "--backup-dir")?;
            let (Some(filename), Some(backups)) = (filename, backups) else {
                return Err("--plan and --backup-dir are required; inspect shell-rc plan before applying it".to_owned());
            };
            if !Path::new(backups).is_absolute() {
                return Err("--backup-dir must be an absolute directory".to_owned());
            }
            let raw = fs::read_to_string(filename).map_err(|e| e.to_string())?;
            let plan: RcPlan = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            let expected = if sub == "install" {
                RcOp::Install
            } else {
                RcOp::Uninstall
            };
            if plan.operation != expected {
                return Err("plan operation does not match command".to_owned());
            }
            let applied = apply_shell_rc(&plan, Path::new(backups)).map_err(|e| e.to_string())?;
            let json = serde_json::to_string(&RcApplyJson {
                changed: applied.changed,
                backups: applied.backups,
            })
            .map_err(|e| e.to_string())?;
            println!("{json}");
            Ok(())
        }
        _ => Err("shell-rc subcommand must be plan, install or uninstall".to_owned()),
    }
}
