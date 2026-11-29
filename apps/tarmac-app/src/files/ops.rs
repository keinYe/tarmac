//! File operations and session links (docs/app-rust-spec.md section 15.5), the pure parts:
//! the text inserted as a reference, which sessions can take it, names for create and
//! rename, and paths recognized in terminal text.

use tarmac_proto::{Activity, SessionInfo};

use crate::remote::config::split_id;
use crate::sidebar::model::{base_name, live_dir, session_row};

/// Characters refused in file names on every platform (section 15.5).
const BAD_NAME_CHARS: [char; 9] = ['\\', '/', ':', '*', '?', '"', '<', '>', '|'];

/// A session listed under "insert reference to".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub session_id: String,
    pub instance_id: String,
    /// The foreground process the text is written to (`RemoteText.expectPid`).
    pub expect_pid: u32,
    pub host: String,
    /// The session's project directory: the reference is relative when it is the file's.
    pub root: String,
    pub label: String,
    /// Why the session cannot take it, when it cannot.
    pub disabled: Option<&'static str>,
}

fn activity_label(activity: Option<Activity>) -> &'static str {
    match activity {
        Some(Activity::Working | Activity::Running) => "运行中",
        Some(Activity::Permission) => "待确认",
        Some(Activity::Waiting) => "等待输入",
        Some(Activity::Idle) | None => "空闲",
        Some(Activity::Exited) => "已退出",
    }
}

/// Every live session as a target for a file of `file_host`; sessions on other hosts, whose
/// foreground is unknown, or controlled by another window (`yielded`) are listed disabled.
pub fn targets(
    sessions: &[SessionInfo],
    file_host: &str,
    yielded: impl Fn(&str) -> bool,
) -> Vec<Target> {
    let mut out: Vec<Target> = sessions
        .iter()
        .filter(|s| s.alive)
        .map(|s| {
            let host = split_id(&s.session_id).0.to_owned();
            let row = session_row(s, false);
            let root = live_dir(s).to_owned();
            let label = format!(
                "{} · {} · {}",
                row.name,
                base_name(&root),
                activity_label(row.activity)
            );
            let expect_pid = s.foreground.as_ref().map_or(0, |fg| fg.pid);
            let disabled = if host != file_host {
                Some("不在同一台主机")
            } else if yielded(&s.session_id) {
                Some("正由另一个窗口控制")
            } else if expect_pid <= 1 {
                Some("状态未知")
            } else {
                None
            };
            Target {
                session_id: s.session_id.clone(),
                instance_id: s.instance_id.clone(),
                expect_pid,
                host,
                root,
                label,
                disabled,
            }
        })
        .collect();
    out.sort_by(|a, b| (a.disabled.is_some(), &a.label).cmp(&(b.disabled.is_some(), &b.label)));
    out
}

/// `path` under `root` with the root's separator style.
pub fn absolute(root: &str, path: &str) -> String {
    let windows = root.contains('\\') && !root.contains('/');
    if windows {
        format!(
            "{}\\{}",
            root.trim_end_matches('\\'),
            path.replace('/', "\\")
        )
    } else {
        format!("{}/{}", root.trim_end_matches('/'), path)
    }
}

/// The inserted text: relative to the session's project when it is the file's project,
/// absolute otherwise; `lines` (1-based, inclusive) add `:a` or `:a-b`; a trailing space.
pub fn reference(
    file_root: &str,
    path: &str,
    lines: Option<(u32, u32)>,
    target_root: &str,
) -> String {
    let same = file_root.trim_end_matches(['/', '\\']) == target_root.trim_end_matches(['/', '\\']);
    let mut text = if same {
        path.to_owned()
    } else {
        absolute(file_root, path)
    };
    match lines {
        Some((a, b)) if a == b => text.push_str(&format!(":{a}")),
        Some((a, b)) => text.push_str(&format!(":{}-{}", a.min(b), a.max(b))),
        None => {}
    }
    text.push(' ');
    text
}

