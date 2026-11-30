//! Single-daemon data directory lease and runtime ownership marker (ported from
//! `packages/daemon/src/lease.ts` and `packages/daemon/src/runtime.ts`).
//!
//! On POSIX, a monotonic sequence of `.lease` symlinks under `<data_dir>/daemon-leases/` excludes
//! concurrent daemons (both Rust and legacy Node daemons share the same format). On Windows,
//! `LocalListener::bind` opens the named pipe with `first_pipe_instance`, so no separate file
//! lease is needed.

use std::path::Path;

use crate::Error;
#[cfg(not(unix))]
use crate::files;

/// An active data directory lease; released explicitly via [`Self::release`] or on drop.
#[derive(Debug)]
pub struct DataDirLease {
    #[cfg(unix)]
    inner: Option<unix::UnixLease>,
}

impl DataDirLease {
    pub fn release(&mut self) -> Result<(), Error> {
        #[cfg(unix)]
        if let Some(lease) = &mut self.inner {
            return lease.release();
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for DataDirLease {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

/// Claims exclusive ownership of `data_dir` and removes any stale socket left by a dead daemon.
pub async fn claim_runtime(data_dir: &Path, socket_path: &str) -> Result<DataDirLease, Error> {
    #[cfg(unix)]
    {
        unix::claim_runtime(data_dir, socket_path).await
    }
    #[cfg(not(unix))]
    {
        let _ = socket_path;
        files::ensure_private_data_dir(data_dir)?;
        Ok(DataDirLease {})
    }
}

#[cfg(all(unix, test))]
pub(crate) fn acquire_lease(data_dir: &Path) -> Result<DataDirLease, Error> {
    unix::acquire_lease(data_dir)
}

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io::{self, Write};
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use sha2::{Digest, Sha256};

    use super::DataDirLease;
    use crate::{Error, files};

    const LEASE_DIR: &str = "daemon-leases";
    const RUNTIME_MARKER: &str = "tarmac-runtime.json";
    const MAX_TICKET: u128 = 100_000_000_000_000_000_000;

    #[derive(Debug)]
    pub(super) struct UnixLease {
        directory: PathBuf,
        ticket: PathBuf,
        owner: String,
        released_target: String,
        nonce: String,
        released: bool,
    }

    impl UnixLease {
        pub(super) fn release(&mut self) -> Result<(), Error> {
            if self.released {
                return Ok(());
            }
            let current = fs::read_link(&self.ticket)?;
            if current.to_string_lossy() != self.owner {
                return Err(Error::LeaseOwnershipChanged);
            }
            let temporary = self.directory.join(format!("{}.release", self.nonce));
            let _ = fs::remove_file(&temporary);
            std::os::unix::fs::symlink(&self.released_target, &temporary)?;
            if let Err(error) = fs::rename(&temporary, &self.ticket) {
                let _ = fs::remove_file(&temporary);
                return Err(error.into());
            }
            self.released = true;
            Ok(())
        }
    }

    fn new_uuid_v4() -> Result<String, Error> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| Error::CannotVerifyProcessIdentity)?;
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Ok(format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            bytes[0],
            bytes[1],
            bytes[2],
            bytes[3],
            bytes[4],
            bytes[5],
            bytes[6],
            bytes[7],
            bytes[8],
            bytes[9],
            bytes[10],
            bytes[11],
            bytes[12],
            bytes[13],
            bytes[14],
            bytes[15],
        ))
    }

    fn is_ticket_name(name: &str) -> bool {
        name.len() == 26
            && name.ends_with(".lease")
            && name[..20].bytes().all(|b| b.is_ascii_digit())
    }

    fn parse_ticket_seq(name: &str) -> Option<u128> {
        is_ticket_name(name)
            .then(|| name[..20].parse::<u128>().ok())
            .flatten()
    }

    fn is_uuid_shape(text: &str) -> bool {
        text.len() == 36
            && text.bytes().enumerate().all(|(index, b)| match index {
                8 | 13 | 18 | 23 => b == b'-',
                _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
            })
    }

