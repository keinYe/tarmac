use std::path::PathBuf;

use tarmac_core::{Daemon, DaemonOptions};
use tarmac_proto::{DATA_DIR_ENV, Platform, default_data_dir};
use tarmac_sys::env::{home_dir, wait_shutdown_signal};

pub fn resolve_data_dir(explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        if dir.trim().is_empty() {
            return Err("--data-dir must not be empty".to_owned());
        }
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            return Ok(path);
        }
        return std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| e.to_string());
    }
    if let Ok(env_dir) = std::env::var(DATA_DIR_ENV)
        && !env_dir.trim().is_empty()
    {
        let path = PathBuf::from(env_dir);
        if path.is_absolute() {
            return Ok(path);
        }
        return std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| e.to_string());
    }
    let home = home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = default_data_dir(Platform::current(), |k| std::env::var(k).ok(), &home);
    Ok(PathBuf::from(dir))
}

pub fn run(args: &[String]) -> Result<(), String> {
    let mut explicit_dir: Option<&str> = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--data-dir" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--data-dir needs a value".to_owned())?;
                if explicit_dir.is_some() {
                    return Err("--data-dir given more than once".to_owned());
                }
                explicit_dir = Some(value);
            }
            other => return Err(format!("unexpected argument: {other}")),
        }
        idx += 1;
    }

    let data_dir = resolve_data_dir(explicit_dir)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    rt.block_on(async move {
        let daemon = Daemon::new(&data_dir, DaemonOptions::default())?;
        daemon.start().await?;
        tokio::select! {
            _ = wait_shutdown_signal() => {
                daemon.stop().await;
            }
            _ = daemon.wait_stopped() => {}
        }
        Ok(())
    })
}
