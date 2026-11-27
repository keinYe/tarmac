//! Data directory and IPC address algorithms (docs/app-rust-spec.md section 4.1), byte for byte
//! the same as v3 (`packages/protocol/src/platform.ts`). The platform is an explicit argument so
//! every platform's rules can be checked on any host; callers pass the environment and paths.

use sha2::{Digest, Sha256};

/// Socket file in the data directory (Linux, macOS).
pub const SOCKET_FILE: &str = "daemon.sock";
/// Environment variable that replaces the App's data directory as a whole. `tarmac ctl` ignores
/// it; [`default_data_dir`] does not read it.
pub const DATA_DIR_ENV: &str = "TARMAC_DATA_DIR";
/// Upper bound of the absolute socket path (sockaddr_un).
pub const SOCKET_PATH_BYTES: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

impl Platform {
    /// The platform this binary was built for; other Unix systems follow the Linux rules.
    pub const fn current() -> Platform {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::Macos
        } else {
            Platform::Linux
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EndpointError {
    #[error("socket path must be at most 100 bytes; choose a shorter data directory")]
    SocketPathTooLong,
    #[error("data directory must be an absolute path")]
    RelativeDataDir,
}

/// A Windows named pipe is listable and readable by other users, so clients there must present
/// the token from the private data directory first. POSIX sockets live in a 0700 directory.
pub fn token_required(platform: Platform) -> bool {
    platform == Platform::Windows
}

/// The daemon data directory the App uses by default: the config directory, then
/// `tarmac-app/m0`. `env` returns an environment variable; empty values count as unset.
pub fn default_data_dir(
    platform: Platform,
    env: impl Fn(&str) -> Option<String>,
    home: &str,
) -> String {
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    match platform {
        Platform::Windows => {
            let config =
                set("APPDATA").unwrap_or_else(|| win32::join(&[home, "AppData", "Roaming"]));
            win32::join(&[&config, "tarmac-app", "m0"])
        }
        Platform::Macos => {
            posix::join(&[home, "Library", "Application Support", "tarmac-app", "m0"])
        }
        Platform::Linux => {
            let config = set("XDG_CONFIG_HOME")
                .filter(|dir| dir.starts_with('/'))
                .unwrap_or_else(|| posix::join(&[home, ".config"]));
            posix::join(&[&config, "tarmac-app", "m0"])
        }
    }
}

/// The daemon's address for `data_dir`: `<data dir>/daemon.sock` on POSIX, on Windows a pipe
/// named after the user and the data directory regardless of spelling. `data_dir` must be
/// absolute for `platform` (callers resolve relative paths against their working directory).
pub fn endpoint_path(
    data_dir: &str,
    platform: Platform,
    user: &str,
) -> Result<String, EndpointError> {
    if platform == Platform::Windows {
        let resolved = win32::resolve(data_dir).ok_or(EndpointError::RelativeDataDir)?;
        let key = format!("{}\0{}", user.to_lowercase(), resolved.to_lowercase());
        let digest = Sha256::digest(key.as_bytes());
        let hex: String = digest
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        return Ok(format!(r"\\.\pipe\tarmac-{hex}"));
    }
    if !data_dir.starts_with('/') {
        return Err(EndpointError::RelativeDataDir);
    }
    let socket = posix::join(&[data_dir, SOCKET_FILE]);
    if socket.len() > SOCKET_PATH_BYTES {
        return Err(EndpointError::SocketPathTooLong);
    }
    Ok(socket)
}

/// Lexical normalization with `/` (Node's `path.posix.join`).
mod posix {
    pub fn join(parts: &[&str]) -> String {
        let joined = parts
            .iter()
            .filter(|part| !part.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("/");
        let absolute = joined.starts_with('/');
        let segments = super::normalize_segments(joined.split('/'), absolute);
        match (absolute, segments.is_empty()) {
            (true, _) => format!("/{}", segments.join("/")),
            (false, true) => ".".to_owned(),
            (false, false) => segments.join("/"),
        }
    }
}

/// The parts of Node's `path.win32` the data directory needs, on every host: `\` and `/` are
/// both separators; a root is a drive (`C:\`) or a UNC share (`\\server\share\`).
mod win32 {
    fn is_sep(c: char) -> bool {
        c == '\\' || c == '/'
    }

    /// Root prefix (normalized) and whether it makes the path absolute; the rest follows.
    fn split_root(path: &str) -> (String, bool, &str) {
        let mut chars = path.chars();
        let (first, second) = (chars.next(), chars.next());
        if first.is_some_and(is_sep) && second.is_some_and(is_sep) {
            let rest = &path[2..];
            let mut parts = rest.splitn(3, is_sep);
            let (server, share) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            if !server.is_empty() && !share.is_empty() {
                let tail = parts.next().unwrap_or("");
                return (format!(r"\\{server}\{share}\"), true, tail);
            }
            return (r"\".to_owned(), false, rest);
        }
        if first.is_some_and(|c| c.is_ascii_alphabetic()) && second == Some(':') {
            let rest = &path[2..];
            if rest.starts_with(is_sep) {
                return (format!(r"{}\", &path[..2]), true, &rest[1..]);
            }
            return (path[..2].to_owned(), false, rest);
        }
        if first.is_some_and(is_sep) {
            return (r"\".to_owned(), false, &path[1..]);
        }
        (String::new(), false, path)
    }

    /// `path.win32.resolve` for a path that is absolute on its own; `None` otherwise (resolving
    /// it would need the current directory or drive).
    pub fn resolve(path: &str) -> Option<String> {
        let (root, absolute, rest) = split_root(path);
        if !absolute {
            return None;
        }
        let segments = super::normalize_segments(rest.split(is_sep), true);
        Some(format!("{root}{}", segments.join(r"\")))
    }

    /// `path.win32.join`.
    pub fn join(parts: &[&str]) -> String {
        let joined = parts
            .iter()
            .filter(|part| !part.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(r"\");
        let (root, absolute, rest) = split_root(&joined);
        let rooted = absolute || root.ends_with('\\');
        let segments = super::normalize_segments(rest.split(is_sep), rooted);
        if root.is_empty() && segments.is_empty() {
            return ".".to_owned();
        }
        format!("{root}{}", segments.join(r"\"))
    }
}

/// Drops empty and `.` segments and applies `..`; above a root `..` disappears.
fn normalize_segments<'a>(parts: impl Iterator<Item = &'a str>, rooted: bool) -> Vec<&'a str> {
    let mut segments: Vec<&str> = Vec::new();
    for part in parts {
        match part {
            "" | "." => {}
            ".." if segments.last().is_some_and(|last| *last != "..") => {
                segments.pop();
            }
            ".." if rooted => {}
            _ => segments.push(part),
        }
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::{posix, win32};

    #[test]
    fn win32_resolve_matches_node() {
        // Expected values from Node's path.win32.resolve.
        let cases = [
            (
                r"C:\Users\Me\AppData\Roaming\Tarmac\m0",
                r"C:\Users\Me\AppData\Roaming\Tarmac\m0",
            ),
            (
                "c:/users/me/appdata/roaming/tarmac/m0/",
                r"c:\users\me\appdata\roaming\tarmac\m0",
            ),
            (r"C:\a\..\b\.\c\\d\", r"C:\b\c\d"),
            (r"C:\..\..\x", r"C:\x"),
            ("C:/", r"C:\"),
            (r"C:\", r"C:\"),
            (r"\\server\share\x\..\y", r"\\server\share\y"),
            (r"\\server\share", r"\\server\share\"),
            ("//server/share/dir/", r"\\server\share\dir"),
            (r"\\?\C:\Tarmac\m0", r"\\?\C:\Tarmac\m0"),
        ];
        for (input, expected) in cases {
            assert_eq!(win32::resolve(input).as_deref(), Some(expected), "{input}");
        }
        for relative in ["m0", r"C:m0", r"\Users\Me", "", r"\\server"] {
            assert_eq!(win32::resolve(relative), None, "{relative}");
        }
    }

    #[test]
    fn joins_normalize_like_node() {
        assert_eq!(
            win32::join(&[r"C:\Users\Me\", "AppData", "Roaming"]),
            r"C:\Users\Me\AppData\Roaming"
        );
        assert_eq!(
            win32::join(&["D:/Roaming/", "tarmac-app", "m0"]),
            r"D:\Roaming\tarmac-app\m0"
        );
        assert_eq!(win32::join(&["rel", "..", ".."]), "..");
        assert_eq!(
            posix::join(&["/a/./b/../c", "tarmac-app", "m0"]),
            "/a/c/tarmac-app/m0"
        );
        assert_eq!(posix::join(&["/home/me/", ".config"]), "/home/me/.config");
        assert_eq!(posix::join(&["/", ".."]), "/");
        assert_eq!(posix::join(&["a", "..", ".."]), "..");
    }
}