    fn is_hex64(text: &str) -> bool {
        text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// Parses `tarmac:(active|released):<pid>:<uuid>:<sha256>`.
    fn parse_target(target: &str) -> Option<(&str, u32, &str)> {
        let mut parts = target.splitn(5, ':');
        if parts.next()? != "tarmac" {
            return None;
        }
        let state = parts.next()?;
        if state != "active" && state != "released" {
            return None;
        }
        let pid_str = parts.next()?;
        if pid_str.is_empty() || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let pid = pid_str.parse::<u32>().ok()?;
        let nonce = parts.next()?;
        let hash = parts.next()?;
        if !is_uuid_shape(nonce) || !is_hex64(hash) {
            return None;
        }
        Some((state, pid, hash))
    }

    fn pid_exists(pid: u32) -> Result<bool, Error> {
        match crate::unix::kill_signal(pid, 0) {
            Ok(()) => Ok(true),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(target_os = "linux")]
    fn is_non_leader_thread(pid: u32) -> bool {
        let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
            return false;
        };
        let field = |name: &str| {
            status.lines().find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|value| value.trim().parse::<u32>().ok())
            })
        };
        field("Pid:") == Some(pid) && field("Tgid:").is_some_and(|tgid| tgid > 0 && tgid != pid)
    }

    /// Matches Node's `processIdentity`: `ps -o uid=,lstart= -p <pid>` with `LC_ALL=C` and `TZ=UTC`,
    /// hashed with SHA-256 so Rust and Node daemons recognize each other's active leases.
    fn process_identity(pid: u32) -> Result<Option<String>, Error> {
        if pid == 0 {
            return Err(Error::InvalidLeaseOwner);
        }
        if !pid_exists(pid)? {
            return Ok(None);
        }
        let mut command = Command::new("ps");
        command
            .args(["-o", "uid=,lstart=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .env("LC_ALL", "C")
            .env("TZ", "UTC");
        let output = match command.output() {
            Ok(output) if output.status.success() => output,
            // Linux ps -p omits non-leader threads even when kill(pid, 0) succeeds.
            #[cfg(target_os = "linux")]
            Ok(output)
                if output.stdout.iter().all(u8::is_ascii_whitespace)
                    && is_non_leader_thread(pid) =>
            {
                return Ok(None);
            }
            _ => {
                if !pid_exists(pid)? {
                    return Ok(None);
                }
                return Err(Error::CannotVerifyProcessIdentity);
            }
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let trimmed = text.trim();
        let Some((uid_str, rest)) = trimmed.split_once(|c: char| c.is_ascii_whitespace()) else {
            if !pid_exists(pid)? {
                return Ok(None);
            }
            return Err(Error::CannotVerifyProcessIdentity);
        };
        let Ok(uid) = uid_str.parse::<u32>() else {
            if !pid_exists(pid)? {
                return Ok(None);
            }
            return Err(Error::CannotVerifyProcessIdentity);
        };
        let lstart = rest.trim_start();
        if lstart.is_empty() {
            if !pid_exists(pid)? {
                return Ok(None);
            }
            return Err(Error::CannotVerifyProcessIdentity);
        }
        if uid != crate::unix::current_uid() {
            return Ok(None);
        }
        let digest = Sha256::digest(lstart.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Some(hex))
    }

    pub(super) fn acquire_lease(data_dir: &Path) -> Result<DataDirLease, Error> {
        let directory = data_dir.join(LEASE_DIR);
        files::create_private_dir_all(&directory)?;
        let info = fs::symlink_metadata(&directory)?;
        if !info.is_dir()
            || info.file_type().is_symlink()
            || !files::owned_by_current_user(&info)
            || !files::private_mode(&info)
        {
            return Err(Error::NotPrivateLeaseDir);
        }
        let mut sequence: u128 = 0;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(seq) = name.to_str().and_then(parse_ticket_seq) {
                sequence = sequence.max(seq);
            }
        }
        let nonce = new_uuid_v4()?;
        let pid = std::process::id();
        let self_identity = process_identity(pid)?.ok_or(Error::CannotVerifyProcessIdentity)?;
        let owner = format!("tarmac:active:{pid}:{nonce}:{self_identity}");
        let released_target = format!("tarmac:released:{pid}:{nonce}:{self_identity}");
        let ticket = loop {
            sequence += 1;
            if sequence >= MAX_TICKET {
                return Err(Error::LeaseSpaceExhausted);
            }
            let candidate = directory.join(format!("{sequence:020}.lease"));
            match std::os::unix::fs::symlink(&owner, &candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let mut lease = DataDirLease {
            inner: Some(UnixLease {
                directory: directory.clone(),
                ticket,
                owner,
                released_target,
                nonce,
                released: false,
            }),
        };
        let check = (|| -> Result<(), Error> {
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                let name = entry.file_name();
                let Some(seq) = name.to_str().and_then(parse_ticket_seq) else {
                    continue;
                };
                if seq >= sequence {
                    continue;
                }
                let filename = entry.path();
                let meta = fs::symlink_metadata(&filename)?;
                if !meta.file_type().is_symlink() || !files::owned_by_current_user(&meta) {
                    return Err(Error::UnrecognizedLeaseEntry);
                }
                let value = fs::read_link(&filename)?;
                let value_str = value.to_str().ok_or(Error::InvalidLeaseOwner)?;
                let (state, owner_pid, owner_hash) =
                    parse_target(value_str).ok_or(Error::InvalidLeaseOwner)?;
                if state == "active" && process_identity(owner_pid)?.as_deref() == Some(owner_hash)
                {
                    return Err(Error::AddressInUse);
                }
            }
            Ok(())
        })();
        if let Err(error) = check {
            let _ = lease.release();
            return Err(error);
        }
        Ok(lease)
    }

    fn mark_directory(data_dir: &Path, socket_path: &Path) -> Result<(), Error> {
        let marker = data_dir.join(RUNTIME_MARKER);
        match fs::symlink_metadata(&marker) {
            Ok(info) => {
                if !info.is_file()
                    || info.file_type().is_symlink()
                    || !files::owned_by_current_user(&info)
                    || info.len() > 1024
                {
                    return Err(Error::UnrecognizedRuntimeMarker);
                }
                let text = fs::read_to_string(&marker).map_err(|_| Error::InvalidRuntimeMarker)?;
                let saved: serde_json::Value =
                    serde_json::from_str(&text).map_err(|_| Error::InvalidRuntimeMarker)?;
                if saved.get("app").and_then(serde_json::Value::as_str) != Some("tarmac-app")
                    || saved.get("version").and_then(serde_json::Value::as_u64) != Some(1)
                {
                    return Err(Error::UnrecognizedRuntimeMarker);
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        match fs::symlink_metadata(socket_path) {
            Ok(_) => return Err(Error::SocketWithoutMarker),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let nonce = new_uuid_v4()?;
        let temporary = data_dir.join(format!("runtime-{nonce}.tmp"));
        let write_result = (|| -> Result<(), Error> {
            let mut file = files::create_new_private(&temporary)?;
            file.write_all(b"{\"app\":\"tarmac-app\",\"version\":1}\n")?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, &marker)?;
            files::sync_directory(data_dir)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        write_result
    }

    async fn listening(socket_path: &Path) -> Result<bool, Error> {
        match tokio::time::timeout(
            Duration::from_millis(300),
            tokio::net::UnixStream::connect(socket_path),
        )
        .await
        {
            Ok(Ok(_)) => Ok(true),
            Ok(Err(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                ) =>
            {
                Ok(false)
            }
            Ok(Err(error)) => Err(Error::LivenessUnknown(error)),
            Err(_) => Err(Error::LivenessUnknown(io::Error::new(
                io::ErrorKind::TimedOut,
                "socket liveness is unknown",
            ))),
        }
    }

    pub(super) async fn claim_runtime(
        data_dir: &Path,
        socket_path: &str,
    ) -> Result<DataDirLease, Error> {
        files::ensure_private_data_dir(data_dir)?;
        let mut lease = acquire_lease(data_dir)?;
        let socket = Path::new(socket_path);
        let check = async {
            mark_directory(data_dir, socket)?;
            let before = match fs::symlink_metadata(socket) {
                Ok(before) => before,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            if !before.file_type().is_socket()
                || before.file_type().is_symlink()
                || !files::owned_by_current_user(&before)
            {
                return Err(Error::NotOwnedSocket);
            }
            if listening(socket).await? {
                return Err(Error::ActiveListener);
            }
            let after = match fs::symlink_metadata(socket) {
                Ok(after) => after,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            if after.dev() != before.dev() || after.ino() != before.ino() {
                return Err(Error::SocketChanged);
            }
            fs::remove_file(socket)?;
            Ok(())
        }
        .await;
        if let Err(error) = check {
            let _ = lease.release();
            return Err(error);
        }
        Ok(lease)
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;
    use std::fs;
    use std::io::{self, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    const HELPER_ENV: &str = "TARMAC_SYS_LEASE_HELPER_DIR";

    // lease.test.ts: a live owner excludes concurrent startups and releasing never reuses a ticket.
    #[test]
    fn live_owner_excludes_concurrent_startups_and_never_reuses_tickets() {
        let dir = temp_dir();
        let mut owners = Vec::new();
        let mut failures = 0;
        for _ in 0..12 {
            match acquire_lease(dir.path()) {
                Ok(lease) => owners.push(lease),
                Err(_) => failures += 1,
            }
        }
        assert_eq!(owners.len(), 1);
        assert_eq!(failures, 11);
        owners[0].release().unwrap();
        owners[0].release().unwrap();
        let mut next = acquire_lease(dir.path()).unwrap();
        let names: Vec<String> = fs::read_dir(dir.path().join("daemon-leases"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(".lease"))
            .collect();
        assert_eq!(names.len(), 13);
        assert!(names.contains(&"00000000000000000013.lease".to_owned()));
        next.release().unwrap();
    }

    // lease.test.ts: an atomically recorded dead owner can be recovered without deleting prior metadata.
    #[test]
    fn dead_owner_is_recovered_without_deleting_prior_metadata() {
        let dir = temp_dir();
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();
        let ledger = dir.path().join("daemon-leases");
        fs::create_dir(&ledger).unwrap();
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o700)).unwrap();
        let old = format!(
            "tarmac:active:{dead_pid}:00000000-0000-4000-8000-000000000001:{}",
            "0".repeat(64)
        );
        let first = ledger.join("00000000000000000001.lease");
        std::os::unix::fs::symlink(&old, &first).unwrap();
        let mut next = acquire_lease(dir.path()).unwrap();
        assert_eq!(fs::read_link(&first).unwrap().to_string_lossy(), old);
        next.release().unwrap();
    }

    // lease.test.ts: a reused PID with a different process start identity does not block recovery.
    #[test]
    fn reused_pid_with_different_start_identity_allows_recovery() {
        let dir = temp_dir();
        let ledger = dir.path().join("daemon-leases");
        fs::create_dir(&ledger).unwrap();
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o700)).unwrap();
        let stale = format!(
            "tarmac:active:{}:00000000-0000-4000-8000-000000000002:{}",
            std::process::id(),
            "0".repeat(64)
        );
        std::os::unix::fs::symlink(&stale, ledger.join("00000000000000000001.lease")).unwrap();
        let mut next = acquire_lease(dir.path()).unwrap();
        next.release().unwrap();
    }

    // After a reboot, the PID of a dead owner can belong to a thread: `kill(pid, 0)` succeeds but
    // `ps -p` lists nothing, and that must not block recovery.
    #[cfg(target_os = "linux")]
    #[test]
    fn pid_reused_by_a_thread_allows_recovery() {
        let dir = temp_dir();
        let ledger = dir.path().join("daemon-leases");
        fs::create_dir(&ledger).unwrap();
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o700)).unwrap();
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            // `/proc/thread-self` links to `<pid>/task/<tid>`.
            let link = fs::read_link("/proc/thread-self").unwrap();
            let tid: u32 = link.file_name().unwrap().to_str().unwrap().parse().unwrap();
            tid_tx.send(tid).unwrap();
            let _ = done_rx.recv();
        });
        let tid = tid_rx.recv().unwrap();
        assert_ne!(tid, std::process::id());
        let stale = format!(
            "tarmac:active:{tid}:00000000-0000-4000-8000-000000000003:{}",
            "0".repeat(64)
        );
        std::os::unix::fs::symlink(&stale, ledger.join("00000000000000000001.lease")).unwrap();
        let result = acquire_lease(dir.path());
        done_tx.send(()).unwrap();
        thread.join().unwrap();
        result.unwrap().release().unwrap();
    }

    // lease.test.ts: unknown ledger entries and symlink directories are preserved and refuse recovery.
    #[test]
    fn unknown_entries_and_symlink_directories_refuse_recovery() {
        let dir = temp_dir();
        let ledger = dir.path().join("daemon-leases");
        fs::create_dir(&ledger).unwrap();
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o700)).unwrap();
        let first = ledger.join("00000000000000000001.lease");
        std::os::unix::fs::symlink("unrecognized-target", &first).unwrap();
        assert!(matches!(
            acquire_lease(dir.path()),
            Err(Error::InvalidLeaseOwner)
        ));
        assert_eq!(
            fs::read_link(&first).unwrap().to_string_lossy(),
            "unrecognized-target"
        );

        let other = temp_dir();
        let symlink_ledger = other.path().join("daemon-leases");
        std::os::unix::fs::symlink(&ledger, &symlink_ledger).unwrap();
        assert!(matches!(
            acquire_lease(other.path()),
            Err(Error::NotPrivateLeaseDir)
        ));
        assert!(
            fs::symlink_metadata(&symlink_ledger)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    // Helper entrypoint invoked by `independent_processes_elect_one_writer` below.
    #[test]
    fn independent_processes_helper() {
        let Ok(dir) = std::env::var(HELPER_ENV) else {
            return;
        };
        match acquire_lease(Path::new(&dir)) {
            Ok(mut lease) => {
                println!("acquired");
                let _ = io::stdout().flush();
                let mut buf = [0u8; 16];
                let _ = std::io::stdin().read(&mut buf);
                let _ = lease.release();
            }
            Err(_) => {
                println!("rejected");
                let _ = io::stdout().flush();
            }
        }
    }

    // lease.test.ts: independent processes elect exactly one writer under simultaneous startup.
    #[test]
    fn independent_processes_elect_one_writer() {
        let dir = temp_dir();
        let exe = std::env::current_exe().unwrap();
        let mut children = Vec::new();
        for _ in 0..8 {
            let child = Command::new(&exe)
                .args([
                    "--exact",
                    "lease::tests::independent_processes_helper",
                    "--nocapture",
                ])
                .env(HELPER_ENV, dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            children.push(child);
        }
        let mut acquired = 0usize;
        for child in &mut children {
            let mut stdout = child.stdout.take().unwrap();
            let mut out = String::new();
            let mut line_buf = [0u8; 1];
            while stdout.read_exact(&mut line_buf).is_ok() {
                out.push(line_buf[0] as char);
                if out.contains("acquired\n") || out.contains("rejected\n") {
                    break;
                }
            }
            if out.contains("acquired\n") {
                acquired += 1;
            }
        }
        assert_eq!(acquired, 1);
        for child in &mut children {
            drop(child.stdin.take());
            let _ = child.wait();
        }
        let mut next = acquire_lease(dir.path()).unwrap();
        next.release().unwrap();
    }
}
