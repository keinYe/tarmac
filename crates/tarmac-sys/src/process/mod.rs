//! Process table, parent links, PTY foreground selection, working directories and command lines.
//!
//! Linux reads `/proc`; macOS uses libproc and `KERN_PROCARGS2`; Windows uses a Toolhelp32
//! snapshot, `NtQueryInformationProcess` and the target's PEB. Agent recognition itself belongs to
//! the caller ([`AgentClassifier`]); this module only gathers the fields it needs and applies the
//! platform's ownership rule.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(any(target_os = "macos", test))]
mod mac_rules;
#[cfg(any(windows, test))]
mod win_rules;

/// One process of a [`ProcessTable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    /// 0 when the parent is unknown, gone or (Windows) a reused PID.
    pub ppid: u32,
    /// Process group; 0 on Windows, which has none.
    pub pgid: i32,
    /// Foreground process group of the controlling terminal; 0 or -1 when there is none.
    pub tpgid: i32,
    /// Scheduler state as `ps` prints it: `T` stopped, `Z` zombie, `R`, `S`, ... Windows: `R`.
    pub state: char,
    /// Linux `comm`, the macOS process name, or the Windows image name as a lower-case stem.
    pub command: String,
    /// Filled by [`foreground`] and [`hook_agent`] from [`process_details`].
    pub argv: Option<Vec<String>>,
    /// Filled by [`foreground`] and [`hook_agent`] from [`process_details`].
    pub executable: Option<String>,
    /// Start time in milliseconds since the Unix epoch, when readable.
    pub started_at: Option<u64>,
}

/// What can be read about one process beyond the table row; each field is `None` when the
/// process is gone or not inspectable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessDetails {
    pub argv: Option<Vec<String>>,
    /// Absolute working directory.
    pub cwd: Option<String>,
    /// Absolute path of the executable image.
    pub executable: Option<String>,
}

/// A snapshot of the machine's processes.
#[derive(Debug, Clone, Default)]
pub struct ProcessTable {
    entries: Vec<ProcessEntry>,
    index: HashMap<u32, usize>,
}

impl ProcessTable {
    pub fn new(entries: Vec<ProcessEntry>) -> Self {
        let index = entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.pid, position))
            .collect();
        Self { entries, index }
    }

    /// Reads every process of this machine that the platform lists.
    pub fn snapshot() -> Result<Self, crate::Error> {
        Ok(Self::new(imp::snapshot()?))
    }

    pub fn entries(&self) -> &[ProcessEntry] {
        &self.entries
    }

    pub fn get(&self, pid: u32) -> Option<&ProcessEntry> {
        self.index
            .get(&pid)
            .map(|&position| &self.entries[position])
    }

    /// `root` and its descendants in breadth-first order, leaving out stopped and zombie
    /// processes (their children are still visited).
    pub fn descendants(&self, root: u32) -> Vec<&ProcessEntry> {
        descendants_of(root, &self.entries)
    }

    /// The parent chain of `pid`, nearest first, at most 24 entries and never revisiting a PID.
    pub fn ancestors(&self, pid: u32) -> Vec<&ProcessEntry> {
        let mut chain: Vec<&ProcessEntry> = Vec::new();
        let mut next = self.get(pid).map_or(0, |entry| entry.ppid);
        while next > 0 && chain.len() < 24 && !chain.iter().any(|entry| entry.pid == next) {
            let Some(entry) = self.get(next) else { break };
            chain.push(entry);
            next = entry.ppid;
        }
        chain
    }
}

fn descendants_of(root: u32, entries: &[ProcessEntry]) -> Vec<&ProcessEntry> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut by_pid = HashMap::new();
    for entry in entries {
        children.entry(entry.ppid).or_default().push(entry.pid);
        by_pid.insert(entry.pid, entry);
    }
    let mut result = Vec::new();
    let mut queue = VecDeque::from([root]);
    let mut seen = HashSet::new();
    while let Some(pid) = queue.pop_front() {
        if !seen.insert(pid) {
            continue;
        }
        if let Some(entry) = by_pid
            .get(&pid)
            .filter(|entry| !matches!(entry.state, 'T' | 'Z'))
        {
            result.push(*entry);
        }
        queue.extend(children.get(&pid).into_iter().flatten());
    }
    result
}

