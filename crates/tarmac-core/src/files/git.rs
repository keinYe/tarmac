//! Git status and diff through the system `git` (section 14.6). Repository configuration could
//! start other programs, so fsmonitor, external diff drivers and textconv are switched off, and
//! no command that runs hooks is used. `GIT_OPTIONAL_LOCKS=0` keeps the index lock free for the
//! agents working in the same repository.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use tarmac_proto::{
    FS_BINARY_SNIFF_BYTES, GIT_DIFF_MAX_BYTES, GIT_STATUS_MAX_FILES, GitDiffResult, GitFile,
    GitFileStatus, GitStatusResult,
};

fn git(root: &Path) -> Command {
    let mut command = tarmac_sys::process::background_command("git");
    command
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .args([
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotepath=false",
        ]);
    command
}

/// The project's path below the work tree top (`git rev-parse --show-prefix`), or `None` when
/// `git` is missing or the root is not inside a work tree.
fn prefix(root: &Path) -> Option<String> {
    let output = git(root)
        .args(["rev-parse", "--is-inside-work-tree", "--show-prefix"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    if lines.next()? != "true" {
        return None;
    }
    Some(lines.next().unwrap_or("").to_owned())
}

pub fn available(root: &Path) -> bool {
    prefix(root).is_some()
}

fn unavailable() -> GitStatusResult {
    GitStatusResult {
        available: false,
        branch: None,
        files: Vec::new(),
        truncated: false,
    }
}

/// Staged and unstaged changes against HEAD together; untracked and newly added files are `U`.
pub fn status(root: &Path) -> GitStatusResult {
    let Some(prefix) = prefix(root) else {
        return unavailable();
    };
    let Ok(output) = git(root)
        .args([
            "-c",
            "status.renames=false",
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--branch",
            "--",
            ".",
        ])
        .stderr(Stdio::null())
        .output()
    else {
        return unavailable();
    };
    if !output.status.success() {
        return unavailable();
    }
    let mut result = parse_status(&output.stdout, &prefix);
    result.available = true;
    result
}

fn map_xy(x: u8, y: u8) -> Option<GitFileStatus> {
    if x == b'A' {
        // Added then deleted in the work tree: nothing against HEAD.
        return (y != b'D').then_some(GitFileStatus::U);
    }
    if x == b'D' || y == b'D' {
        return Some(GitFileStatus::D);
    }
    Some(GitFileStatus::M)
}

/// Parses `git status --porcelain=v2 -z --branch`; paths are made relative to the project by
/// stripping `prefix` (the project's place in the work tree).
fn parse_status(stdout: &[u8], prefix: &str) -> GitStatusResult {
    let mut branch = None;
    let mut files = Vec::new();
    let mut truncated = false;
    let mut records = stdout.split(|&b| b == 0);
    while let Some(record) = records.next() {
        let text = String::from_utf8_lossy(record);
        let (status, path) = if let Some(head) = text.strip_prefix("# branch.head ") {
            if head != "(detached)" {
                branch = Some(head.to_owned());
            }
            continue;
        } else if let Some(path) = text.strip_prefix("? ") {
            (Some(GitFileStatus::U), path.to_owned())
        } else if text.starts_with("1 ") || text.starts_with("2 ") || text.starts_with("u ") {
            let fields = match text.as_bytes()[0] {
                b'1' => 9,
                b'2' => 10,
                _ => 11,
            };
            let mut parts = text.splitn(fields, ' ');
            let xy = parts.nth(1).unwrap_or("..").as_bytes().to_vec();
            let path = parts.last().unwrap_or("").to_owned();
            if text.starts_with("2 ") {
                // The original path of a rename follows as its own record.
                records.next();
            }
            let status = if text.starts_with("u ") {
                Some(GitFileStatus::M)
            } else {
                map_xy(
                    xy.first().copied().unwrap_or(b'.'),
                    xy.get(1).copied().unwrap_or(b'.'),
                )
            };
            (status, path)
        } else {
            continue;
        };
        let Some(status) = status else { continue };
        let Some(path) = path.strip_prefix(prefix) else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        if files.len() >= GIT_STATUS_MAX_FILES {
            truncated = true;
            break;
        }
        files.push(GitFile {
            path: path.to_owned(),
            status,
        });
    }
    GitStatusResult {
        available: true,
        branch,
        files,
        truncated,
    }
}

/// Unified diff of `rel` against HEAD; untracked files (and repositories without HEAD) get an
/// all-added diff built from the file itself.
pub fn diff(root: &Path, rel: &str) -> GitDiffResult {
    if prefix(root).is_some()
        && let Ok(output) = git(root)
            .args([
                "diff",
                "HEAD",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "-U3",
                "--",
                rel,
            ])
            .stderr(Stdio::null())
            .output()
        && output.status.success()
        && !output.stdout.is_empty()
    {
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let binary = text.lines().any(|line| line.starts_with("Binary files "));
        let (diff, truncated) = truncate(text);
        return GitDiffResult {
            diff,
            binary,
            truncated,
        };
    }
    added_diff(root, rel)
}

fn added_diff(root: &Path, rel: &str) -> GitDiffResult {
    let mut path = root.to_path_buf();
    for segment in rel.split('/') {
        path.push(segment);
    }
    let Ok(mut file) = fs::File::open(&path) else {
        return GitDiffResult {
            diff: String::new(),
            binary: false,
            truncated: false,
        };
    };
    let mut data = Vec::new();
    let _ = file
        .by_ref()
        .take(GIT_DIFF_MAX_BYTES as u64 + 1)
        .read_to_end(&mut data);
    if data[..data.len().min(FS_BINARY_SNIFF_BYTES)].contains(&0) {
        return GitDiffResult {
            diff: format!("Binary files /dev/null and b/{rel} differ\n"),
            binary: true,
            truncated: false,
        };
    }
    let text = String::from_utf8_lossy(&data);
    let lines: Vec<&str> = text.lines().collect();
    let mut diff = format!(
        "--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    );
    for line in lines {
        diff.push('+');
        diff.push_str(line);
        diff.push('\n');
    }
    let (diff, truncated) = truncate(diff);
    GitDiffResult {
        diff,
        binary: false,
        truncated,
    }
}

/// Cuts `text` to [`GIT_DIFF_MAX_BYTES`] at a line boundary.
fn truncate(mut text: String) -> (String, bool) {
    if text.len() <= GIT_DIFF_MAX_BYTES {
        return (text, false);
    }
    let mut cut = GIT_DIFF_MAX_BYTES;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let cut = text[..cut].rfind('\n').map_or(cut, |at| at + 1);
    text.truncate(cut);
    (text, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_v2_records_map_to_head_relative_states() {
        let out = b"# branch.oid abc\0# branch.head main\0\
1 .M N... 100644 100644 100644 aa bb src/sensor.rs\0\
1 A. N... 000000 100644 100644 00 bb src/new.rs\0\
1 AD N... 000000 100644 000000 00 bb src/gone.rs\0\
1 D. N... 100644 000000 000000 aa 00 src/legacy.rs\0\
1 .D N... 100644 100644 000000 aa aa README.md\0\
u UU N... 100644 100644 100644 100644 a b c src/conflict.rs\0\
? notes/todo.txt\0\
? other/x.txt\0";
        let result = parse_status(out, "");
        assert_eq!(result.branch.as_deref(), Some("main"));
        let pairs: Vec<(&str, GitFileStatus)> = result
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("src/sensor.rs", GitFileStatus::M),
                ("src/new.rs", GitFileStatus::U),
                ("src/legacy.rs", GitFileStatus::D),
                ("README.md", GitFileStatus::D),
                ("src/conflict.rs", GitFileStatus::M),
                ("notes/todo.txt", GitFileStatus::U),
                ("other/x.txt", GitFileStatus::U),
            ]
        );
        let nested = parse_status(out, "src/");
        let paths: Vec<&str> = nested.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["sensor.rs", "new.rs", "legacy.rs", "conflict.rs"]
        );
    }

    #[test]
    fn paths_with_spaces_and_renames_parse_whole() {
        let out = b"1 .M N... 100644 100644 100644 aa bb dir/a file.rs\0\
2 R. N... 100644 100644 100644 aa bb R100 new name.rs\0old name.rs\0\
? last.rs\0";
        let result = parse_status(out, "");
        let paths: Vec<&str> = result.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["dir/a file.rs", "new name.rs", "last.rs"]);
    }

    #[test]
    fn long_diffs_are_cut_at_a_line_boundary() {
        let line = "+".to_owned() + &"x".repeat(99) + "\n";
        let text = line.repeat(GIT_DIFF_MAX_BYTES / 100 + 10);
        let (cut, truncated) = truncate(text);
        assert!(truncated);
        assert!(cut.len() <= GIT_DIFF_MAX_BYTES);
        assert!(cut.ends_with('\n'));
    }
}
