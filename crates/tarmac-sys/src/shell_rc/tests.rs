use super::*;
use crate::test_support::temp_dir;

const USER_SNIPPET: &str = "# Load keys before starting tmux.
if [[ -z \"$TMUX\" ]] && [[ -z \"$SSH_CONNECTION\" ]] && command -v tmux >/dev/null 2>&1; then
  exec tmux new-session
fi
export PATH=\"$HOME/bin:$PATH\"
";

fn kinds(changes: &[RcChange]) -> Vec<(usize, ChangeKind)> {
    changes
        .iter()
        .map(|change| (change.line, change.kind))
        .collect()
}

#[test]
fn guards_the_common_if_block_auto_start_and_reverts_it_byte_for_byte() {
    let result = guard_text(USER_SNIPPET);
    assert_eq!(kinds(&result.changes), [(2, ChangeKind::If)]);
    assert_eq!(
        result.text.split('\n').nth(1).unwrap(),
        "if [[ -z \"$TARMAC_SESSION_ID\" ]] && [[ -z \"$TMUX\" ]] && [[ -z \"$SSH_CONNECTION\" ]] && command -v tmux >/dev/null 2>&1; then # tarmac-app"
    );
    assert_eq!(result.unrecognized, []);
    assert!(
        guard_text(&result.text).changes.is_empty(),
        "already guarded text is left alone"
    );
    let (reverted, changes) = unguard_text(&result.text);
    assert_eq!(reverted, USER_SNIPPET);
    assert_eq!(changes.len(), 1);
}

#[test]
fn wraps_one_line_auto_starts_and_oh_my_zsh_autostart_keeping_indentation_and_comments() {
    let text = "  [ -z \"$TMUX\" ] && exec tmux new -A -s main # auto\nZSH_TMUX_AUTOSTART=true\nplugins=(git tmux)\n";
    let result = guard_text(text);
    assert_eq!(
        kinds(&result.changes),
        [(1, ChangeKind::Wrap), (2, ChangeKind::Wrap)]
    );
    let lines: Vec<&str> = result.text.split('\n').take(6).collect();
    assert_eq!(
        lines,
        [
            "  if [[ -z \"$TARMAC_SESSION_ID\" ]]; then # tarmac-app",
            "  [ -z \"$TMUX\" ] && exec tmux new -A -s main # auto",
            "  fi # tarmac-app",
            "if [[ -z \"$TARMAC_SESSION_ID\" ]]; then # tarmac-app",
            "ZSH_TMUX_AUTOSTART=true",
            "fi # tarmac-app",
        ]
    );
    assert!(guard_text(&result.text).changes.is_empty());
    assert_eq!(unguard_text(&result.text).0, text);
}

#[test]
fn single_line_if_blocks_are_guarded_in_place() {
    let result = guard_text("if [[ -z $TMUX ]]; then exec tmux; fi\n");
    assert_eq!(kinds(&result.changes), [(1, ChangeKind::If)]);
    assert_eq!(
        unguard_text(&result.text).0,
        "if [[ -z $TMUX ]]; then exec tmux; fi\n"
    );
}

#[test]
fn reports_launches_it_cannot_guard_safely_and_ignores_non_launches() {
    let text = [
        "if [ -z \"$TMUX\" ] || [ \"$FORCE\" = 1 ]; then",
        "  tmux attach",
        "fi",
        "exec tmux",
        "alias t=\"tmux attach\"",
        "# exec tmux",
        "tmux ls >/dev/null 2>&1",
        "if [[ -n $TMUX ]]; then echo inside; fi",
        "echo \"$TMUX_PANE\"",
    ]
    .join("\n");
    let result = guard_text(&text);
    assert_eq!(result.changes, []);
    assert_eq!(
        result
            .unrecognized
            .iter()
            .map(|item| item.line)
            .collect::<Vec<_>>(),
        [1, 4]
    );
    assert_eq!(result.unrecognized[1].text, "exec tmux");
    assert_eq!(result.text, text);
}

#[test]
fn crlf_files_are_never_edited() {
    let result = guard_text("if [[ -z \"$TMUX\" ]]; then\r\n  exec tmux\r\nfi\r\n");
    assert_eq!(result.changes, []);
    assert_eq!(result.unrecognized.len(), 1);
}

#[test]
fn launch_rule_matches_v3_command_positions() {
    for line in [
        "tmux",
        "  tmux new",
        "exec tmux",
        "command tmux attach",
        "x; tmux",
        "a && tmux",
        "a || exec  tmux",
        "(tmux)",
        "{ tmux; }",
        "! tmux",
        "if true; then tmux; fi",
        "while x; do tmux; done",
        "if x; then :; else tmux; fi",
        "thenexec tmux",
        "tmux -2",
        "tmux lsx",
        "tmux list-",
    ] {
        assert!(launch(line), "{line}");
    }
    for line in [
        "",
        "mytmux",
        "/usr/bin/tmux",
        "echo tmux",
        "undo tmux",
        "tmux-start",
        "tmuxinator",
        "tmux ls",
        "tmux  has-session -t main",
        "tmux list-sessions",
        "tmux -V",
        "exectmux",
    ] {
        assert!(!launch(line), "{line}");
    }
}

#[test]
fn small_rules_match_their_v3_expressions() {
    assert!(tmux_var("[ -z \"$TMUX\" ]") && tmux_var("${TMUX:-}") && tmux_var("$TMUX"));
    assert!(!tmux_var("$TMUX_PANE") && !tmux_var("$TMUXX") && !tmux_var("TMUX") && !tmux_var("$"));
    assert!(
        omz_autostart("export ZSH_TMUX_AUTOSTART='true' # on")
            && omz_autostart("  ZSH_TMUX_AUTOSTART=\"true\"")
    );
    assert!(
        !omz_autostart("ZSH_TMUX_AUTOSTART=false")
            && !omz_autostart("ZSH_TMUX_AUTOSTART=true x")
            && !omz_autostart("exportZSH_TMUX_AUTOSTART=true")
    );
    assert!(
        ends_with_fi("if x; then y; fi")
            && ends_with_fi("fi # done")
            && !ends_with_fi("if x; then fix")
            && !ends_with_fi("wifi")
    );
    assert!(starts_with_fi("  fi") && starts_with_fi("fi;") && !starts_with_fi("file"));
    assert_eq!(
        without_if_condition("  if [ -z $TMUX ]; then tmux; fi"),
        "then tmux; fi"
    );
    assert_eq!(without_if_condition("if a;b; then tmux"), "then tmux");
    assert_eq!(without_if_condition("tmux"), "tmux");
    assert_eq!(condition("if a || b; then x"), "if a || b");
    assert_eq!(condition("if a; thenx; then y"), "if a; thenx");
    assert!(continued("if a \\  ") && !continued("if a"));
}

#[test]
fn unguard_leaves_unmarked_and_partial_edits_alone() {
    let text = "if [[ -z \"$TARMAC_SESSION_ID\" ]] && x; then\nif [[ -z \"$TARMAC_SESSION_ID\" ]]; then # tarmac-app\ntmux\n";
    let (reverted, changes) = unguard_text(text);
    assert_eq!(
        reverted, text,
        "no marker on line 1; line 2 has no closing line"
    );
    assert!(changes.is_empty());
}

fn run_shell(shell: &str, text: &str, env: &[(&str, &str)], home: &Path) -> String {
    let mut command = std::process::Command::new(shell);
    // No startup files: only the guarded text itself runs.
    match shell {
        "zsh" => command.arg("-f"),
        _ => command.args(["--norc", "--noprofile"]),
    };
    let output = command
        .args(["-c", text])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn guarded_snippets_skip_only_inside_tarmac() {
    let home = temp_dir();
    for shell in ["bash", "zsh"] {
        if !["/bin", "/usr/bin"]
            .iter()
            .any(|dir| Path::new(dir).join(shell).exists())
        {
            continue;
        }
        // A function stands in for the tmux binary so the guarded launch lines really run.
        let source = "tmux() { echo \"START-$1\"; }\nif [[ -z \"$TMUX\" ]] && true; then\n  tmux IF\nfi\n[[ -z \"$TMUX\" ]] && tmux INLINE\ntrue\n";
        let guarded = guard_text(source);
        assert_eq!(guarded.changes.len(), 2, "{shell}");
        assert_eq!(
            run_shell(shell, &guarded.text, &[], home.path()),
            "START-IF\nSTART-INLINE\n",
            "{shell}"
        );
        assert_eq!(
            run_shell(
                shell,
                &guarded.text,
                &[("TARMAC_SESSION_ID", "session")],
                home.path()
            ),
            "",
            "{shell}"
        );
        assert_eq!(
            run_shell(
                shell,
                &guarded.text,
                &[("TMUX", "/tmp/tmux,1,0")],
                home.path()
            ),
            "",
            "{shell}"
        );
    }
}

#[cfg(unix)]
#[test]
fn plan_and_apply_edit_through_symlinks_keep_mode_back_up_and_refuse_stale_plans() {
    use std::os::unix::fs::PermissionsExt;
    let home = temp_dir();
    let home = home.path();
    let dotfiles = home.join("dotfiles");
    fs::create_dir(&dotfiles).unwrap();
    let real = dotfiles.join("zshrc");
    fs::write(&real, USER_SNIPPET).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
    std::os::unix::fs::symlink(&real, home.join(".zshrc")).unwrap();
    fs::write(home.join(".zprofile"), "export EDITOR=vim\n").unwrap();

    let plan = plan_shell_rc("/usr/bin/zsh", Operation::Install, home, None).unwrap();
    assert_eq!(plan.files.len(), 1);
    assert!(plan.files[0].symlink);
    assert_eq!(plan.files[0].target, real);

    let backups = home.join("backups");
    let applied = apply_shell_rc(&plan, &backups).unwrap();
    assert_eq!(applied.changed, [home.join(".zshrc")]);
    assert!(
        fs::symlink_metadata(home.join(".zshrc"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink kept"
    );
    assert_eq!(
        fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert!(
        fs::read_to_string(&real)
            .unwrap()
            .contains("TARMAC_SESSION_ID")
    );
    assert_eq!(
        fs::read_to_string(&applied.backups[0]).unwrap(),
        USER_SNIPPET
    );
    assert_eq!(
        fs::metadata(&backups).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(matches!(
        apply_shell_rc(&plan, &backups),
        Err(Error::ChangedSincePlan(_))
    ));

    let undo = plan_shell_rc("/usr/bin/zsh", Operation::Uninstall, home, None).unwrap();
    apply_shell_rc(&undo, &backups).unwrap();
    assert_eq!(fs::read_to_string(&real).unwrap(), USER_SNIPPET);
    assert_eq!(fs::read_dir(&backups).unwrap().count(), 2);
    assert_eq!(
        plan_shell_rc("/usr/bin/zsh", Operation::Uninstall, home, None)
            .unwrap()
            .files,
        []
    );
    let fish = plan_shell_rc("/usr/bin/fish", Operation::Install, home, None).unwrap();
    assert_eq!(
        fish.unsupported.as_deref(),
        Some("暂不支持 fish 的启动文件")
    );
    assert_eq!(
        plan_shell_rc("", Operation::Install, home, None)
            .unwrap()
            .unsupported
            .as_deref(),
        Some("暂不支持 unknown 的启动文件")
    );
    let leftovers: Vec<_> = fs::read_dir(&dotfiles)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(leftovers, ["zshrc"], "no temporary files remain");
}

#[test]
fn zsh_uses_an_absolute_zdotdir_and_bash_ignores_it() {
    let home = temp_dir();
    let zdot = home.path().join("zdot");
    fs::create_dir(&zdot).unwrap();
    fs::write(zdot.join(".zshrc"), "exec tmux\n").unwrap();
    fs::write(home.path().join(".bashrc"), "exec tmux\n").unwrap();
    let zsh = plan_shell_rc("zsh", Operation::Install, home.path(), Some(&zdot)).unwrap();
    assert_eq!(
        zsh.files
            .iter()
            .map(|file| file.file.clone())
            .collect::<Vec<_>>(),
        [zdot.join(".zshrc")]
    );
    assert_eq!(zsh.files[0].unrecognized.len(), 1);
    let relative = plan_shell_rc(
        "zsh",
        Operation::Install,
        home.path(),
        Some(Path::new("zdot")),
    )
    .unwrap();
    assert!(
        relative.files.is_empty(),
        "a relative ZDOTDIR falls back to home"
    );
    let bash = plan_shell_rc("/bin/bash", Operation::Install, home.path(), Some(&zdot)).unwrap();
    assert_eq!(
        bash.files
            .iter()
            .map(|file| file.file.clone())
            .collect::<Vec<_>>(),
        [home.path().join(".bashrc")]
    );
}

#[test]
fn apply_rejects_invalid_plans_and_relative_backup_directories() {
    let home = temp_dir();
    let plan = RcPlan {
        version: 2,
        operation: Operation::Install,
        shell: "zsh".into(),
        files: vec![],
        unsupported: None,
    };
    assert!(matches!(
        apply_shell_rc(&plan, home.path()),
        Err(Error::InvalidPlan)
    ));
    let plan = RcPlan { version: 1, ..plan };
    assert!(matches!(
        apply_shell_rc(&plan, Path::new("backups")),
        Err(Error::RelativeBackupDir)
    ));
    assert_eq!(
        apply_shell_rc(&plan, home.path()).unwrap(),
        Applied::default()
    );
}

#[test]
fn a_plan_whose_changes_do_not_match_the_content_is_refused() {
    let home = temp_dir();
    fs::write(home.path().join(".zshrc"), USER_SNIPPET).unwrap();
    let mut plan = plan_shell_rc("zsh", Operation::Install, home.path(), None).unwrap();
    plan.files[0].changes[0].after = vec!["tampered".into()];
    assert!(matches!(
        apply_shell_rc(&plan, &home.path().join("b")),
        Err(Error::PlanMismatch(_))
    ));
    assert_eq!(
        fs::read_to_string(home.path().join(".zshrc")).unwrap(),
        USER_SNIPPET
    );
}

#[test]
fn oversized_and_non_regular_startup_files_are_errors() {
    let home = temp_dir();
    fs::create_dir(home.path().join(".zshrc")).unwrap();
    assert!(matches!(
        plan_shell_rc("zsh", Operation::Install, home.path(), None),
        Err(Error::NotRegularFile(_))
    ));
    fs::remove_dir(home.path().join(".zshrc")).unwrap();
    fs::write(home.path().join(".zshenv"), vec![b'#'; 1024 * 1024 + 1]).unwrap();
    assert!(matches!(
        plan_shell_rc("zsh", Operation::Install, home.path(), None),
        Err(Error::TooLarge(_))
    ));
}

#[test]
fn plans_serialize_with_v3_field_names() {
    let home = temp_dir();
    fs::write(home.path().join(".bashrc"), USER_SNIPPET).unwrap();
    let plan = plan_shell_rc("bash", Operation::Install, home.path(), None).unwrap();
    let json = serde_json::to_value(&plan).unwrap();
    assert_eq!(json["version"], 1);
    assert_eq!(json["operation"], "install");
    assert_eq!(json["files"][0]["changes"][0]["kind"], "if");
    assert_eq!(
        json["files"][0]["beforeHash"].as_str().map(str::len),
        Some(64)
    );
    assert!(json.get("unsupported").is_none());
    let back: RcPlan = serde_json::from_value(json).unwrap();
    assert_eq!(back, plan);
}

#[test]
fn backup_names_follow_iso_timestamps() {
    assert_eq!(iso_stamp(0), "1970-01-01T00-00-00-000Z");
    assert_eq!(iso_stamp(1_709_210_096_789), "2024-02-29T12-34-56-789Z");
    assert_eq!(iso_stamp(951_782_400_000), "2000-02-29T00-00-00-000Z");
}

#[test]
fn hash_is_sha256_hex() {
    assert_eq!(
        hash("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}
