//! Git status and diff through the system `git` (section 14.6). Repository configuration could
//! start other programs, so fsmonitor, external diff drivers and textconv are switched off, and
//! no command that runs hooks is used. `GIT_OPTIONAL_LOCKS=0` keeps the index lock free for the
//! agents working in the same repository.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};

use tarmac_proto::{
    FS_BINARY_SNIFF_BYTES, FsErrorCode, GIT_DIFF_MAX_BYTES, GIT_LOG_DEFAULT_LIMIT,
    GIT_LOG_MAX_LIMIT, GIT_SHOW_MAX_BYTES, GIT_STATUS_MAX_FILES, GitCommitFileStatus, GitCommitRef,
    GitCommitSummary, GitDiffResult, GitFile, GitFileStatus, GitLogResult, GitRefKind, GitShowFile,
    GitShowResult, GitStatusResult, valid_git_hash,
};

use super::{FsFailure, FsResult};

/// Upper bound of HEAD ancestors fetched to mark `on_current` in `--all` view.
const GIT_CURRENT_ANCESTOR_CAP: usize = 4_000;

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
fn truncate(text: String) -> (String, bool) {
    truncate_to(text, GIT_DIFF_MAX_BYTES)
}

fn truncate_to(mut text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let cut = text[..cut].rfind('\n').map_or(cut, |at| at + 1);
    text.truncate(cut);
    (text, true)
}

