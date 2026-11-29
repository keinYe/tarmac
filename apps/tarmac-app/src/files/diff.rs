//! Line diffs shown read-only in the file browser (docs/app-rust-spec.md section 15.3): the
//! conflict diff between the disk version and the editor, computed here with `similar`, and
//! the Git diff of a changed file, parsed from the unified diff `git-diff` returns.

use similar::{ChangeTag, TextDiff};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Same,
    Added,
    Removed,
    /// Unchanged lines left out between two hunks; in a Git diff, the hunk header.
    Gap,
}

/// A parsed Git diff with its counts; `hunks` are the indexes of the hunk headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedDiff {
    pub lines: Vec<DiffLine>,
    pub hunks: Vec<usize>,
    pub added: usize,
    pub removed: usize,
}

/// Parses a unified diff (one file). Lines before the first `@@` (file headers) are skipped,
/// as are `\ No newline at end of file` markers.
pub fn parse_unified(text: &str) -> ParsedDiff {
    let mut parsed = ParsedDiff::default();
    let (mut old, mut new) = (0usize, 0usize);
    let mut in_hunk = false;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(header) = line.strip_prefix("@@") {
            let Some((ranges, rest)) = header.split_once("@@") else {
                continue;
            };
            let mut parts = ranges.split_whitespace();
            let start = |part: Option<&str>, sign: char| {
                part.and_then(|p| p.strip_prefix(sign))
                    .and_then(|p| p.split(',').next())
                    .and_then(|n| n.parse::<usize>().ok())
            };
            let (Some(o), Some(n)) = (start(parts.next(), '-'), start(parts.next(), '+')) else {
                continue;
            };
            old = o;
            new = n;
            in_hunk = true;
            parsed.hunks.push(parsed.lines.len());
            parsed.lines.push(DiffLine {
                kind: LineKind::Gap,
                old: None,
                new: None,
                text: rest.trim().to_owned(),
            });
            continue;
        }
        if !in_hunk || line.starts_with('\\') {
            continue;
        }
        let (kind, body) = match line.chars().next() {
            Some('+') => (LineKind::Added, &line[1..]),
            Some('-') => (LineKind::Removed, &line[1..]),
            Some(' ') => (LineKind::Same, &line[1..]),
            // A trailing empty line of the text, or the next file's header.
            _ => continue,
        };
        let (old_no, new_no) = match kind {
            LineKind::Added => {
                parsed.added += 1;
                new += 1;
                (None, Some(new - 1))
            }
            LineKind::Removed => {
                parsed.removed += 1;
                old += 1;
                (Some(old - 1), None)
            }
            _ => {
                old += 1;
                new += 1;
                (Some(old - 1), Some(new - 1))
            }
        };
        parsed.lines.push(DiffLine {
            kind,
            old: old_no,
            new: new_no,
            text: body.to_owned(),
        });
    }
    parsed
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    /// 1-based line numbers in the old and new text.
    pub old: Option<usize>,
    pub new: Option<usize>,
    pub text: String,
}