/// The caller's agent recognition, used to pick the program in front of a PTY.
pub trait AgentClassifier {
    /// Whether this process is an agent.
    fn is_agent(&self, process: &ProcessEntry) -> bool;
    /// Whether `child`, a direct child of the agent `launcher`, is the real agent the launcher
    /// merely starts (for example the npm Codex launcher and its native binary).
    fn unwraps_to(&self, launcher: &ProcessEntry, child: &ProcessEntry) -> bool;
}

/// The program in front of a PTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Foreground {
    /// The selected process, with `argv` and `executable` filled where readable.
    pub process: ProcessEntry,
    /// Its working directory, when readable.
    pub cwd: Option<String>,
    /// The PTY's process tree (root first) with `argv` and `executable` filled where readable.
    pub tree: Vec<ProcessEntry>,
}

/// Whether hooks report their own PID so the daemon resolves the agent ancestor on the daemon side.
pub const REPORTS_HOOK_PID: bool = cfg!(windows);

/// Whether closing a PTY must terminate its entire process tree upfront. POSIX shells receive
/// `SIGHUP` on `child.kill()` and propagate hangup to foreground jobs; Windows `TerminateProcess`
/// only ends the root process, so descendants would be orphaned unless killed before the root.
pub const CLOSE_KILLS_TREE: bool = cfg!(windows);

/// Whether the PTY master handle must be released once the child exits so the output reader
/// observes EOF. Windows ConPTY keeps the output pipe open until `ClosePseudoConsole` runs on
/// master drop; POSIX PTYs deliver EOF/EIO as soon as the slave closes.
pub const CLOSE_MASTER_ON_EXIT: bool = cfg!(windows);

/// The program in front of the PTY whose shell is `root_pid`. `None` when the root is gone, is
/// not a terminal's process, or no process has unambiguous ownership.
///
/// POSIX follows the terminal's foreground process group; Windows, which has none, follows the
/// single chain of children below the shell.
pub fn foreground(root_pid: u32, classifier: &impl AgentClassifier) -> Option<Foreground> {
    if root_pid <= 1 {
        return None;
    }
    let table = ProcessTable::snapshot().ok()?;
    foreground_with_table(&table, root_pid, classifier)
}

/// Computes the foreground process of `root_pid` using an already-captured [`ProcessTable`].
pub fn foreground_with_table(
    table: &ProcessTable,
    root_pid: u32,
    classifier: &impl AgentClassifier,
) -> Option<Foreground> {
    if root_pid <= 1 {
        return None;
    }
    let mut tree: Vec<ProcessEntry> = table.descendants(root_pid).into_iter().cloned().collect();
    if !tree.iter().any(|entry| entry.pid == root_pid) {
        return None;
    }
    let mut cwds = HashMap::new();
    for entry in &mut tree {
        let details = process_details(entry.pid);
        entry.argv = details.argv;
        entry.executable = details.executable;
        if let Some(cwd) = details.cwd {
            cwds.insert(entry.pid, cwd);
        }
    }
    #[cfg(windows)]
    let selected = select_foreground_windows(root_pid, &tree, classifier)?;
    #[cfg(not(windows))]
    let selected = select_foreground_terminal(root_pid, &tree, classifier)?;
    let process = tree.iter().find(|entry| entry.pid == selected)?.clone();
    Some(Foreground {
        cwd: cwds.remove(&selected),
        process,
        tree,
    })
}

/// Fast check without a full process-table snapshot whether a previously observed `pid` is still
/// alive and in `root_pid`'s foreground terminal group. Returns `false` whenever unsure so callers
/// fall back to [`foreground`].
pub fn foreground_still_active(root_pid: u32, pid: u32) -> bool {
    if root_pid <= 1 || pid <= 1 {
        return false;
    }
    imp::foreground_still_active(root_pid, pid)
}