fn current_branch(root: &Path) -> Option<String> {
    let output = git(root)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

fn current_branch_commits(root: &Path) -> HashSet<String> {
    let Ok(output) = git(root)
        .args([
            "rev-list",
            &format!("--max-count={GIT_CURRENT_ANCESTOR_CAP}"),
            "HEAD",
            "--",
        ])
        .stderr(Stdio::null())
        .output()
    else {
        return HashSet::new();
    };
    if !output.status.success() {
        return HashSet::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_refs(decor: &str) -> Vec<GitCommitRef> {
    let mut refs = Vec::new();
    for raw in decor.split(", ").map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(target) = raw.strip_prefix("HEAD -> ") {
            let branch = target.strip_prefix("refs/heads/").unwrap_or(target);
            refs.push(GitCommitRef {
                name: format!("HEAD -> {branch}"),
                kind: GitRefKind::Head,
            });
        } else if raw == "HEAD" {
            refs.push(GitCommitRef {
                name: "HEAD".to_owned(),
                kind: GitRefKind::Head,
            });
        } else if let Some(tag) = raw.strip_prefix("tag: ") {
            let name = tag.strip_prefix("refs/tags/").unwrap_or(tag);
            refs.push(GitCommitRef {
                name: name.to_owned(),
                kind: GitRefKind::Tag,
            });
        } else if let Some(remote) = raw.strip_prefix("refs/remotes/") {
            if remote.ends_with("/HEAD") {
                continue;
            }
            refs.push(GitCommitRef {
                name: remote.to_owned(),
                kind: GitRefKind::Remote,
            });
        } else if let Some(branch) = raw.strip_prefix("refs/heads/") {
            refs.push(GitCommitRef {
                name: branch.to_owned(),
                kind: GitRefKind::Branch,
            });
        }
    }
    refs
}

/// Read-only commit history in topological order (spec sections 14.3 and 14.6).
pub fn log(
    root: &Path,
    all_branches: bool,
    limit: Option<u32>,
    after: Option<&str>,
) -> FsResult<GitLogResult> {
    if let Some(anchor) = after
        && !valid_git_hash(anchor)
    {
        return Err(FsFailure::new(
            FsErrorCode::BadPath,
            "invalid git commit hash",
        ));
    }
    let page_limit = match limit {
        Some(0) => {
            return Err(FsFailure::new(
                FsErrorCode::Limit,
                "git-log limit must be between 1 and 200",
            ));
        }
        Some(n) if n > GIT_LOG_MAX_LIMIT => {
            return Err(FsFailure::new(
                FsErrorCode::Limit,
                "git-log limit must be between 1 and 200",
            ));
        }
        Some(n) => n as usize,
        None => GIT_LOG_DEFAULT_LIMIT as usize,
    };
    if prefix(root).is_none() {
        return Ok(GitLogResult {
            available: false,
            branch: None,
            commits: Vec::new(),
            next_after: None,
            truncated: false,
        });
    }
    let branch = current_branch(root);
    let current_set = if all_branches {
        Some(current_branch_commits(root))
    } else {
        None
    };

    let mut command = git(root);
    command.args([
        "log",
        "--topo-order",
        "--decorate=full",
        "--format=%x1e%H%x1f%P%x1f%D%x1f%an%x1f%ct%x1f%s",
    ]);
    if after.is_none() {
        // One extra commit tells whether another page follows.
        command.arg(format!("-n{}", page_limit + 1));
    }
    if all_branches {
        command.args(["--exclude=refs/stash", "--all"]);
    } else {
        command.arg("HEAD");
    }
    // Ends the revisions so a file named like a revision (`HEAD`) is never ambiguous.
    command.arg("--");
    let Ok(mut child) = command.stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return Ok(GitLogResult {
            available: false,
            branch: None,
            commits: Vec::new(),
            next_after: None,
            truncated: false,
        });
    };

    let anchor_lower = after.map(str::to_ascii_lowercase);
    let mut past_anchor = anchor_lower.is_none();
    let mut commits = Vec::new();
    let mut has_more = false;

    // Streams one commit per line, so a page after `after` stops reading as soon as it is full
    // instead of formatting the whole history.
    let lines = child
        .stdout
        .take()
        .map(|stdout| BufReader::new(stdout).split(b'\n'));
    for line in lines.into_iter().flatten() {
        let Ok(line) = line else {
            break;
        };
        let line = String::from_utf8_lossy(&line);
        let Some(record) = line.trim_end_matches('\r').strip_prefix('\x1e') else {
            continue;
        };
        let mut fields = record.splitn(6, '\x1f');
        let (Some(hash), Some(parents_raw), Some(decor), Some(author), Some(ts_raw), Some(subject)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        let hash = hash.trim();
        if hash.is_empty() {
            continue;
        }
        if !past_anchor {
            if let Some(anchor) = &anchor_lower
                && hash.to_ascii_lowercase().starts_with(anchor)
            {
                past_anchor = true;
            }
            continue;
        }
        if commits.len() >= page_limit {
            has_more = true;
            break;
        }
        let parents = parents_raw.split_whitespace().map(str::to_owned).collect();
        let on_current = current_set.as_ref().is_none_or(|set| set.contains(hash));
        commits.push(GitCommitSummary {
            hash: hash.to_owned(),
            parents,
            refs: parse_refs(decor),
            author: author.to_owned(),
            timestamp_sec: ts_raw.trim().parse::<i64>().unwrap_or(0),
            subject: subject.to_owned(),
            on_current,
        });
    }
    if has_more {
        // The page is full; `git` may still be walking the rest of the history.
        let _ = child.kill();
    }
    let finished = child.wait().is_ok_and(|status| status.success());
    if !has_more && !finished && commits.is_empty() {
        // Unborn HEAD / empty repository: git is available, history is simply empty.
        return Ok(GitLogResult {
            available: true,
            branch,
            commits: Vec::new(),
            next_after: None,
            truncated: false,
        });
    }
    if !past_anchor {
        return Err(FsFailure::new(
            FsErrorCode::NotFound,
            "git-log anchor commit not found",
        ));
    }

    let next_after = has_more
        .then(|| commits.last().map(|c| c.hash.clone()))
        .flatten();
    Ok(GitLogResult {
        available: true,
        branch,
        commits,
        next_after,
        truncated: has_more,
    })
}

fn map_commit_file_status(code: &str) -> GitCommitFileStatus {
    match code.as_bytes().first().copied() {
        Some(b'A' | b'C') => GitCommitFileStatus::A,
        Some(b'D') => GitCommitFileStatus::D,
        Some(b'R') => GitCommitFileStatus::R,
        _ => GitCommitFileStatus::M,
    }
}

fn parse_name_status_z(stdout: &[u8]) -> Vec<(String, GitCommitFileStatus)> {
    let mut files = Vec::new();
    let mut parts = stdout.split(|&b| b == 0).filter(|part| !part.is_empty());
    while let Some(status_bytes) = parts.next() {
        let code = String::from_utf8_lossy(status_bytes);
        let first = code.as_bytes().first().copied().unwrap_or(b'M');
        let status = map_commit_file_status(&code);
        let path = if matches!(first, b'R' | b'C') {
            let _old = parts.next();
            parts.next()
        } else {
            parts.next()
        };
        if let Some(path) = path {
            let path = String::from_utf8_lossy(path).into_owned();
            if !path.is_empty() {
                files.push((path, status));
            }
        }
    }
    files
}

fn split_patch_sections(patch: &str) -> Vec<(String, String, bool, u32, u32)> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            starts.push(offset);
        }
        offset += line.len();
    }
    let mut sections = Vec::with_capacity(starts.len());
    for (idx, &start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(patch.len());
        let chunk = &patch[start..end];
        let mut path = extract_diff_header_path(chunk).unwrap_or_default();
        let mut binary = false;
        let mut added = 0u32;
        let mut removed = 0u32;
        // Header lines only come before the first hunk; inside hunks a content line such as a
        // removed `-- comment` (`--- comment`) must count as a change, not as a header.
        let mut in_hunk = false;
        for line in chunk.lines() {
            if in_hunk {
                if line.starts_with('+') {
                    added = added.saturating_add(1);
                } else if line.starts_with('-') {
                    removed = removed.saturating_add(1);
                }
            } else if line.starts_with("@@") {
                in_hunk = true;
            } else if let Some(renamed) = line.strip_prefix("rename to ") {
                path = unquote_git_path(renamed);
            } else if let Some(b_path) = line.strip_prefix("+++ b/") {
                path = unquote_git_path(b_path);
            } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                binary = true;
            }
        }
        sections.push((path, chunk.to_owned(), binary, added, removed));
    }
    sections
}

