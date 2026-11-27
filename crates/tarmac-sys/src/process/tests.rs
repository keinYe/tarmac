use super::*;

/// A stand-in for the agents crate's recognition, covering the shapes these tests use: native
/// agent names, an executable identity for truncated Kimi titles, and npm entry scripts.
struct TestAgents;

fn base(command: &str) -> &str {
    command.rsplit(['/', '\\']).next().unwrap_or(command)
}

fn entry_script(process: &ProcessEntry) -> Option<String> {
    process
        .argv
        .as_ref()?
        .get(1)
        .map(|script| script.replace('\\', "/"))
}

impl AgentClassifier for TestAgents {
    fn is_agent(&self, process: &ProcessEntry) -> bool {
        let native = [
            "claude",
            "codex",
            "codex-ds",
            "codex-ark",
            "kimi",
            "kimi-cli",
            "kimi-code",
            "agy",
        ];
        if process
            .executable
            .as_deref()
            .is_some_and(|file| ["kimi", "kimi-cli", "kimi-code"].contains(&base(file)))
        {
            return true;
        }
        if native.contains(&base(&process.command)) {
            return true;
        }
        base(&process.command) == "node"
            && entry_script(process).is_some_and(|script| {
                script.ends_with("@openai/codex/bin/codex.js")
                    || script.ends_with("@anthropic-ai/claude-code/cli.js")
            })
    }

    fn unwraps_to(&self, launcher: &ProcessEntry, child: &ProcessEntry) -> bool {
        base(&launcher.command) == "node"
            && entry_script(launcher)
                .is_some_and(|script| script.ends_with("@openai/codex/bin/codex.js"))
            && base(&child.command) == "codex"
    }
}

fn entry(pid: u32, ppid: u32, pgid: i32, tpgid: i32, command: &str) -> ProcessEntry {
    ProcessEntry {
        pid,
        ppid,
        pgid,
        tpgid,
        state: 'S',
        command: command.into(),
        argv: None,
        executable: None,
        started_at: None,
    }
}

fn with_argv(mut process: ProcessEntry, argv: &[&str]) -> ProcessEntry {
    process.argv = Some(argv.iter().map(|arg| arg.to_string()).collect());
    process
}

fn terminal(root: u32, entries: &[ProcessEntry]) -> Option<u32> {
    select_foreground_terminal(root, entries, &TestAgents)
}

fn win(pid: u32, ppid: u32, command: &str) -> ProcessEntry {
    ProcessEntry {
        state: 'R',
        ..entry(pid, ppid, 0, 0, command)
    }
}

fn windows(root: u32, entries: &[ProcessEntry]) -> Option<u32> {
    select_foreground_windows(root, entries, &TestAgents)
}

#[test]
fn foreground_agent_wins_over_its_native_tool_and_nested_agent_background_agent_is_ignored() {
    let shell = entry(10, 1, 10, 20, "zsh");
    let main = entry(20, 10, 20, 20, "claude");
    let tool = entry(30, 20, 20, 20, "bash");
    let nested = entry(40, 30, 20, 20, "codex");
    let background = entry(50, 10, 50, 20, "codex");
    assert_eq!(
        terminal(
            10,
            &[
                shell.clone(),
                nested,
                tool,
                background.clone(),
                main.clone()
            ]
        ),
        Some(20)
    );
    assert_eq!(terminal(10, &[shell, background, main]), Some(20));
}

#[test]
fn truncated_native_kimi_title_owns_the_foreground_by_its_executable() {
    let mut native = entry(20, 10, 20, 20, "kimi-cod");
    native.executable = Some("/home/me/.kimi-code/bin/kimi".into());
    let processes = [
        entry(10, 1, 10, 20, "zsh"),
        native,
        entry(30, 20, 20, 20, "codex"),
    ];
    assert_eq!(
        terminal(10, &processes),
        Some(20),
        "nested tools must not replace the native owner"
    );
}

