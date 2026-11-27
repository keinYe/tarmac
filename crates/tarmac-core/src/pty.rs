//! Cross-platform PTY hosting via `portable-pty` (ConPTY on Windows, openpty on POSIX).

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tarmac_sys::process::{CLOSE_KILLS_TREE, kill_tree};
use tokio::sync::{mpsc, oneshot};

pub const READ_CHUNK_BYTES: usize = 64 * 1024;
const OUTPUT_CHANNEL_CAP: usize = 256;

#[derive(Debug)]
pub struct SpawnedPty {
    pub handle: PtyHandle,
    pub pid: u32,
    pub output: mpsc::Receiver<Vec<u8>>,
    pub exit: oneshot::Receiver<Option<i32>>,
}

#[derive(Clone)]
pub struct PtyHandle {
    pid: u32,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    child: Arc<Mutex<Option<Box<dyn Child + Send + Sync>>>>,
}

impl std::fmt::Debug for PtyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtyHandle").field("pid", &self.pid).finish()
    }
}

impl PtyHandle {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn write(&self, data: &[u8]) -> io::Result<()> {
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(writer) = guard.as_mut() else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pty closed"));
        };
        writer.write_all(data)?;
        writer.flush()
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let guard = self.master.lock().unwrap_or_else(|e| e.into_inner());
        let Some(master) = guard.as_ref() else {
            return Err("pty closed".to_owned());
        };
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| e.to_string())
    }

    /// Releases the master/writer handles off the caller's thread (calling `ClosePseudoConsole` on
    /// Windows) so the reader thread can drain any remaining output until EOF without deadlocking.
    pub fn close_master(&self) {
        let master = self.master.lock().unwrap_or_else(|e| e.into_inner()).take();
        let writer = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        if master.is_some() || writer.is_some() {
            thread::spawn(move || {
                drop(writer);
                drop(master);
            });
        }
    }

    /// Terminates the child process (and its process tree on platforms where closing the root
    /// process does not signal descendants). Does not fail if already exited.
    pub fn kill(&self) {
        if CLOSE_KILLS_TREE {
            kill_tree(self.pid);
        }
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = child.as_mut() {
            let _ = child.kill();
        }
    }

    /// Forcefully kills the root process and any remaining descendants. Enumerates and terminates
    /// the tree before falling back to `child.kill()` so parent links remain intact during walk.
    pub fn kill_tree(&self) {
        kill_tree(self.pid);
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = child.as_mut() {
            let _ = child.kill();
        }
    }
}

/// Spawns `command` with `args` in `cwd` under a fresh PTY with exact environment `env`.
pub fn spawn_pty(
    command: &str,
    args: &[String],
    cwd: &Path,
    cols: u16,
    rows: u16,
    env: &BTreeMap<String, String>,
) -> Result<SpawnedPty, String> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| e.to_string())?;

    let mut builder = CommandBuilder::new(command);
    builder.args(args);
    builder.cwd(cwd);
    builder.env_clear();
    for (key, value) in env {
        builder.env(key, value);
    }

    let child = pair
        .slave
        .spawn_command(builder)
        .map_err(|e| e.to_string())?;
    // Drop slave immediately so the master reader observes EOF once the child exits.
    drop(pair.slave);

    let pid = child.process_id().unwrap_or(0);
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let writer = pair.master.take_writer().map_err(|e| e.to_string())?;

    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(OUTPUT_CHANNEL_CAP);
    let (exit_tx, exit_rx) = oneshot::channel::<Option<i32>>();
    let child_arc: Arc<Mutex<Option<Box<dyn Child + Send + Sync>>>> =
        Arc::new(Mutex::new(Some(child)));
    let waiter_child = Arc::clone(&child_arc);

    thread::spawn(move || {
        let mut buf = vec![0u8; READ_CHUNK_BYTES];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        drop(out_tx);
    });

    thread::spawn(move || {
        let code = loop {
            let status = {
                let mut guard = waiter_child.lock().unwrap_or_else(|e| e.into_inner());
                let Some(child) = guard.as_mut() else {
                    break None;
                };
                child.try_wait()
            };
            match status {
                Ok(Some(status)) => break Some(status.exit_code() as i32),
                Ok(None) => thread::sleep(std::time::Duration::from_millis(20)),
                Err(_) => break None,
            }
        };
        let _ = exit_tx.send(code);
    });

    Ok(SpawnedPty {
        handle: PtyHandle {
            pid,
            master: Arc::new(Mutex::new(Some(pair.master))),
            writer: Arc::new(Mutex::new(Some(writer))),
            child: child_arc,
        },
        pid,
        output: out_rx,
        exit: exit_rx,
    })
}
