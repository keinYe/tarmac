use super::{ProcessDetails, ProcessEntry, ProcessTable};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Fields of `/proc/<pid>/stat` the process table uses.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ProcStat {
    pub pid: u32,
    pub command: String,
    pub state: char,
    pub ppid: u32,
    pub pgid: i32,
    pub tpgid: i32,
    /// `starttime` in clock ticks since boot.
    pub start_ticks: Option<u64>,
}

/// Parses `pid (comm) state ppid pgrp session tty_nr tpgid ...`. The command may itself contain
/// spaces and parentheses, so it spans from the first `(` to the last `)`.
pub(crate) fn parse_proc_stat(text: &str) -> Option<ProcStat> {
    let start = text.find('(')?;
    let end = text.rfind(')')?;
    if start < 1 || end < start {
        return None;
    }
    let pid = text[..start].trim().parse().ok()?;
    let fields: Vec<&str> = text[end + 1..].split_whitespace().collect();
    if fields.len() < 6 {
        return None;
    }
    Some(ProcStat {
        pid,
        command: text[start + 1..end].to_owned(),
        state: fields[0].chars().next()?,
        ppid: fields[1].parse().ok()?,
        pgid: fields[2].parse().ok()?,
        tpgid: fields[5].parse().ok()?,
        start_ticks: fields.get(19).and_then(|value| value.parse().ok()),
    })
}

/// `btime` of `/proc/stat` in milliseconds.
pub(crate) fn parse_boot_time(text: &str) -> Option<u64> {
    let line = text.lines().find_map(|line| line.strip_prefix("btime"))?;
    let seconds: u64 = line.trim().parse().ok()?;
    (seconds > 0).then(|| seconds * 1000)
}

fn boot_time() -> Option<u64> {
    static BOOT: OnceLock<Option<u64>> = OnceLock::new();
    *BOOT.get_or_init(|| parse_boot_time(&fs::read_to_string("/proc/stat").ok()?))
}

fn started_at_of(stat: &ProcStat) -> Option<u64> {
    let ticks = stat.start_ticks?;
    let clock = crate::unix::clock_ticks();
    // Absolute time from starttime and boot time, never from elapsed time.
    let offset = (u128::from(ticks) * 1000 + u128::from(clock) / 2) / u128::from(clock);
    Some(boot_time()? + u64::try_from(offset).ok()?)
}

fn read_stat(pid: u32) -> Option<ProcStat> {
    let bytes = fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(&String::from_utf8_lossy(&bytes))
}

pub(super) fn snapshot() -> io::Result<Vec<ProcessEntry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir("/proc")? {
        let Ok(item) = item else { continue };
        let Some(pid) = item
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // A process can exit between listing and reading.
        let Some(stat) = read_stat(pid) else { continue };
        let started_at = started_at_of(&stat);
        entries.push(ProcessEntry {
            pid: stat.pid,
            ppid: stat.ppid,
            pgid: stat.pgid,
            tpgid: stat.tpgid,
            state: stat.state,
            command: stat.command,
            argv: None,
            executable: None,
            started_at,
        });
    }
    Ok(entries)
}

fn read_link(pid: u32, name: &str) -> Option<String> {
    let target = fs::read_link(format!("/proc/{pid}/{name}")).ok()?;
    Some(target.to_string_lossy().into_owned())
}

pub(super) fn details(pid: u32) -> ProcessDetails {
    let argv = fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .and_then(|bytes| {
            let argv: Vec<String> = bytes
                .split(|&byte| byte == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            (!argv.is_empty()).then_some(argv)
        });
    ProcessDetails {
        argv,
        cwd: read_link(pid, "cwd"),
        executable: read_link(pid, "exe"),
    }
}

pub(super) fn started_at(pid: u32) -> Option<u64> {
    started_at_of(&read_stat(pid)?)
}

pub(super) fn foreground_still_active(root_pid: u32, pid: u32) -> bool {
    let Some(root) = read_stat(root_pid) else {
        return false;
    };
    if root.tpgid <= 0 || matches!(root.state, 'T' | 'Z') {
        return false;
    }
    let Some(target) = read_stat(pid) else {
        return false;
    };
    !matches!(target.state, 'T' | 'Z') && target.pgid == root.tpgid
}

pub(super) fn open_files_matching(pid: u32, matches: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if !target.is_absolute() {
            continue;
        }
        let text = target.to_string_lossy();
        if matches(&text) && seen.insert(target.clone()) {
            found.push(target);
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
    let mut pid = crate::unix::parent_pid();
    let mut seen = HashSet::new();
    for _ in 0..24 {
        if pid <= 1 || !seen.insert(pid) {
            break;
        }
        let stat = read_stat(pid)?;
        let command = fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| stat.command.clone());
        let entry = ProcessEntry {
            pid,
            ppid: stat.ppid,
            pgid: stat.pgid,
            tpgid: stat.tpgid,
            state: stat.state,
            command,
            argv: None,
            executable: read_link(pid, "exe"),
            started_at: None,
        };
        if matches(&entry) {
            return Some(pid);
        }
        pid = entry.ppid;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_parser_accepts_parentheses_in_command_and_reads_terminal_group() {
        assert_eq!(
            parse_proc_stat("41 (name (with) spaces)) S 20 41 20 34816 42 0 1 2 3"),
            Some(ProcStat {
                pid: 41,
                command: "name (with) spaces)".into(),
                state: 'S',
                ppid: 20,
                pgid: 41,
                tpgid: 42,
                start_ticks: None,
            })
        );
        for text in [
            "",
            "x (node) S 2 3 4 5 6",
            "3 (node) S x y z",
            "(node) S 1 2 3 4 5",
            "3 node) S 1 2 3 4 5",
        ] {
            assert_eq!(parse_proc_stat(text), None, "{text}");
        }
        assert_eq!(
            parse_proc_stat("12 (zsh) S 1 12 12 34816 -1 0").map(|stat| stat.tpgid),
            Some(-1)
        );
    }

    #[test]
    fn stat_parser_reads_start_ticks() {
        let text = "7 (sleep) S 1 7 7 0 -1 4194304 100 0 0 0 0 0 0 0 20 0 1 0 123456 8192 100 0";
        assert_eq!(
            parse_proc_stat(text).and_then(|stat| stat.start_ticks),
            Some(123_456)
        );
    }

    #[test]
    fn boot_time_is_read_from_proc_stat() {
        assert_eq!(
            parse_boot_time("cpu 1 2 3\nbtime 1700000000\nprocesses 5\n"),
            Some(1_700_000_000_000)
        );
        assert_eq!(parse_boot_time("btime 0\n"), None);
        assert_eq!(parse_boot_time("cpu 1\n"), None);
    }
}