#[test]
fn kimi_and_antigravity_remain_the_owner_while_their_tools_launch_another_agent() {
    for provider in ["kimi", "agy"] {
        let processes = [
            entry(10, 1, 10, 20, "zsh"),
            entry(20, 10, 20, 20, provider),
            entry(30, 20, 20, 20, "bash"),
            entry(40, 30, 20, 20, "codex"),
        ];
        assert_eq!(terminal(10, &processes), Some(20), "{provider}");
    }
}

#[test]
fn an_agent_stays_associated_when_it_gives_the_terminal_to_a_tool_process_group() {
    let processes = [
        entry(10, 1, 10, 30, "zsh"),
        entry(20, 10, 20, 30, "claude"),
        entry(30, 20, 30, 30, "bash"),
    ];
    assert_eq!(terminal(10, &processes), Some(20));
}

#[test]
fn agent_exit_returns_to_the_shell_and_a_later_foreground_agent_replaces_it() {
    let shell = entry(10, 1, 10, 10, "zsh");
    let background = entry(50, 10, 50, 10, "claude");
    assert_eq!(terminal(10, &[shell.clone(), background.clone()]), Some(10));
    let moved = ProcessEntry { tpgid: 60, ..shell };
    assert_eq!(
        terminal(
            10,
            &[
                moved.clone(),
                background.clone(),
                entry(60, 10, 60, 60, "codex")
            ]
        ),
        Some(60)
    );
    let zombie = ProcessEntry {
        state: 'Z',
        ..entry(60, 10, 60, 60, "codex")
    };
    assert_eq!(terminal(10, &[moved, background, zombie]), None);
}

#[test]
fn direct_agents_node_wrappers_and_foreground_pipelines_use_conservative_ownership() {
    assert_eq!(terminal(20, &[entry(20, 1, 20, 20, "codex")]), Some(20));
    let wrapper = with_argv(
        entry(20, 10, 20, 20, "node"),
        &["node", "/opt/@openai/codex/bin/codex.js"],
    );
    assert_eq!(
        terminal(
            10,
            &[
                entry(10, 1, 10, 20, "zsh"),
                wrapper,
                entry(21, 20, 20, 20, "codex")
            ]
        ),
        Some(21)
    );
    let pipeline = [
        entry(10, 1, 10, 19, "zsh"),
        entry(19, 10, 19, 19, "bash"),
        entry(20, 19, 19, 19, "codex"),
        entry(21, 19, 19, 19, "claude"),
    ];
    let selected = terminal(10, &pipeline);
    assert_eq!(
        selected,
        Some(19),
        "sibling agents have no unique owner; the group leader is reported"
    );
    assert!(
        !TestAgents.is_agent(
            pipeline
                .iter()
                .find(|process| Some(process.pid) == selected)
                .unwrap()
        )
    );
    assert_eq!(terminal(10, &[entry(10, 1, 10, -1, "zsh")]), None);
}

#[test]
fn codex_launcher_unwraps_only_a_unique_direct_native_child() {
    let shell = entry(10, 1, 10, 20, "zsh");
    let wrapper = with_argv(
        entry(20, 10, 20, 20, "node"),
        &["node", "/opt/@openai/codex/bin/codex.js"],
    );
    let native = entry(21, 20, 20, 20, "/opt/bin/codex");
    assert_eq!(terminal(10, &[shell.clone(), wrapper.clone()]), Some(20));
    assert_eq!(
        terminal(
            10,
            &[
                shell.clone(),
                wrapper.clone(),
                native.clone(),
                entry(22, 21, 20, 20, "codex")
            ]
        ),
        Some(21)
    );
    assert_eq!(
        terminal(
            10,
            &[
                shell.clone(),
                wrapper.clone(),
                native,
                entry(22, 20, 20, 20, "codex")
            ]
        ),
        Some(20)
    );
    assert_eq!(
        terminal(
            10,
            &[
                shell,
                wrapper,
                entry(21, 20, 20, 20, "bash"),
                entry(22, 21, 20, 20, "codex")
            ]
        ),
        Some(20)
    );
}