/// Open regular/socket/file targets of `pid` whose absolute path satisfies `matches`.
pub fn open_files_matching(pid: u32, matches: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    if pid <= 1 {
        return Vec::new();
    }
    imp::open_files_matching(pid, matches)
}

/// Forcefully ends `pid` and any surviving descendants in its process tree.
pub fn kill_tree(pid: u32) {
    if pid <= 1 {
        return;
    }
    imp::kill_tree(pid);
}

/// Hook CLI side: walks ancestors above the current process and returns the nearest PID matching
/// `matches`. Returns `None` on Windows, where the daemon resolves the ancestor from `hook_pid`.
pub fn hook_ancestor(matches: impl Fn(&ProcessEntry) -> bool) -> Option<u32> {
    imp::hook_ancestor(matches)
}

/// Spawns `program` detached in a new session with cleared environment (`env`) and null stdio.
pub fn spawn_detached(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    env: &[(String, String)],
) -> io::Result<()> {
    #[cfg(unix)]
    {
        crate::unix::spawn_detached(program, args, cwd, env)
    }
    #[cfg(windows)]
    {
        imp::spawn_detached(program, args, cwd, env)
    }
}

/// A command that runs `command` through the platform shell (for `statusline --forward`).
pub fn shell_forward_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let shell = std::env::var("ComSpec")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "cmd.exe".to_owned());
        let mut cmd = background_command(shell);
        cmd.args(["/d", "/s", "/c", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", command]);
        cmd
    }
}

/// The nearest ancestor of a hook process for which `matches` holds (with `argv` and `executable`
/// filled). Windows hooks report their own PID, so this ties a hook to its agent; on POSIX it is
/// always `None`, as in v3.
pub fn hook_agent(hook_pid: u32, matches: impl Fn(&ProcessEntry) -> bool) -> Option<u32> {
    #[cfg(windows)]
    {
        let table = ProcessTable::snapshot().ok()?;
        agent_ancestor(&table, hook_pid, process_details, matches)
    }
    #[cfg(not(windows))]
    {
        let _ = (hook_pid, matches);
        None
    }
}

#[cfg(any(windows, test))]
fn agent_ancestor(
    table: &ProcessTable,
    hook_pid: u32,
    details: impl Fn(u32) -> ProcessDetails,
    matches: impl Fn(&ProcessEntry) -> bool,
) -> Option<u32> {
    table.ancestors(hook_pid).into_iter().find_map(|entry| {
        let found = details(entry.pid);
        let entry = ProcessEntry {
            argv: found.argv,
            executable: found.executable,
            ..entry.clone()
        };
        matches(&entry).then_some(entry.pid)
    })
}

/// Command line, working directory and executable of one process.
pub fn process_details(pid: u32) -> ProcessDetails {
    if pid == 0 {
        return ProcessDetails::default();
    }
    imp::details(pid)
}

/// Start time of one process in milliseconds since the Unix epoch. Repeated probes of one process
/// return one value, so it can be part of a process's identity.
pub fn process_started_at(pid: u32) -> Option<u64> {
    if pid <= 1 {
        return None;
    }
    imp::started_at(pid)
}

/// A command for a helper the daemon runs in the background: on Windows it gets no console
/// window (`CREATE_NO_WINDOW`), elsewhere it is a plain [`std::process::Command`].
pub fn background_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    command
}

fn same_id(pid: u32, group: i32) -> bool {
    i64::from(pid) == i64::from(group)
}

