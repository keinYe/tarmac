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

/// How a diff is laid out (section 15.11); persisted as `diffLayout` in `ui-state.json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DiffLayout {
    #[default]
    Unified,
    Split,
}

/// Narrowest diff area that shows two columns side by side.
pub const SPLIT_MIN_WIDTH: f32 = 800.0;

impl DiffLayout {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "unified" => Some(Self::Unified),
            "split" => Some(Self::Split),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::Split => "split",
        }
    }

    /// The layout shown in an area `width` px wide; the stored preference stays as it is.
    pub fn fitted(self, width: f32) -> Self {
        if width < SPLIT_MIN_WIDTH {
            Self::Unified
        } else {
            self
        }
    }
}

/// A diff ready to be shown; `hunks` are the indexes of the hunk headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedDiff {
    pub lines: Vec<DiffLine>,
    pub hunks: Vec<usize>,
    pub added: usize,
    pub removed: usize,
    /// The rows of the side-by-side layout.
    pub split: Vec<SplitRow>,
    /// Index of the line that needs the most columns.
    pub widest: usize,
}

impl ParsedDiff {
    pub fn from_lines(lines: Vec<DiffLine>) -> Self {
        let count = |kind| lines.iter().filter(|l| l.kind == kind).count();
        let hunks = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.kind == LineKind::Gap)
            .map(|(index, _)| index)
            .collect();
        let widest = lines
            .iter()
            .enumerate()
            .max_by_key(|(_, l)| columns(&l.text))
            .map_or(0, |(index, _)| index);
        Self {
            hunks,
            added: count(LineKind::Added),
            removed: count(LineKind::Removed),
            split: split_rows(&lines),
            widest,
            lines,
        }
    }

    /// The largest line number shown.
    pub fn last_number(&self) -> usize {
        let last =
            |number: fn(&DiffLine) -> Option<usize>| self.lines.iter().rev().find_map(number);
        last(|l| l.old).max(last(|l| l.new)).unwrap_or(0)
    }
}

/// One row of the side-by-side layout: indexes into the diff's lines, `None` where a side has
/// nothing to show. Unchanged lines and hunk headers are on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitRow {
    pub old: Option<usize>,
    pub new: Option<usize>,
}

/// Pairs each run of removed lines with the run of added lines right after it, in order; the
/// longer run leaves blanks on the other side.
pub fn split_rows(lines: &[DiffLine]) -> Vec<SplitRow> {
    let mut rows = Vec::with_capacity(lines.len());
    let mut at = 0;
    while at < lines.len() {
        let run = |from: usize, kind: LineKind| {
            let rest = lines[from..].iter();
            rest.take_while(|l| l.kind == kind).count()
        };
        let removed = run(at, LineKind::Removed);
        let added = run(at + removed, LineKind::Added);
        if removed + added == 0 {
            rows.push(SplitRow {
                old: Some(at),
                new: Some(at),
            });
            at += 1;
            continue;
        }
        rows.extend((0..removed.max(added)).map(|i| SplitRow {
            old: (i < removed).then_some(at + i),
            new: (i < added).then_some(at + removed + i),
        }));
        at += removed + added;
    }
    rows
}

/// Columns a tab advances to a multiple of.
const TAB_COLUMNS: usize = 4;

/// Columns `text` takes in a monospaced font, counting every non-ASCII character as two. Only
/// used to pick the widest line, which is then measured.
fn columns(text: &str) -> usize {
    if text.is_ascii() {
        return text.len();
    }
    text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

/// `text` with its tabs as spaces, so that a line is as wide as its characters.
fn expand_tabs(text: &str) -> String {
    if !text.contains('\t') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 8 * TAB_COLUMNS);
    let mut column = 0;
    for c in text.chars() {
        if c == '\t' {
            let spaces = TAB_COLUMNS - column % TAB_COLUMNS;
            out.extend(std::iter::repeat_n(' ', spaces));
            column += spaces;
        } else {
            out.push(c);
            column += if c.is_ascii() { 1 } else { 2 };
        }
    }
    out
}