#[test]
fn a_parent_cycle_does_not_hang_selection() {
    let processes = [entry(10, 11, 10, 10, "zsh"), entry(11, 10, 10, 10, "bash")];
    assert_eq!(terminal(10, &processes), Some(10));
    assert_eq!(
        windows(10, &[win(10, 11, "pwsh"), win(11, 10, "cmd")]),
        Some(11)
    );
}

#[test]
fn windows_foreground_selects_an_npm_agent_behind_cmd_not_its_tools() {
    let tree = [
        win(10, 1, "pwsh"),
        win(11, 10, "cmd"),
        with_argv(
            win(12, 11, "node"),
            &[
                "node",
                "C:/Users/me/AppData/Roaming/npm/node_modules/@anthropic-ai/claude-code/cli.js",
            ],
        ),
        win(13, 12, "bash"),
        win(14, 13, "codex"),
        win(15, 1, "claude"), // outside this PTY
    ];
    assert_eq!(windows(10, &tree), Some(12));
}

#[test]
fn windows_foreground_unwraps_the_npm_codex_launcher_to_its_native_child() {
    let tree = [
        win(10, 1, "pwsh"),
        with_argv(
            win(12, 10, "node"),
            &[
                "node",
                "C:\\npm\\node_modules\\@openai\\codex\\bin\\codex.js",
            ],
        ),
        win(13, 12, "codex"),
    ];
    assert_eq!(windows(10, &tree), Some(13));
}

#[test]
fn windows_foreground_without_an_agent_follows_a_single_chain_and_stops_at_branches() {
    assert_eq!(windows(10, &[win(10, 1, "pwsh")]), Some(10));
    let chain = [
        win(10, 1, "pwsh"),
        win(11, 10, "npm"),
        win(12, 11, "node"),
        win(13, 10, "conhost"),
    ];
    assert_eq!(
        windows(10, &chain),
        Some(12),
        "console hosts are not programs"
    );
    assert_eq!(
        windows(
            10,
            &[win(10, 1, "pwsh"), win(11, 10, "vim"), win(12, 10, "git")]
        ),
        Some(10)
    );
    assert_eq!(
        windows(10, &[win(11, 10, "vim")]),
        None,
        "the PTY root must be present"
    );
}

#[test]
fn windows_sibling_agents_have_no_unique_owner_and_report_the_shell() {
    assert_eq!(
        windows(
            10,
            &[
                win(10, 1, "pwsh"),
                win(11, 10, "claude"),
                win(12, 10, "codex")
            ]
        ),
        Some(10)
    );
}

#[test]
fn descendants_skip_stopped_and_zombie_processes_but_visit_their_children() {
    let stopped = ProcessEntry {
        state: 'T',
        ..entry(11, 10, 11, 11, "vim")
    };
    let table = ProcessTable::new(vec![
        entry(10, 1, 10, 10, "zsh"),
        stopped,
        entry(12, 11, 11, 11, "sh"),
        entry(13, 1, 13, 13, "other"),
    ]);
    let pids: Vec<u32> = table
        .descendants(10)
        .iter()
        .map(|process| process.pid)
        .collect();
    assert_eq!(pids, [10, 12]);
    assert!(table.descendants(99).is_empty());
}

#[test]
fn ancestors_stop_at_unknown_parents_cycles_and_24_levels() {
    let table = ProcessTable::new(vec![
        entry(30, 20, 0, 0, "hook"),
        entry(20, 10, 0, 0, "node"),
        entry(10, 5, 0, 0, "pwsh"),
    ]);
    let pids: Vec<u32> = table
        .ancestors(30)
        .iter()
        .map(|process| process.pid)
        .collect();
    assert_eq!(pids, [20, 10]);
    assert!(
        table.ancestors(99).is_empty(),
        "the hook itself must be in the table"
    );
    let cycle = ProcessTable::new(vec![
        entry(1, 3, 0, 0, "a"),
        entry(2, 1, 0, 0, "b"),
        entry(3, 2, 0, 0, "c"),
    ]);
    assert_eq!(
        cycle
            .ancestors(1)
            .iter()
            .map(|process| process.pid)
            .collect::<Vec<_>>(),
        [3, 2, 1]
    );
    let deep = ProcessTable::new((1..=40).map(|pid| entry(pid, pid - 1, 0, 0, "x")).collect());
    assert_eq!(deep.ancestors(40).len(), 24);
}