fn extract_diff_header_path(chunk: &str) -> Option<String> {
    let first_line = chunk.lines().next()?;
    let rest = first_line.strip_prefix("diff --git ")?;
    let (_, b_part) = rest.rsplit_once(" b/")?;
    Some(unquote_git_path(b_part))
}

fn unquote_git_path(raw: &str) -> String {
    raw.trim()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw.trim())
        .to_owned()
}

/// Read-only single commit metadata and per-file unified diff (spec sections 14.3 and 14.6).
pub fn show(root: &Path, hash: &str) -> FsResult<GitShowResult> {
    if !valid_git_hash(hash) {
        return Err(FsFailure::new(
            FsErrorCode::BadPath,
            "invalid git commit hash",
        ));
    }
    if prefix(root).is_none() {
        return Err(FsFailure::new(
            FsErrorCode::NotFound,
            "not a git repository",
        ));
    }
    let meta_out = git(root)
        .args([
            "show",
            "--no-patch",
            "--format=%H%x1f%P%x1f%an%x1f%ct%x1f%s%x1f%b",
            hash,
            "--",
        ])
        .stderr(Stdio::null())
        .output()
        .map_err(|error| FsFailure::new(FsErrorCode::Io, error.to_string()))?;
    if !meta_out.status.success() {
        return Err(FsFailure::new(FsErrorCode::NotFound, "commit not found"));
    }
    let meta_text = String::from_utf8_lossy(&meta_out.stdout);
    let mut fields = meta_text.splitn(6, '\x1f');
    let (Some(full_hash), Some(parents_raw), Some(author), Some(ts_raw), Some(subject), body_raw) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(FsFailure::new(FsErrorCode::Io, "malformed git metadata"));
    };
    let body = body_raw
        .map(|b| b.trim_end_matches(['\r', '\n']).to_owned())
        .filter(|b| !b.is_empty());

    // `--relative` (run in the project root) leaves out changes outside the project and gives
    // paths relative to it, like `git-status` does with the work tree prefix.
    let status_out = git(root)
        .args([
            "show",
            "--relative",
            "--format=",
            "--name-status",
            "-z",
            "-m",
            "--first-parent",
            "--find-renames",
            hash,
            "--",
        ])
        .stderr(Stdio::null())
        .output()
        .map_err(|error| FsFailure::new(FsErrorCode::Io, error.to_string()))?;
    let name_statuses = if status_out.status.success() {
        parse_name_status_z(&status_out.stdout)
    } else {
        Vec::new()
    };

    // Read patch with a bounded cap to avoid buffering huge generated blobs.
    let read_cap = GIT_SHOW_MAX_BYTES + 256 * 1024;
    let mut child = git(root)
        .args([
            "show",
            "--relative",
            "--format=",
            "--patch",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            "-m",
            "--first-parent",
            "-U3",
            hash,
            "--",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| FsFailure::new(FsErrorCode::Io, error.to_string()))?;
    let mut patch_bytes = Vec::new();
    let mut stream_truncated = false;
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout
            .by_ref()
            .take(read_cap as u64 + 1)
            .read_to_end(&mut patch_bytes);
        if patch_bytes.len() > read_cap {
            patch_bytes.truncate(read_cap);
            stream_truncated = true;
            let _ = child.kill();
        }
    }
    let _ = child.wait();

    let patch_text = String::from_utf8_lossy(&patch_bytes);
    let sections = split_patch_sections(&patch_text);
    let mut patch_by_path: HashMap<String, (String, bool, u32, u32)> = HashMap::new();
    for (path, diff, binary, added, removed) in sections {
        if !path.is_empty() {
            patch_by_path.insert(path, (diff, binary, added, removed));
        }
    }

    let mut files = Vec::new();
    let mut remaining = GIT_SHOW_MAX_BYTES;
    let mut any_truncated = stream_truncated;

    if name_statuses.is_empty() {
        for (path, (diff, binary, added, removed)) in patch_by_path {
            let (diff, cut) = truncate_to(diff, remaining);
            remaining = remaining.saturating_sub(diff.len());
            any_truncated |= cut;
            files.push(GitShowFile {
                path,
                status: GitCommitFileStatus::M,
                added,
                removed,
                diff,
                binary,
                truncated: cut,
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
    } else {
        for (path, status) in name_statuses {
            let (raw_diff, binary, added, removed) = patch_by_path
                .remove(&path)
                .unwrap_or_else(|| (String::new(), false, 0, 0));
            let (diff, mut cut) = truncate_to(raw_diff, remaining);
            remaining = remaining.saturating_sub(diff.len());
            if stream_truncated && diff.is_empty() && !binary {
                cut = true;
            }
            any_truncated |= cut;
            files.push(GitShowFile {
                path,
                status,
                added,
                removed,
                diff,
                binary,
                truncated: cut,
            });
        }
    }

    Ok(GitShowResult {
        hash: full_hash.trim().to_owned(),
        parents: parents_raw.split_whitespace().map(str::to_owned).collect(),
        author: author.to_owned(),
        timestamp_sec: ts_raw.trim().parse::<i64>().unwrap_or(0),
        subject: subject.trim_end_matches(['\r', '\n']).to_owned(),
        body,
        files,
        truncated: any_truncated,
    })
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

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Jane Doe")
            .env("GIT_AUTHOR_EMAIL", "jane@example.com")
            .env("GIT_COMMITTER_NAME", "Jane Doe")
            .env("GIT_COMMITTER_EMAIL", "jane@example.com")
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn log_and_show_handle_branches_merges_pagination_empty_and_non_repo() {
        let non_repo = tempfile::tempdir().unwrap();
        let res = log(non_repo.path(), true, None, None).unwrap();
        assert!(!res.available);
        assert!(res.commits.is_empty());
        assert_eq!(
            show(non_repo.path(), "0123456").unwrap_err().code,
            FsErrorCode::NotFound
        );

        // Invalid hashes and out-of-range limits fail before spawning git.
        assert_eq!(
            log(non_repo.path(), true, Some(0), None).unwrap_err().code,
            FsErrorCode::Limit
        );
        assert_eq!(
            log(non_repo.path(), true, Some(201), None)
                .unwrap_err()
                .code,
            FsErrorCode::Limit
        );
        assert_eq!(
            log(non_repo.path(), true, Some(10), Some("--all"))
                .unwrap_err()
                .code,
            FsErrorCode::BadPath
        );
        assert_eq!(
            show(non_repo.path(), "--exec=evil").unwrap_err().code,
            FsErrorCode::BadPath
        );

        let repo = tempfile::tempdir().unwrap();
        run_git(repo.path(), &["init", "-b", "main"]);

        // Empty repository with no commits returns available: true, commits: [].
        let empty = log(repo.path(), true, None, None).unwrap();
        assert!(empty.available);
        assert!(empty.commits.is_empty());

        // Base commit on main.
        fs::write(repo.path().join("README.md"), "# Demo\nline1\n").unwrap();
        run_git(repo.path(), &["add", "README.md"]);
        run_git(repo.path(), &["commit", "-m", "init: readme"]);
        run_git(repo.path(), &["tag", "v0.1.0"]);

        // Branch feat/ui adds a file and modifies README.
        run_git(repo.path(), &["checkout", "-b", "feat/ui"]);
        fs::write(repo.path().join("widget.rs"), "pub fn ring() {}\n").unwrap();
        run_git(repo.path(), &["add", "widget.rs"]);
        run_git(
            repo.path(),
            &["commit", "-m", "feat: add ring", "-m", "Detailed body line"],
        );
        let feat_hash = run_git(repo.path(), &["rev-parse", "HEAD"]);

        // Side branch that is NOT merged into main.
        run_git(repo.path(), &["checkout", "main"]);
        run_git(repo.path(), &["checkout", "-b", "feat/side"]);
        fs::write(repo.path().join("side.txt"), "side work\n").unwrap();
        run_git(repo.path(), &["add", "side.txt"]);
        run_git(repo.path(), &["commit", "-m", "chore: side branch"]);
        let side_hash = run_git(repo.path(), &["rev-parse", "HEAD"]);

        // Back on main, add a commit then merge feat/ui with --no-ff.
        run_git(repo.path(), &["checkout", "main"]);
        fs::write(repo.path().join("README.md"), "# Demo\nline1\nline2\n").unwrap();
        run_git(repo.path(), &["add", "README.md"]);
        run_git(repo.path(), &["commit", "-m", "docs: update readme"]);
        run_git(
            repo.path(),
            &["merge", "--no-ff", "feat/ui", "-m", "merge feat/ui"],
        );
        let merge_hash = run_git(repo.path(), &["rev-parse", "HEAD"]);

        // All branches log includes side_hash (on_current = false) and merge_hash (2 parents).
        let all = log(repo.path(), true, Some(10), None).unwrap();
        assert!(all.available);
        assert_eq!(all.branch.as_deref(), Some("main"));
        assert!(!all.truncated);
        assert_eq!(all.commits.len(), 5);
        let merge_entry = all.commits.iter().find(|c| c.hash == merge_hash).unwrap();
        assert_eq!(merge_entry.parents.len(), 2);
        assert!(merge_entry.on_current);
        assert!(
            merge_entry
                .refs
                .iter()
                .any(|r| r.kind == GitRefKind::Head && r.name == "HEAD -> main")
        );
        let side_entry = all.commits.iter().find(|c| c.hash == side_hash).unwrap();
        assert!(!side_entry.on_current);
        assert!(
            side_entry
                .refs
                .iter()
                .any(|r| r.kind == GitRefKind::Branch && r.name == "feat/side")
        );

        // Current branch only excludes side_hash.
        let current_only = log(repo.path(), false, Some(10), None).unwrap();
        assert_eq!(current_only.commits.len(), 4);
        assert!(current_only.commits.iter().all(|c| c.on_current));
        assert!(!current_only.commits.iter().any(|c| c.hash == side_hash));

        // Pagination with `limit: 2` and `after` reconstructs the exact all-branches order.
        let page1 = log(repo.path(), true, Some(2), None).unwrap();
        assert!(page1.truncated);
        assert_eq!(page1.commits.len(), 2);
        let page2 = log(repo.path(), true, Some(2), page1.next_after.as_deref()).unwrap();
        assert!(page2.truncated);
        assert_eq!(page2.commits.len(), 2);
        let page3 = log(repo.path(), true, Some(2), page2.next_after.as_deref()).unwrap();
        assert!(!page3.truncated);
        assert_eq!(page3.commits.len(), 1);
        let combined: Vec<&str> = page1
            .commits
            .iter()
            .chain(&page2.commits)
            .chain(&page3.commits)
            .map(|c| c.hash.as_str())
            .collect();
        let expected: Vec<&str> = all.commits.iter().map(|c| c.hash.as_str()).collect();
        assert_eq!(combined, expected);

        // `show` returns metadata, body, and per-file unified diff for regular and merge commits.
        let shown = show(repo.path(), &feat_hash[..8]).unwrap();
        assert_eq!(shown.hash, feat_hash);
        assert_eq!(shown.subject, "feat: add ring");
        assert_eq!(shown.body.as_deref(), Some("Detailed body line"));
        assert!(!shown.truncated);
        assert_eq!(shown.files.len(), 1);
        assert_eq!(shown.files[0].path, "widget.rs");
        assert_eq!(shown.files[0].status, GitCommitFileStatus::A);
        assert_eq!(shown.files[0].added, 1);
        assert_eq!(shown.files[0].removed, 0);
        assert!(shown.files[0].diff.contains("+pub fn ring() {}"));

        let merge_shown = show(repo.path(), &merge_hash).unwrap();
        assert_eq!(merge_shown.parents.len(), 2);
        assert_eq!(merge_shown.files.len(), 1);
        assert_eq!(merge_shown.files[0].path, "widget.rs");

        // Unknown commit hash returns NotFound.
        assert_eq!(
            show(repo.path(), "deadbeef").unwrap_err().code,
            FsErrorCode::NotFound
        );

        // A pagination anchor that no longer exists is reported instead of ending history.
        assert_eq!(
            log(repo.path(), true, Some(2), Some("deadbeef"))
                .unwrap_err()
                .code,
            FsErrorCode::NotFound
        );
    }

    #[test]
    fn show_stays_inside_a_subdirectory_project_and_counts_header_like_lines() {
        let repo = tempfile::tempdir().unwrap();
        run_git(repo.path(), &["init", "-b", "main"]);
        let web = repo.path().join("apps/web");
        fs::create_dir_all(web.join("src")).unwrap();
        fs::create_dir_all(repo.path().join("services")).unwrap();
        fs::write(web.join("src/a.sql"), "select 1;\n-- note\n").unwrap();
        fs::write(repo.path().join("services/api.go"), "package api\n").unwrap();
        run_git(repo.path(), &["add", "."]);
        run_git(repo.path(), &["commit", "-m", "init"]);

        // One commit changes a file inside the project and one outside it. Inside, it removes a
        // `-- note` line and adds a line `++ b/other`, which look like diff headers in the patch.
        fs::write(web.join("src/a.sql"), "select 1;\n++ b/other\n").unwrap();
        fs::write(repo.path().join("services/api.go"), "package api\n// x\n").unwrap();
        run_git(repo.path(), &["commit", "-am", "edit both"]);
        let hash = run_git(repo.path(), &["rev-parse", "HEAD"]);

        let shown = show(&web, &hash).unwrap();
        assert_eq!(shown.files.len(), 1);
        assert_eq!(shown.files[0].path, "src/a.sql");
        assert_eq!(shown.files[0].added, 1);
        assert_eq!(shown.files[0].removed, 1);
        assert!(shown.files[0].diff.contains("+++ b/src/a.sql"));
        assert!(!shown.files[0].diff.contains("api.go"));

        // From the repository top the same commit lists both files.
        let top = show(repo.path(), &hash).unwrap();
        let paths: Vec<&str> = top.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["apps/web/src/a.sql", "services/api.go"]);
    }

    #[test]
    fn log_skips_stash_and_is_not_confused_by_a_file_named_head() {
        let repo = tempfile::tempdir().unwrap();
        run_git(repo.path(), &["init", "-b", "main"]);
        fs::write(repo.path().join("HEAD"), "a file named like the revision\n").unwrap();
        run_git(repo.path(), &["add", "--", "HEAD"]);
        run_git(repo.path(), &["commit", "-m", "init"]);
        fs::write(repo.path().join("HEAD"), "work in progress\n").unwrap();
        run_git(repo.path(), &["stash"]);

        let current = log(repo.path(), false, None, None).unwrap();
        assert_eq!(current.commits.len(), 1);
        assert_eq!(current.commits[0].subject, "init");

        let all = log(repo.path(), true, None, None).unwrap();
        assert_eq!(all.commits.len(), 1);
        assert!(all.commits[0].on_current);
    }
}
