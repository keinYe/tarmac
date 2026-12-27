use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use tarmac_proto::{DATA_DIR_ENV, PROTOCOL_VERSION, Platform, default_data_dir, endpoint_path};
use tarmac_sys::env::{current_user, home_dir, hostname};
use tarmac_sys::files::ensure_private_data_dir;
use tarmac_sys::process::spawn_detached;
use tarmac_sys::shell::{ShellCommand, default_shell};
use tarmac_sys::transport::connect;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::sleep;

#[derive(Serialize)]
struct ShellJson {
    command: String,
    args: Vec<String>,
}

impl From<ShellCommand> for ShellJson {
    fn from(s: ShellCommand) -> Self {
        Self {
            command: s.command,
            args: s.args,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BridgeHeader {
    tarmac_bridge: u32,
    version: &'static str,
    protocol: u64,
    daemon: &'static str,
    shell: ShellJson,
    home: String,
    hostname: String,
}

fn filtered_daemon_env() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(k, _)| !k.starts_with("TARMAC_") && !k.starts_with("SSH_"))
        .collect()
}

pub fn run(args: &[String]) -> Result<(), String> {
    if Platform::current() == Platform::Windows {
        return Err("tarmac bridge runs only on Linux or macOS".to_owned());
    }

    let mut explicit_dir: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--data-dir needs a value".to_owned())?;
                if explicit_dir.is_some() {
                    return Err("--data-dir given more than once".to_owned());
                }
                explicit_dir = Some(value);
            }
            other => return Err(format!("unexpected bridge argument: {other}")),
        }
        i += 1;
    }

    let home = home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let data_dir = match explicit_dir {
        Some(dir) => {
            if !Path::new(dir).is_absolute() {
                return Err("--data-dir must be an absolute directory".to_owned());
            }
            PathBuf::from(dir)
        }
        None => {
            let env_dir = std::env::var(DATA_DIR_ENV)
                .ok()
                .filter(|v| !v.trim().is_empty());
            match env_dir {
                Some(dir) => {
                    if !Path::new(&dir).is_absolute() {
                        return Err("TARMAC_DATA_DIR must be an absolute directory".to_owned());
                    }
                    PathBuf::from(dir)
                }
                None => PathBuf::from(default_data_dir(
                    Platform::current(),
                    |k| std::env::var(k).ok(),
                    &home,
                )),
            }
        }
    };

    let endpoint = endpoint_path(
        &data_dir.to_string_lossy(),
        Platform::current(),
        &current_user(),
    )
    .map_err(|e| e.to_string())?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    let result = rt.block_on(async move {
        let mut daemon_state = "running";
        let stream = match connect(&endpoint).await {
            Ok(s) => s,
            Err(_) => {
                ensure_private_data_dir(&data_dir).map_err(|e| e.to_string())?;
                let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                let data_str = data_dir.to_string_lossy().into_owned();
                let env_pairs = filtered_daemon_env();
                spawn_detached(
                    &exe,
                    &["daemon", "--data-dir", &data_str],
                    &data_dir,
                    &env_pairs,
                )
                .map_err(|e| e.to_string())?;
                daemon_state = "started";

                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match connect(&endpoint).await {
                        Ok(s) => break s,
                        Err(_) if Instant::now() < deadline => {
                            sleep(Duration::from_millis(25)).await;
                        }
                        Err(_) => return Err("daemon did not start".to_owned()),
                    }
                }
            }
        };

        let header = BridgeHeader {
            tarmac_bridge: 1,
            version: env!("CARGO_PKG_VERSION"),
            protocol: PROTOCOL_VERSION,
            daemon: daemon_state,
            shell: default_shell().into(),
            home,
            hostname: hostname(),
        };
        let header_line = serde_json::to_string(&header).map_err(|e| e.to_string())?;
        {
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "{header_line}").map_err(|e| e.to_string())?;
            stdout.flush().map_err(|e| e.to_string())?;
        }

        let (mut sock_read, mut sock_write) = tokio::io::split(stream);
        let mut stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();

        let to_socket = tokio::spawn(async move {
            let mut buf = [0u8; 64 * 1024];
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        let _ = sock_write.shutdown().await;
                        break;
                    }
                    Ok(n) => {
                        if sock_write.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        if sock_write.flush().await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let from_socket = tokio::spawn(async move {
            let mut buf = [0u8; 64 * 1024];
            loop {
                match sock_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if stdout.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        if stdout.flush().await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let _ = from_socket.await;
        to_socket.abort();
        Ok(())
    });
    // Aborting `to_socket` does not end a read of stdin already waiting on its own thread, and
    // dropping the runtime would wait for it: the bridge would outlive the daemon until the next
    // byte arrived from the App.
    rt.shutdown_background();
    result
}