/// The POSIX rule: the root's terminal foreground process group decides. An agent on the path
/// from that group up to the root keeps ownership while it hands the terminal to a tool.
pub fn select_foreground_terminal(
    root_pid: u32,
    entries: &[ProcessEntry],
    classifier: &impl AgentClassifier,
) -> Option<u32> {
    let tree = descendants_of(root_pid, entries);
    let by_pid: HashMap<u32, &ProcessEntry> =
        tree.iter().map(|entry| (entry.pid, *entry)).collect();
    let root = *by_pid.get(&root_pid)?;
    if root.tpgid <= 0 {
        return None;
    }
    let foreground_group = root.tpgid;
    let group: Vec<&ProcessEntry> = tree
        .iter()
        .copied()
        .filter(|entry| entry.pgid == foreground_group)
        .collect();
    let first = *group.first()?;
    // A foreground shell's ungrouped descendants may be background jobs. There is no reliable
    // evidence to promote one to the current agent in that case.
    if foreground_group == root.pgid && !classifier.is_agent(root) {
        return Some(root.pid);
    }
    let mut eligible = HashSet::new();
    for entry in &group {
        let mut current = Some(*entry);
        while let Some(process) = current {
            if !eligible.insert(process.pid) || process.pid == root_pid {
                break;
            }
            current = by_pid.get(&process.ppid).copied();
        }
    }
    let leader = group
        .iter()
        .find(|entry| same_id(entry.pid, foreground_group))
        .map(|entry| entry.pid);
    let candidates: Vec<&ProcessEntry> = tree
        .iter()
        .copied()
        .filter(|entry| eligible.contains(&entry.pid) && classifier.is_agent(entry))
        .collect();
    if !candidates.is_empty() {
        return Some(
            pick_agent(&candidates, &by_pid, classifier)
                .or(leader)
                .unwrap_or(root.pid),
        );
    }
    Some(leader.unwrap_or(first.pid))
}

/// Console hosts of a pseudoconsole are infrastructure, never the program in front.
const CONSOLE_HOSTS: [&str; 2] = ["conhost", "openconsole"];

/// The Windows rule: agents are chosen as on POSIX; without one, a single chain of children is
/// the running program, and any branching has no unique owner, so the shell itself is reported.
pub fn select_foreground_windows(
    root_pid: u32,
    entries: &[ProcessEntry],
    classifier: &impl AgentClassifier,
) -> Option<u32> {
    let tree: Vec<&ProcessEntry> = descendants_of(root_pid, entries)
        .into_iter()
        .filter(|entry| entry.pid == root_pid || !CONSOLE_HOSTS.contains(&entry.command.as_str()))
        .collect();
    let by_pid: HashMap<u32, &ProcessEntry> =
        tree.iter().map(|entry| (entry.pid, *entry)).collect();
    let root = *by_pid.get(&root_pid)?;
    let candidates: Vec<&ProcessEntry> = tree
        .iter()
        .copied()
        .filter(|entry| classifier.is_agent(entry))
        .collect();
    if !candidates.is_empty() {
        return Some(pick_agent(&candidates, &by_pid, classifier).unwrap_or(root.pid));
    }
    let mut current = root;
    let mut seen = HashSet::from([root.pid]);
    loop {
        let mut children = tree.iter().filter(|entry| entry.ppid == current.pid);
        match (children.next(), children.next()) {
            (Some(child), None) if seen.insert(child.pid) => current = child,
            _ => return Some(current.pid),
        }
    }
}

/// Candidates arrive in breadth-first order: this keeps a parent agent's tools and subagents
/// from replacing it. Sibling agents (a pipeline) have no unique owner.
fn pick_agent(
    candidates: &[&ProcessEntry],
    by_pid: &HashMap<u32, &ProcessEntry>,
    classifier: &impl AgentClassifier,
) -> Option<u32> {
    let first = *candidates.first()?;
    let below_first = |entry: &ProcessEntry| {
        let mut current = Some(entry);
        let mut seen = HashSet::new();
        while let Some(process) = current {
            if process.pid == first.pid {
                return true;
            }
            if !seen.insert(process.pid) {
                break;
            }
            current = by_pid.get(&process.ppid).copied();
        }
        false
    };
    if !candidates.iter().all(|entry| below_first(entry)) {
        return None;
    }
    let mut native = candidates
        .iter()
        .filter(|entry| entry.ppid == first.pid && classifier.unwraps_to(first, entry));
    match (native.next(), native.next()) {
        (Some(only), None) => Some(only.pid),
        _ => Some(first.pid),
    }
}

#[cfg(test)]
mod tests;
