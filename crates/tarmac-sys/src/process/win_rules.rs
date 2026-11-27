//! Platform-neutral rules of the Windows process table, unit-tested on every host.

use super::{ProcessDetails, ProcessEntry};
use crate::winpath;
use std::collections::HashMap;

/// A Toolhelp32 row and the creation time read for it.
#[derive(Debug, Clone)]
pub(crate) struct RawProcess {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    /// Milliseconds since the Unix epoch; 0 when not readable.
    pub started_at: u64,
}

/// Image names are case-insensitive on Windows; the provider rules match lower-case stems.
pub(crate) fn program_name(file: &str) -> String {
    let name = winpath::basename(file);
    let stem = match name.len().checked_sub(4) {
        Some(cut) if name.is_char_boundary(cut) && name[cut..].eq_ignore_ascii_case(".exe") => {
            &name[..cut]
        }
        _ => name,
    };
    stem.to_lowercase()
}

/// Drops rows without a PID or name. A Windows parent PID is not cleared when the parent exits
/// and can be reused by a later process: an edge whose parent started after the child, or whose
/// parent is gone or has no readable start time, is not a parent link.
pub(crate) fn normalize_snapshot(raw: Vec<RawProcess>) -> Vec<ProcessEntry> {
    let mut entries: Vec<ProcessEntry> = raw
        .into_iter()
        .filter(|item| item.pid > 0 && !item.name.is_empty())
        .map(|item| ProcessEntry {
            pid: item.pid,
            ppid: item.ppid,
            pgid: 0,
            tpgid: 0,
            state: 'R',
            command: program_name(&item.name),
            argv: None,
            executable: None,
            started_at: (item.started_at > 0).then_some(item.started_at),
        })
        .collect();
    let started: HashMap<u32, Option<u64>> = entries
        .iter()
        .map(|entry| (entry.pid, entry.started_at))
        .collect();
    for entry in &mut entries {
        let linked = match (
            started.get(&entry.ppid).copied().flatten(),
            entry.started_at,
        ) {
            (Some(parent), Some(child)) => entry.ppid != entry.pid && parent <= child,
            _ => false,
        };
        if !linked {
            entry.ppid = 0;
        }
    }
    entries
}

/// Keeps a non-empty argv and only absolute paths; a working directory loses its trailing
/// separator except at a drive root.
pub(crate) fn normalize_details(
    argv: Option<Vec<String>>,
    cwd: Option<String>,
    executable: Option<String>,
) -> ProcessDetails {
    let cwd = cwd.filter(|cwd| winpath::is_absolute(cwd)).map(|cwd| {
        let bytes = cwd.as_bytes();
        match bytes {
            [.., before, b'\\'] if *before != b':' && *before != b'\\' => {
                cwd[..cwd.len() - 1].to_owned()
            }
            _ => cwd,
        }
    });
    ProcessDetails {
        argv: argv.filter(|argv| !argv.is_empty()),
        cwd,
        executable: executable.filter(|file| winpath::is_absolute(file)),
    }
}

/// A FILETIME value (100 ns units since 1601) as milliseconds since the Unix epoch.
pub(crate) fn filetime_to_unix_ms(value: u64) -> Option<u64> {
    (value / 10_000)
        .checked_sub(11_644_473_600_000)
        .filter(|&ms| ms > 0)
}

/// The UTF-16 text of a `UNICODE_STRING` header at the start of `buffer` (x64 layout: length in
/// bytes, padding, then a pointer) whose text lies inside the same buffer, which starts at address
/// `base`.
pub(crate) fn unicode_string_in(buffer: &[u8], base: u64) -> Option<Vec<u16>> {
    let length = usize::from(u16::from_le_bytes(buffer.get(..2)?.try_into().ok()?));
    let address = u64::from_le_bytes(buffer.get(8..16)?.try_into().ok()?);
    let offset = usize::try_from(address.checked_sub(base)?).ok()?;
    if length == 0 || length % 2 != 0 {
        return None;
    }
    let text = buffer.get(offset..offset.checked_add(length)?)?;
    Some(utf16_le(text))
}

