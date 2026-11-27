//! macOS process table through libproc and `KERN_PROCARGS2`. Pending verification on a real Mac:
//! this file is only written against the libc declarations, never compiled on the author's host.
#![allow(unsafe_code)]

use super::mac_rules::parse_procargs2;
use super::{ProcessDetails, ProcessEntry, ProcessTable};
use libc::{c_char, c_int, c_void};
use std::collections::HashSet;
use std::io;
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;

fn text(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn bsd_info(pid: c_int) -> Option<libc::proc_bsdinfo> {
    // SAFETY: proc_bsdinfo is a plain C struct; all-zero is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
    let size = c_int::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: the buffer is a live proc_bsdinfo of exactly `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            ptr::from_mut(&mut info).cast::<c_void>(),
            size,
        )
    };
    (written == size).then_some(info)
}

fn state(status: u32) -> char {
    match status {
        libc::SSTOP => 'T',
        libc::SZOMB => 'Z',
        libc::SRUN => 'R',
        libc::SIDL => 'I',
        _ => 'S',
    }
}

fn started_at_of(info: &libc::proc_bsdinfo) -> Option<u64> {
    let at = info
        .pbi_start_tvsec
        .checked_mul(1000)?
        .checked_add(info.pbi_start_tvusec / 1000)?;
    (at > 0).then_some(at)
}

pub(super) fn snapshot() -> io::Result<Vec<ProcessEntry>> {
    // SAFETY: a null buffer asks only for the number of processes.
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
    // Room for processes started between the two calls.
    let mut pids: Vec<c_int> = vec![0; count + 64];
    let bytes = c_int::try_from(pids.len() * size_of::<c_int>()).map_err(io::Error::other)?;
    // SAFETY: the buffer holds `bytes` bytes of writable c_int storage.
    let filled = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), bytes) };
    let filled = usize::try_from(filled).map_err(|_| io::Error::last_os_error())?;
    pids.truncate(filled.min(pids.len()));
    let mut entries = Vec::with_capacity(pids.len());
    for pid in pids.into_iter().filter(|&pid| pid > 0) {
        // A process can exit between listing and reading.
        let Some(info) = bsd_info(pid) else { continue };
        let name = if info.pbi_name[0] != 0 {
            text(&info.pbi_name)
        } else {
            text(&info.pbi_comm)
        };
        entries.push(ProcessEntry {
            pid: info.pbi_pid,
            ppid: info.pbi_ppid,
            pgid: info.pbi_pgid as i32,
            tpgid: info.e_tpgid as i32,
            state: state(info.pbi_status),
            command: name,
            argv: None,
            executable: None,
            started_at: started_at_of(&info),
        });
    }
    Ok(entries)
}

fn argv(pid: c_int) -> Option<Vec<String>> {
    let mut max: c_int = 0;
    let mut size = size_of::<c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `max` is a live c_int and `size` holds its size.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            ptr::from_mut(&mut max).cast::<c_void>(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    let max = usize::try_from(max)
        .ok()
        .filter(|&max| status == 0 && max > 0)?;
    let mut buffer = vec![0u8; max];
    let mut size = buffer.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: the buffer holds `size` writable bytes.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast::<c_void>(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    buffer.truncate(size.min(buffer.len()));
    parse_procargs2(&buffer)
}

fn cwd(pid: c_int) -> Option<String> {
    // SAFETY: proc_vnodepathinfo is a plain C struct; all-zero is a valid value.
    let mut info: libc::proc_vnodepathinfo = unsafe { zeroed() };
    let size = c_int::try_from(size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: the buffer is a live proc_vnodepathinfo of exactly `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            ptr::from_mut(&mut info).cast::<c_void>(),
            size,
        )
    };
    if written != size {
        return None;
    }
    let chars: Vec<c_char> = info.pvi_cdir.vip_path.iter().flatten().copied().collect();
    Some(text(&chars)).filter(|path| path.starts_with('/'))
}

fn executable(pid: c_int) -> Option<String> {
    let mut buffer: Vec<c_char> = vec![0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let size = u32::try_from(buffer.len()).ok()?;
    // SAFETY: the buffer holds `size` writable bytes.
    let length = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast::<c_void>(), size) };
    (length > 0)
        .then(|| text(&buffer))
        .filter(|path| path.starts_with('/'))
}

pub(super) fn details(pid: u32) -> ProcessDetails {
    let Ok(pid) = c_int::try_from(pid) else {
        return ProcessDetails::default();
    };
    ProcessDetails {
        argv: argv(pid),
        cwd: cwd(pid),
        executable: executable(pid),
    }
}

pub(super) fn started_at(pid: u32) -> Option<u64> {
    started_at_of(&bsd_info(c_int::try_from(pid).ok()?)?)
}

pub(super) fn foreground_still_active(_root_pid: u32, _pid: u32) -> bool {
    false
}

pub(super) fn open_files_matching(pid: u32, matches: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(output) = Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-Fn"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some(rest) = line.strip_prefix('n') else {
            continue;
        };
        let path = Path::new(rest);
        if path.is_absolute() && matches(rest) && seen.insert(rest.to_owned()) {
            found.push(path.to_path_buf());
        }
    }
    found
}

pub(super) fn kill_tree(pid: u32) {
    if let Ok(table) = ProcessTable::snapshot() {
        for descendant in table.descendants(pid).into_iter().rev() {
            let _ = crate::unix::kill_signal(descendant.pid, libc::SIGKILL);
        }
    }
    let _ = crate::unix::kill_signal(pid, libc::SIGKILL);
}

pub(super) fn hook_ancestor(matches: impl Fn(&ProcessEntry) -> bool) -> Option<u32> {
    let table = ProcessTable::snapshot().ok()?;
    let self_pid = std::process::id();
    for entry in table.ancestors(self_pid) {
        let found = details(entry.pid);
        let enriched = ProcessEntry {
            argv: found.argv,
            executable: found.executable,
            ..entry.clone()
        };
        if matches(&enriched) {
            return Some(enriched.pid);
        }
    }
    None
}