/// A name for create or rename: one segment, none of the refused characters, not taken.
pub fn check_name(name: &str, siblings: &[String], current: Option<&str>) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("名称不能为空".to_owned());
    }
    if name == "." || name == ".." {
        return Err("名称无效".to_owned());
    }
    if let Some(bad) = name
        .chars()
        .find(|c| BAD_NAME_CHARS.contains(c) || c.is_control())
    {
        let shown = if bad.is_control() {
            "控制字符".to_owned()
        } else {
            format!("「{bad}」")
        };
        return Err(format!("名称不能包含{shown}"));
    }
    if Some(name) != current && siblings.iter().any(|s| s == name) {
        return Err(format!("已存在名为「{name}」的文件或文件夹"));
    }
    Ok(())
}

/// The parent directory of a project path ("" for the root).
pub fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `dir/name`, or `name` at the root.
pub fn child(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// `path` after renaming `from` to `to`, when `path` is `from` or inside it.
pub fn renamed(path: &str, from: &str, to: &str) -> Option<String> {
    if path == from {
        Some(to.to_owned())
    } else {
        path.strip_prefix(from)
            .and_then(|rest| rest.strip_prefix('/'))
            .map(|rest| format!("{to}/{rest}"))
    }
}

/// A path written in terminal text: char columns `start..end` of the whole match, the path
/// and an optional 1-based line and column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRef {
    pub start: usize,
    pub end: usize,
    pub path: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

fn path_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | '@' | '~')
}