/// Little-endian UTF-16 units of an even-length byte buffer.
pub(crate) fn utf16_le(bytes: &[u8]) -> Vec<u16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect()
}

/// Splits a command line the way `CommandLineToArgvW` does: the program name ends at the first
/// space or tab outside quotes and has no escapes; later arguments treat `2n` backslashes before a
/// quote as `n` backslashes and a quote toggle, `2n+1` as `n` backslashes and a literal quote, and
/// `""` inside quotes as a literal quote. Text after a NUL is ignored.
pub(crate) fn parse_command_line(text: &str) -> Vec<String> {
    let text = text.split('\0').next().unwrap_or_default();
    let mut chars = text.chars().peekable();
    let mut args = Vec::new();
    if chars.peek().is_none() {
        return args;
    }
    let mut current = String::new();
    let mut quoted = false;
    for c in chars.by_ref() {
        match c {
            '"' => quoted = !quoted,
            ' ' | '\t' if !quoted => break,
            _ => current.push(c),
        }
    }
    args.push(std::mem::take(&mut current));
    while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}

    let mut quoted = false;
    let mut pending = false;
    let mut backslashes = 0usize;
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' if !quoted => {
                current.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                args.push(std::mem::take(&mut current));
                pending = false;
                while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
            }
            '\\' => {
                backslashes += 1;
                pending = true;
            }
            '"' => {
                current.extend(std::iter::repeat_n('\\', backslashes / 2));
                if backslashes % 2 == 1 {
                    current.push('"');
                } else if quoted && chars.peek() == Some(&'"') {
                    current.push('"');
                    chars.next();
                } else {
                    quoted = !quoted;
                }
                backslashes = 0;
                pending = true;
            }
            _ => {
                current.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                current.push(c);
                pending = true;
            }
        }
    }
    current.extend(std::iter::repeat_n('\\', backslashes));
    if pending || quoted {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(pid: u32, ppid: u32, name: &str, started_at: u64) -> RawProcess {
        RawProcess {
            pid,
            ppid,
            name: name.into(),
            started_at,
        }
    }

    #[test]
    fn snapshot_names_are_lower_case_stems_and_invalid_rows_are_dropped() {
        let entries = normalize_snapshot(vec![
            raw(10, 4, "PWSH.EXE", 100),
            raw(11, 10, "Claude.exe", 200),
            raw(0, 0, "System Idle Process", 0),
            raw(12, 10, "", 300),
        ]);
        let names: Vec<(u32, &str)> = entries
            .iter()
            .map(|entry| (entry.pid, entry.command.as_str()))
            .collect();
        assert_eq!(names, [(10, "pwsh"), (11, "claude")]);
        assert_eq!(
            (entries[1].pgid, entries[1].tpgid, entries[1].state),
            (0, 0, 'R')
        );
        assert_eq!(entries[1].started_at, Some(200));
    }

    #[test]
    fn a_reused_or_missing_parent_pid_is_not_a_parent_link() {
        let entries = normalize_snapshot(vec![
            raw(10, 1, "pwsh.exe", 500),
            raw(20, 10, "node.exe", 400), // its parent 10 died; 10 was reused
            raw(30, 10, "node.exe", 600),
            raw(40, 99, "cmd.exe", 700), // parent gone
            raw(50, 10, "git.exe", 0),   // start time unreadable
            raw(60, 60, "self.exe", 800),
        ]);
        let ppid: HashMap<u32, u32> = entries
            .iter()
            .map(|entry| (entry.pid, entry.ppid))
            .collect();
        assert_eq!(ppid[&20], 0);
        assert_eq!(ppid[&30], 10);
        assert_eq!(ppid[&40], 0);
        assert_eq!(ppid[&50], 0);
        assert_eq!(ppid[&60], 0);
    }

    #[test]
    fn program_names_drop_directory_and_exe_case_insensitively() {
        assert_eq!(program_name("C:\\Users\\me\\.local\\bin\\Kimi.EXE"), "kimi");
        assert_eq!(program_name("node"), "node");
        assert_eq!(program_name("a.exe.exe"), "a.exe");
        assert_eq!(program_name("é.exe"), "é");
    }

    #[test]
    fn details_keep_only_absolute_paths_and_nonempty_argv() {
        assert_eq!(
            normalize_details(
                Some(vec!["node".into(), "C:\\npm\\cli.js".into()]),
                Some("C:\\work\\repo\\".into()),
                Some("C:\\Program Files\\nodejs\\node.exe".into()),
            ),
            ProcessDetails {
                argv: Some(vec!["node".into(), "C:\\npm\\cli.js".into()]),
                cwd: Some("C:\\work\\repo".into()),
                executable: Some("C:\\Program Files\\nodejs\\node.exe".into()),
            }
        );
        assert_eq!(
            normalize_details(
                Some(vec![]),
                Some("relative".into()),
                Some("node.exe".into())
            ),
            ProcessDetails::default()
        );
        assert_eq!(
            normalize_details(None, Some("C:\\".into()), None)
                .cwd
                .as_deref(),
            Some("C:\\")
        );
        assert_eq!(
            normalize_details(None, Some("\\\\server\\share\\".into()), None)
                .cwd
                .as_deref(),
            Some("\\\\server\\share")
        );
    }

    #[test]
    fn filetimes_convert_to_unix_milliseconds() {
        assert_eq!(
            filetime_to_unix_ms(116_444_736_000_000_000 + 12_340_000),
            Some(1234)
        );
        assert_eq!(filetime_to_unix_ms(116_444_736_000_000_000), None);
        assert_eq!(filetime_to_unix_ms(0), None);
    }

    #[test]
    fn unicode_strings_are_read_only_inside_their_buffer() {
        let base = 0x1000u64;
        let mut buffer = vec![0u8; 16];
        buffer[..2].copy_from_slice(&4u16.to_le_bytes());
        buffer[8..16].copy_from_slice(&(base + 16).to_le_bytes());
        buffer.extend_from_slice(&[b'a', 0, b'b', 0]);
        assert_eq!(
            unicode_string_in(&buffer, base),
            Some(vec![u16::from(b'a'), u16::from(b'b')])
        );
        assert_eq!(
            unicode_string_in(&buffer, base - 8),
            None,
            "text would end past the buffer"
        );
        assert_eq!(
            unicode_string_in(&buffer, base + 32),
            None,
            "pointer before the buffer"
        );
        buffer[..2].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(unicode_string_in(&buffer, base), None, "odd byte length");
        assert_eq!(
            unicode_string_in(&buffer[..10], base),
            None,
            "truncated header"
        );
    }

    #[test]
    fn command_lines_split_like_command_line_to_argv() {
        let cases: &[(&str, &[&str])] = &[
            ("", &[]),
            ("node", &["node"]),
            (
                "\"C:\\Program Files\\nodejs\\node.exe\" C:\\npm\\cli.js --flag",
                &[
                    "C:\\Program Files\\nodejs\\node.exe",
                    "C:\\npm\\cli.js",
                    "--flag",
                ],
            ),
            // The program name has no escapes: a backslash before a quote stays.
            ("\"C:\\dir\\\"x y", &["C:\\dir\\x", "y"]),
            ("a \"b c\" d", &["a", "b c", "d"]),
            ("a \\\\\"b c\\\\\" d", &["a", "\\b c\\", "d"]),
            ("a \\\"b\\\" c", &["a", "\"b\"", "c"]),
            ("a b\\\\c \\\\\\\\\"d e\"", &["a", "b\\\\c", "\\\\d e"]),
            ("a \"\" b", &["a", "", "b"]),
            ("a \"x\"\"y\" b", &["a", "x\"y", "b"]),
            ("a   b\t\tc  ", &["a", "b", "c"]),
            ("a trailing\\", &["a", "trailing\\"]),
            ("a \"open", &["a", "open"]),
            ("a b\0c d", &["a", "b"]),
        ];
        for (line, expected) in cases {
            assert_eq!(parse_command_line(line), *expected, "{line:?}");
        }
    }
}