#[test]
fn hook_agent_is_the_nearest_matching_ancestor_with_details_filled() {
    let table = ProcessTable::new(vec![
        win(10, 1, "pwsh"),
        win(12, 10, "node"),
        win(13, 12, "cmd"),
        win(14, 13, "tarmac"),
    ]);
    let details = |pid: u32| ProcessDetails {
        argv: (pid == 12).then(|| {
            vec![
                "node".into(),
                "C:\\npm\\node_modules\\@anthropic-ai\\claude-code\\cli.js".into(),
            ]
        }),
        ..ProcessDetails::default()
    };
    assert_eq!(
        agent_ancestor(&table, 14, details, |process| TestAgents.is_agent(process)),
        Some(12)
    );
    assert_eq!(
        agent_ancestor(&table, 14, |_| ProcessDetails::default(), |_| false),
        None
    );
}

#[test]
fn hook_agent_is_windows_only() {
    if !cfg!(windows) {
        assert_eq!(hook_agent(std::process::id(), |_| true), None);
    }
}

#[test]
fn missing_or_init_roots_never_produce_a_foreground() {
    assert_eq!(foreground(0, &TestAgents), None);
    assert_eq!(foreground(1, &TestAgents), None);
    assert_eq!(foreground(999_999_999, &TestAgents), None);
    assert_eq!(process_details(0), ProcessDetails::default());
    assert_eq!(process_started_at(1), None);
}

#[test]
fn snapshot_contains_this_process_and_its_parent() {
    let table = ProcessTable::snapshot().unwrap();
    let me = table
        .get(std::process::id())
        .expect("current process is listed");
    assert!(me.started_at.is_some());
    #[cfg(unix)]
    {
        let parent = std::os::unix::process::parent_id();
        assert_eq!(me.ppid, parent);
        assert!(table.get(parent).is_some(), "parent process is listed");
        assert_eq!(
            process_started_at(me.pid),
            me.started_at,
            "start time is stable across probes"
        );
    }
    let details = process_details(me.pid);
    assert!(details.argv.is_some_and(|argv| !argv.is_empty()));
    assert!(details.executable.is_some());
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(details.cwd.as_deref(), cwd.to_str());
}

/// A child process that is killed and reaped when dropped.
#[cfg(unix)]
struct Child(std::process::Child);

