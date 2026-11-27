//! Diagnostic daemon log (`<data_dir>/daemon.log`, rotated at 1 MiB to `daemon.log.1`).
//! Never records terminal output, hook payloads or user input text.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tarmac_sys::files;

use crate::time::iso_now;

const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug)]
pub struct DaemonLog {
    file: PathBuf,
    backup: PathBuf,
    lock: Mutex<()>,
}

impl DaemonLog {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            file: data_dir.join("daemon.log"),
            backup: data_dir.join("daemon.log.1"),
            lock: Mutex::new(()),
        }
    }

    pub fn write(&self, message: &str) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.write_inner(message);
    }

    fn write_inner(&self, message: &str) -> std::io::Result<()> {
        if let Ok(meta) = fs::metadata(&self.file)
            && meta.len() >= MAX_BYTES
        {
            fs::rename(&self.file, &self.backup)?;
        }
        let mut file = files::open_private_append(&self.file)?;
        let sanitized: String = message
            .chars()
            .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
            .collect();
        writeln!(file, "{} {sanitized}", iso_now())?;
        Ok(())
    }
}