/// Unified diff of `old` and `new` with `context` unchanged lines around each change.
pub fn unified(old: &str, new: &str, context: usize) -> Vec<DiffLine> {
    let diff = TextDiff::from_lines(old, new);
    let mut lines = Vec::new();
    for (index, group) in diff.grouped_ops(context).iter().enumerate() {
        if index > 0 {
            lines.push(DiffLine {
                kind: LineKind::Gap,
                old: None,
                new: None,
                text: String::new(),
            });
        }
        for op in group {
            for change in diff.iter_changes(op) {
                let kind = match change.tag() {
                    ChangeTag::Equal => LineKind::Same,
                    ChangeTag::Insert => LineKind::Added,
                    ChangeTag::Delete => LineKind::Removed,
                };
                let text = change.value().trim_end_matches(['\n', '\r']).to_owned();
                lines.push(DiffLine {
                    kind,
                    old: change.old_index().map(|i| i + 1),
                    new: change.new_index().map(|i| i + 1),
                    text,
                });
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_keeps_context_and_marks_gaps() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let new = "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nk\n";
        let lines = unified(old, new, 1);
        let shown: Vec<(LineKind, &str)> =
            lines.iter().map(|l| (l.kind, l.text.as_str())).collect();
        assert_eq!(
            shown,
            [
                (LineKind::Same, "a"),
                (LineKind::Removed, "b"),
                (LineKind::Added, "B"),
                (LineKind::Same, "c"),
                (LineKind::Gap, ""),
                (LineKind::Same, "j"),
                (LineKind::Added, "k"),
            ]
        );
        assert_eq!((lines[1].old, lines[1].new), (Some(2), None));
        assert_eq!((lines[2].old, lines[2].new), (None, Some(2)));
        assert!(unified("same\n", "same\n", 3).is_empty());
    }

    #[test]
    fn git_unified_diffs_parse_with_numbers_hunks_and_counts() {
        let text = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@ fn main\n one\n-two\n+TWO\n three\n@@ -10,2 +10,3 @@\n ten\n+ten and a half\n eleven\n\\ No newline at end of file\n";
        let parsed = parse_unified(text);
        assert_eq!(parsed.hunks, [0, 5]);
        assert_eq!((parsed.added, parsed.removed), (2, 1));
        assert_eq!(parsed.lines[0].text, "fn main");
        let two = &parsed.lines[2];
        assert_eq!(
            (two.kind, two.old, two.new, two.text.as_str()),
            (LineKind::Removed, Some(2), None, "two")
        );
        let added = &parsed.lines[3];
        assert_eq!(
            (added.kind, added.old, added.new),
            (LineKind::Added, None, Some(2))
        );
        let half = &parsed.lines[7];
        assert_eq!(
            (half.kind, half.new, half.text.as_str()),
            (LineKind::Added, Some(11), "ten and a half")
        );
        assert_eq!(parsed.lines.last().unwrap().text, "eleven");
        assert_eq!(parse_unified(""), ParsedDiff::default());
    }

    #[test]
    fn a_new_file_diff_counts_every_line_as_added() {
        let parsed = parse_unified("--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,2 @@\n+a\n+b\n");
        assert_eq!((parsed.added, parsed.removed), (2, 0));
        assert_eq!(parsed.lines[1].new, Some(1));
        assert_eq!(parsed.lines[2].new, Some(2));
    }

    #[test]
    fn line_endings_do_not_count_as_changes_in_the_shown_text() {
        let lines = unified("x\r\ny\r\n", "x\r\nz\r\n", 3);
        assert!(lines.iter().all(|l| !l.text.ends_with('\r')));
    }

    /// Runs `git` in `dir` without the user's configuration.
    fn git(dir: &std::path::Path, args: &[&str]) -> Option<String> {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    #[test]
    fn parsed_git_diffs_match_git_numstat() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        if git(root, &["init", "-q"]).is_none() {
            eprintln!("git is not available; skipped");
            return;
        }
        let base: String = (1..=60).map(|i| format!("line {i}\n")).collect();
        std::fs::write(root.join("a.txt"), &base).unwrap();
        std::fs::write(root.join("gone.txt"), "x\ny\n").unwrap();
        std::fs::write(root.join("中文.md"), "一\n二\n").unwrap();
        git(root, &["add", "-A"]).unwrap();
        git(root, &["commit", "-q", "-m", "base"]).unwrap();
        // Two separate hunks, a deletion, a new file and a non-ASCII edit.
        let edited = base
            .replace("line 3\n", "line three\n")
            .replace("line 50\n", "line 50\nline 50b\n")
            .replace("line 55\n", "");
        std::fs::write(root.join("a.txt"), edited).unwrap();
        std::fs::remove_file(root.join("gone.txt")).unwrap();
        std::fs::write(root.join("中文.md"), "一\n贰\n三\n").unwrap();
        for path in ["a.txt", "gone.txt", "中文.md"] {
            let text = git(root, &["diff", "HEAD", "--", path]).unwrap();
            let numstat = git(root, &["diff", "--numstat", "HEAD", "--", path]).unwrap();
            let mut fields = numstat.split_whitespace();
            let added: usize = fields.next().unwrap().parse().unwrap();
            let removed: usize = fields.next().unwrap().parse().unwrap();
            let parsed = parse_unified(&text);
            assert_eq!((parsed.added, parsed.removed), (added, removed), "{path}");
            let hunks = text.lines().filter(|l| l.starts_with("@@")).count();
            assert_eq!(parsed.hunks.len(), hunks, "{path}");
        }
        let parsed = parse_unified(&git(root, &["diff", "HEAD", "--", "a.txt"]).unwrap());
        let three = parsed
            .lines
            .iter()
            .find(|l| l.text == "line three")
            .unwrap();
        assert_eq!((three.kind, three.new), (LineKind::Added, Some(3)));
        let gone = parsed.lines.iter().find(|l| l.text == "line 55").unwrap();
        assert_eq!((gone.kind, gone.old), (LineKind::Removed, Some(55)));
    }
}
