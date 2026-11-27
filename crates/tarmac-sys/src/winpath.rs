//! The few Windows path rules (as Node's `path.win32` applies them) that v3 relied on. They are
//! plain string functions so that the Windows behavior is unit-tested on every host.

const fn is_separator(byte: u8) -> bool {
    byte == b'\\' || byte == b'/'
}

/// `\x`, `/x` and `C:\x` are absolute; `C:x` and `x` are not.
pub(crate) fn is_absolute(path: &str) -> bool {
    match path.as_bytes() {
        [first, ..] if is_separator(*first) => true,
        [drive, b':', separator, ..] => drive.is_ascii_alphabetic() && is_separator(*separator),
        _ => false,
    }
}

/// Joins `name` (which may contain separators) under `directory` with backslashes.
pub(crate) fn join(directory: &str, name: &str) -> String {
    let directory = directory.trim_end_matches(['\\', '/']);
    format!("{directory}\\{name}").replace('/', "\\")
}

/// The last path component, ignoring trailing separators.
pub(crate) fn basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['\\', '/']);
    trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_paths_follow_node_path_win32() {
        for path in ["C:\\", "c:/x", "\\\\server\\share", "/x", "\\x"] {
            assert!(is_absolute(path), "{path}");
        }
        for path in ["", "C:", "C:x", "relative", "1:\\x"] {
            assert!(!is_absolute(path), "{path}");
        }
    }

    #[test]
    fn join_and_basename_use_backslashes() {
        assert_eq!(
            join("C:\\Program Files\\PowerShell\\7\\", "pwsh.exe"),
            "C:\\Program Files\\PowerShell\\7\\pwsh.exe"
        );
        assert_eq!(
            join("C:/Windows", "System32/cmd.exe"),
            "C:\\Windows\\System32\\cmd.exe"
        );
        assert_eq!(basename("C:\\Users\\me\\.local\\bin\\Kimi.EXE"), "Kimi.EXE");
        assert_eq!(basename("C:/a/b/"), "b");
        assert_eq!(basename("node.exe"), "node.exe");
    }
}