#[cfg(unix)]
impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
#[test]
fn a_spawned_child_is_a_descendant_with_its_cwd_and_argv() {
    let dir = crate::test_support::temp_dir();
    let child = Child(
        std::process::Command::new("sleep")
            .arg("30")
            .current_dir(dir.path())
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    // Until exec, the child still shows this test binary's command line.
    assert!(
        wait_for(|| process_details(pid)
            .argv
            .is_some_and(|argv| argv[0] == "sleep")),
        "child executed sleep"
    );
    let table = ProcessTable::snapshot().unwrap();
    let descendants: Vec<u32> = table
        .descendants(std::process::id())
        .iter()
        .map(|process| process.pid)
        .collect();
    assert!(descendants.contains(&pid), "{descendants:?}");
    assert_eq!(table.get(pid).unwrap().ppid, std::process::id());
    assert_eq!(
        table.ancestors(pid).first().map(|process| process.pid),
        Some(std::process::id())
    );
    let details = process_details(pid);
    assert_eq!(
        details.argv,
        Some(vec!["sleep".to_owned(), "30".to_owned()])
    );
    assert_eq!(details.cwd.as_deref(), dir.path().to_str());
    assert!(
        details
            .executable
            .is_some_and(|file| file.ends_with("sleep"))
    );
}

/// Runs `script` under `/bin/sh` as the session leader of a new PTY and kills its session on drop.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod pty {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    pub struct Session {
        pub child: std::process::Child,
        _master: OwnedFd,
    }

    impl Session {
        pub fn start(script: &str) -> Self {
            let (mut master, mut slave) = (-1, -1);
            // SAFETY: both outputs are live c_ints; name, termios and winsize may be null.
            let status = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            assert_eq!(status, 0, "openpty");
            // SAFETY: openpty returned two new descriptors that nothing else owns.
            let (master, slave) =
                unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", script])
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave));
            // SAFETY: setsid and ioctl are async-signal-safe and touch only the child's own state.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            Self {
                child: command.spawn().unwrap(),
                _master: master,
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            // The shell called setsid, so its PID is the session ID of everything it started.
            let session = i32::try_from(self.child.id()).unwrap();
            let table = super::ProcessTable::snapshot().unwrap_or_default();
            for process in table
                .entries()
                .iter()
                .filter(|process| super::is_in_session(process.pid, session))
            {
                // SAFETY: kill takes no pointers; the PID belongs to this test's own session.
                unsafe { libc::kill(i32::try_from(process.pid).unwrap(), libc::SIGKILL) };
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Whether `pid` belongs to session `session` (field 6 of `/proc/<pid>/stat`).
#[cfg(target_os = "linux")]
fn is_in_session(pid: u32, session: i32) -> bool {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let fields: Vec<&str> = text[text.rfind(')').map_or(0, |end| end + 1)..]
        .split_whitespace()
        .collect();
    fields.get(3).and_then(|value| value.parse::<i32>().ok()) == Some(session)
}

#[cfg(unix)]
fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
    for _ in 0..200 {
        if condition() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

#[cfg(target_os = "linux")]
#[test]
fn pty_without_job_control_reports_the_shell() {
    let session = pty::Session::start("sleep 30; true");
    let root = session.child.id();
    let tree_ready = || {
        ProcessTable::snapshot()
            .unwrap()
            .descendants(root)
            .iter()
            .any(|process| process.command == "sleep")
    };
    assert!(wait_for(tree_ready), "sleep started");
    let found = foreground(root, &TestAgents).expect("foreground");
    assert_eq!(
        found.process.pid, root,
        "a foreground shell's ungrouped children may be background jobs"
    );
    assert_eq!(found.process.command, "sh");
    assert!(found.tree.iter().any(|process| process.command == "sleep"));
}

#[cfg(target_os = "linux")]
#[test]
fn pty_foreground_follows_the_terminal_process_group() {
    let dir = crate::test_support::temp_dir();
    let script = format!("cd '{}' && set -m && sleep 30; true", dir.path().display());
    let session = pty::Session::start(&script);
    let root = session.child.id();
    let moved = || {
        let table = ProcessTable::snapshot().unwrap();
        let sleep = table
            .descendants(root)
            .into_iter()
            .find(|process| process.command == "sleep")
            .cloned();
        sleep.filter(|sleep| {
            table
                .get(root)
                .is_some_and(|shell| same_id(sleep.pid, shell.tpgid))
        })
    };
    assert!(
        wait_for(|| moved().is_some()),
        "job control moved sleep to the foreground"
    );
    let sleep = moved().unwrap();
    assert_eq!(sleep.pgid, i32::try_from(sleep.pid).unwrap());

    let found = foreground(root, &TestAgents).expect("foreground");
    assert_eq!(found.process.pid, sleep.pid);
    assert_eq!(
        found.process.argv,
        Some(vec!["sleep".to_owned(), "30".to_owned()])
    );
    assert_eq!(found.cwd.as_deref(), dir.path().to_str());
    assert_eq!(found.tree.first().map(|process| process.pid), Some(root));

    // An agent between the shell and the foreground group keeps ownership.
    struct ShellIsAgent;
    impl AgentClassifier for ShellIsAgent {
        fn is_agent(&self, process: &ProcessEntry) -> bool {
            process.command == "sh"
        }
        fn unwraps_to(&self, _: &ProcessEntry, _: &ProcessEntry) -> bool {
            false
        }
    }
    assert_eq!(
        foreground(root, &ShellIsAgent).map(|found| found.process.pid),
        Some(root)
    );
}