/// Candidates for project paths in one line of terminal text: `a/b.rs`, `a/b.rs:42`,
/// `a/b.rs:42:7`, and bare file names with an extension. Whether they exist is checked by
/// the caller against the project's file list.
pub fn path_refs(line: &str) -> Vec<PathRef> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        if !path_char(chars[at]) {
            at += 1;
            continue;
        }
        let start = at;
        while at < chars.len() && path_char(chars[at]) {
            at += 1;
        }
        let mut token: String = chars[start..at].iter().collect();
        let mut end = at;
        // Trailing sentence punctuation is not part of a path.
        while token.ends_with('.') {
            token.pop();
            end -= 1;
        }
        let token = token.trim_start_matches("./").to_owned();
        let looks_like_path = token.contains('/') || {
            let name = token.rsplit('/').next().unwrap_or(&token);
            name.rfind('.')
                .is_some_and(|dot| dot > 0 && dot + 1 < name.len())
        };
        if token.is_empty() || !looks_like_path || token.starts_with('/') || token.contains("://") {
            continue;
        }
        // `:line` and `:line:col` right after the path.
        let mut numbers = Vec::new();
        let mut cursor = end;
        while numbers.len() < 2 && cursor < chars.len() && chars[cursor] == ':' {
            let digits: String = chars[cursor + 1..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if digits.is_empty() {
                break;
            }
            cursor += 1 + digits.chars().count();
            numbers.push(digits.parse::<u32>().unwrap_or(0));
        }
        if !numbers.is_empty() {
            end = cursor;
            at = at.max(cursor);
        }
        out.push(PathRef {
            start,
            end,
            path: token,
            line: numbers.first().copied().filter(|n| *n > 0),
            column: numbers.get(1).copied().filter(|n| *n > 0),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::config::LOCAL_HOST as LOCAL;

    #[test]
    fn references_are_relative_in_the_same_project_and_absolute_elsewhere() {
        assert_eq!(
            reference("/ws/app", "src/a.rs", Some((41, 45)), "/ws/app/"),
            "src/a.rs:41-45 "
        );
        assert_eq!(
            reference("/ws/app", "src/a.rs", Some((7, 7)), "/ws/app"),
            "src/a.rs:7 "
        );
        assert_eq!(
            reference("/ws/app", "src/a.rs", None, "/ws/other"),
            "/ws/app/src/a.rs "
        );
        assert_eq!(
            reference("/ws/app", "src/a.rs", Some((9, 3)), "/x"),
            "/ws/app/src/a.rs:3-9 "
        );
        assert_eq!(
            reference("C:\\ws\\app", "src/a.rs", None, "D:\\other"),
            "C:\\ws\\app\\src\\a.rs "
        );
    }

    #[test]
    fn names_are_checked_for_characters_emptiness_and_clashes() {
        let siblings = vec!["a.rs".to_owned(), "src".to_owned()];
        assert!(check_name("b.rs", &siblings, None).is_ok());
        assert!(
            check_name("  ", &siblings, None)
                .unwrap_err()
                .contains("不能为空")
        );
        assert!(
            check_name("a?.rs", &siblings, None)
                .unwrap_err()
                .contains("?")
        );
        assert!(check_name("x/y", &siblings, None).is_err());
        assert!(check_name("..", &siblings, None).is_err());
        assert!(
            check_name("a.rs", &siblings, None)
                .unwrap_err()
                .contains("已存在")
        );
        assert!(
            check_name("a.rs", &siblings, Some("a.rs")).is_ok(),
            "renaming to itself"
        );
        assert!(check_name("中文.md", &siblings, None).is_ok());
    }

    #[test]
    fn renames_carry_paths_inside_a_directory() {
        assert_eq!(
            renamed("src/a.rs", "src/a.rs", "src/b.rs").as_deref(),
            Some("src/b.rs")
        );
        assert_eq!(
            renamed("src/x/a.rs", "src", "lib").as_deref(),
            Some("lib/x/a.rs")
        );
        assert_eq!(renamed("srcs/a.rs", "src", "lib"), None);
        assert_eq!(parent("src/x/a.rs"), "src/x");
        assert_eq!(parent("a.rs"), "");
        assert_eq!(child("", "a"), "a");
        assert_eq!(child("src", "a"), "src/a");
    }

    #[test]
    fn terminal_text_yields_paths_with_lines_and_columns() {
        let refs = path_refs("error at src/main.rs:42:7, see docs/a.md and README.md.");
        let shown: Vec<(&str, Option<u32>, Option<u32>)> = refs
            .iter()
            .map(|r| (r.path.as_str(), r.line, r.column))
            .collect();
        assert_eq!(
            shown,
            [
                ("src/main.rs", Some(42), Some(7)),
                ("docs/a.md", None, None),
                ("README.md", None, None)
            ]
        );
        let first = &refs[0];
        assert_eq!((first.start, first.end), (9, 25), "the span covers :42:7");
        assert!(
            path_refs("https://example.com/a.rs /etc/passwd v1.2 ok")
                .iter()
                .all(|r| r.path != "/etc/passwd" && !r.path.contains("example"))
        );
        assert_eq!(path_refs("./src/a.rs:3")[0].path, "src/a.rs");
        assert_eq!(path_refs("中文 src/路径.rs:1")[0].path, "src/路径.rs");
    }

    fn session(
        id: &str,
        cwd: &str,
        fg_pid: Option<u32>,
        provider: Option<tarmac_proto::Provider>,
    ) -> SessionInfo {
        let mut value = serde_json::json!({
            "sessionId": id, "instanceId": "i", "pid": 100, "command": "/bin/zsh", "args": [],
            "cwd": cwd, "cols": 80, "rows": 24, "alive": true,
            "hooks": {"configured": false, "verified": false},
            "history": {"records": [], "readSeq": 0, "unread": 0},
        });
        if let Some(pid) = fg_pid {
            value["foreground"] =
                serde_json::json!({"pid": pid, "name": "x", "cwd": cwd, "provider": provider});
        }
        serde_json::from_value(value).expect("session json")
    }

    #[test]
    fn targets_list_every_live_session_and_disable_the_unusable_ones() {
        let sessions = vec![
            session(
                "a",
                "/w/app",
                Some(11),
                Some(tarmac_proto::Provider::Claude),
            ),
            session("b", "/w/other", Some(12), None),
            session("lab:c", "/srv/x", Some(13), None),
            session("d", "/w/app", None, None),
            session("e", "/w/app", Some(15), None),
        ];
        let list = targets(&sessions, LOCAL, |id| id == "e");
        let by_id = |id: &str| list.iter().find(|t| t.session_id == id).unwrap().clone();
        assert_eq!(by_id("a").disabled, None);
        assert!(by_id("a").label.starts_with("Claude · app"));
        assert_eq!(by_id("a").expect_pid, 11);
        assert_eq!(by_id("b").disabled, None);
        assert_eq!(by_id("lab:c").disabled, Some("不在同一台主机"));
        assert_eq!(by_id("d").disabled, Some("状态未知"));
        assert_eq!(by_id("e").disabled, Some("正由另一个窗口控制"));
        assert!(
            list[..2].iter().all(|t| t.disabled.is_none()),
            "usable ones first"
        );
    }
}