/// Parses a unified diff (one file). Lines before the first `@@` (file headers) are skipped,
/// as are `\ No newline at end of file` markers.
pub fn parse_unified(text: &str) -> ParsedDiff {
    let mut lines = Vec::new();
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
            lines.push(DiffLine {
                kind: LineKind::Gap,
                old: None,
                new: None,
                text: expand_tabs(rest.trim()),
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
                new += 1;
                (None, Some(new - 1))
            }
            LineKind::Removed => {
                old += 1;
                (Some(old - 1), None)
            }
            _ => {
                old += 1;
                new += 1;
                (Some(old - 1), Some(new - 1))
            }
        };
        lines.push(DiffLine {
            kind,
            old: old_no,
            new: new_no,
            text: expand_tabs(body),
        });
    }
    ParsedDiff::from_lines(lines)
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
                let text = expand_tabs(change.value().trim_end_matches(['\n', '\r']));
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

    /// The rows of `diff` as (old text, new text), `None` for a blank side.
    fn pairs(diff: &str) -> Vec<(Option<String>, Option<String>)> {
        let parsed = parse_unified(diff);
        let text = |index: Option<usize>| index.map(|i| parsed.lines[i].text.clone());
        let rows = parsed.split.iter();
        rows.map(|row| (text(row.old), text(row.new))).collect()
    }

    #[test]
    fn removed_and_added_runs_pair_in_order_and_leave_blanks() {
        let some = |s: &str| Some(s.to_owned());
        // Two removed against three added, then three against one, around shared context.
        assert_eq!(
            pairs("@@ -1,8 +1,7 @@ fn a\n one\n-a\n-b\n+A\n+B\n+C\n two\n-x\n-y\n-z\n+X\n three\n"),
            [
                (some("fn a"), some("fn a")),
                (some("one"), some("one")),
                (some("a"), some("A")),
                (some("b"), some("B")),
                (None, some("C")),
                (some("two"), some("two")),
                (some("x"), some("X")),
                (some("y"), None),
                (some("z"), None),
                (some("three"), some("three")),
            ]
        );
        // Only added, only removed; the marker of a missing final newline does not split a run.
        assert_eq!(
            pairs("@@ -0,0 +1,2 @@\n+a\n+b\n"),
            [(some(""), some("")), (None, some("a")), (None, some("b"))]
        );
        assert_eq!(
            pairs("@@ -1,2 +0,0 @@\n-a\n-b\n"),
            [(some(""), some("")), (some("a"), None), (some("b"), None)]
        );
        assert_eq!(
            pairs("@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n"),
            [(some(""), some("")), (some("a"), some("b"))]
        );
        // A change at the end of one hunk does not pair with one at the start of the next.
        assert_eq!(
            pairs("@@ -1 +0,0 @@\n-a\n@@ -9,0 +9 @@\n+b\n"),
            [
                (some(""), some("")),
                (some("a"), None),
                (some(""), some("")),
                (None, some("b"))
            ]
        );
        assert!(pairs("").is_empty());
        assert!(pairs("diff --git a/e b/e\nnew file mode 100644\n").is_empty());
    }

    #[test]
    fn every_line_is_on_its_side_exactly_once_and_in_order() {
        let old: String = (0..200).map(|i| format!("{}\n", i % 7)).collect();
        let new: String = (0..220).map(|i| format!("{}\n", i % 5)).collect();
        let lines = unified(&old, &new, 3);
        let rows = split_rows(&lines);
        let side = |hidden: LineKind| -> Vec<usize> {
            let shown = lines.iter().enumerate().filter(|(_, l)| l.kind != hidden);
            shown.map(|(index, _)| index).collect()
        };
        let old_side: Vec<usize> = rows.iter().filter_map(|r| r.old).collect();
        let new_side: Vec<usize> = rows.iter().filter_map(|r| r.new).collect();
        assert_eq!(old_side, side(LineKind::Added));
        assert_eq!(new_side, side(LineKind::Removed));
        assert!(rows.iter().all(|r| r.old.is_some() || r.new.is_some()));
    }

    #[test]
    fn a_narrow_area_falls_back_to_the_unified_layout() {
        assert_eq!(DiffLayout::Split.fitted(799.9), DiffLayout::Unified);
        assert_eq!(DiffLayout::Split.fitted(800.0), DiffLayout::Split);
        assert_eq!(DiffLayout::Unified.fitted(2000.0), DiffLayout::Unified);
        for layout in [DiffLayout::Unified, DiffLayout::Split] {
            assert_eq!(DiffLayout::parse(layout.as_str()), Some(layout));
        }
        assert_eq!(DiffLayout::parse("columns"), None);
    }

    #[test]
    fn tabs_are_shown_as_spaces_and_the_widest_line_is_known() {
        let parsed = parse_unified("@@ -8,3 +98,3 @@\n \tx\n-ab\ty\n+一二\tz\n");
        let texts: Vec<&str> = parsed.lines[1..].iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["    x", "ab  y", "一二    z"]);
        assert_eq!(parsed.widest, 3);
        assert_eq!(parsed.last_number(), 99);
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
