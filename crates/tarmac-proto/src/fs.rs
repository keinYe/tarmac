//! Project file requests of protocol v5 (docs/app-rust-spec.md section 14): result types, error
//! codes, limits and the relative-path rules. Pure logic; the daemon resolves paths on disk.

use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};

use crate::platform::Platform;

/// Largest `fs-read` part (decoded bytes).
pub const FS_READ_CHUNK_BYTES: u32 = 1024 * 1024;
/// Largest file `fs-write` accepts (decoded bytes).
pub const FS_WRITE_MAX_BYTES: usize = 5 * 1024 * 1024;
/// Files above this size are not read at all (`too-large`).
pub const FS_OPEN_MAX_BYTES: u64 = 50 * 1024 * 1024;
/// Files above this size open read-only without highlighting (App rule, spec section 15.3).
pub const FS_EDIT_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Bytes inspected for NUL to call a file binary.
pub const FS_BINARY_SNIFF_BYTES: usize = 8 * 1024;
/// Entries returned by one `fs-list`.
pub const FS_LIST_MAX_ENTRIES: usize = 10_000;
/// Paths one connection may watch in one project.
pub const FS_WATCH_MAX_PATHS: usize = 512;
/// Accepted `fs-watch` coalescing interval in milliseconds.
pub const FS_COALESCE_MS: RangeInclusive<u32> = 50..=5000;
/// Coalescing interval the App uses for local and remote projects.
pub const FS_COALESCE_LOCAL_MS: u32 = 100;
pub const FS_COALESCE_REMOTE_MS: u32 = 2000;
/// UTF-8 length of a relative path.
pub const FS_PATH_MAX_BYTES: usize = 4096;
/// File requests the daemon runs at the same time.
pub const FS_CONCURRENCY: usize = 4;
/// Files in one `git-status` result.
pub const GIT_STATUS_MAX_FILES: usize = 5000;
/// Bytes of one `git-diff` or `git-show` result.
pub const GIT_DIFF_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Default and maximum commits returned by one `git-log` request.
pub const GIT_LOG_DEFAULT_LIMIT: u32 = 100;
pub const GIT_LOG_MAX_LIMIT: u32 = 200;
/// Total diff bytes of one `git-show` result.
pub const GIT_SHOW_MAX_BYTES: usize = GIT_DIFF_MAX_BYTES;
/// Hits of one search, all batches together.
pub const SEARCH_MAX_HITS: usize = 1000;
/// Hits in one `fs-search-hits` event.
pub const SEARCH_BATCH_HITS: usize = 100;
/// Characters of the line text carried by one hit.
pub const SEARCH_LINE_CHARS: usize = 400;
/// Paths in one `fs-index` result.
pub const INDEX_MAX_PATHS: usize = 50_000;
/// `searchId` is 1 to this many characters.
pub const SEARCH_ID_CHARS: usize = 64;

/// Error codes of file requests (spec section 14.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FsErrorCode {
    NotProject,
    BadPath,
    OutsideRoot,
    ReadOnly,
    NotFound,
    NotDir,
    Exists,
    Changed,
    TooLarge,
    TrashUnavailable,
    Limit,
    Io,
}

impl FsErrorCode {
    pub const ALL: [FsErrorCode; 12] = [
        FsErrorCode::NotProject,
        FsErrorCode::BadPath,
        FsErrorCode::OutsideRoot,
        FsErrorCode::ReadOnly,
        FsErrorCode::NotFound,
        FsErrorCode::NotDir,
        FsErrorCode::Exists,
        FsErrorCode::Changed,
        FsErrorCode::TooLarge,
        FsErrorCode::TrashUnavailable,
        FsErrorCode::Limit,
        FsErrorCode::Io,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            FsErrorCode::NotProject => "not-project",
            FsErrorCode::BadPath => "bad-path",
            FsErrorCode::OutsideRoot => "outside-root",
            FsErrorCode::ReadOnly => "read-only",
            FsErrorCode::NotFound => "not-found",
            FsErrorCode::NotDir => "not-dir",
            FsErrorCode::Exists => "exists",
            FsErrorCode::Changed => "changed",
            FsErrorCode::TooLarge => "too-large",
            FsErrorCode::TrashUnavailable => "trash-unavailable",
            FsErrorCode::Limit => "limit",
            FsErrorCode::Io => "io",
        }
    }

    pub fn parse(code: &str) -> Option<FsErrorCode> {
        FsErrorCode::ALL.into_iter().find(|c| c.as_str() == code)
    }
}

/// `fs-project` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInfo {
    /// The canonical project root on the daemon's machine.
    pub root: String,
    /// The root is the home directory or a filesystem root: every write is refused.
    pub read_only: bool,
    /// Moving to the trash works for this project.
    pub trash: bool,
    /// The root is inside a Git work tree and `git` was found.
    pub git: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

/// One `fs-list` entry. `mtime` is milliseconds since the Unix epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime: i64,
    /// Matched by the project's ignore rules.
    pub ignored: bool,
    /// A symlink whose target lies outside the project root (read-only).
    pub outside: bool,
}

/// `fs-list` result, sorted by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirListing {
    pub entries: Vec<DirEntry>,
    pub truncated: bool,
}

/// `fs-stat` result; `version` only for regular files up to [`FS_OPEN_MAX_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileStat {
    pub kind: EntryKind,
    pub size: u64,
    pub mtime: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// `fs-read` result: one part of the file. `version` is the SHA-256 of the whole file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChunk {
    #[serde(with = "crate::message::base64_bytes")]
    pub data: Vec<u8>,
    pub size: u64,
    pub mtime: i64,
    pub version: String,
    /// NUL within the first [`FS_BINARY_SNIFF_BYTES`].
    pub binary: bool,
    /// The file starts with a UTF-8 byte order mark.
    pub bom: bool,
}

/// `fs-write` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWritten {
    pub version: String,
    pub mtime: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CreateKind {
    File,
    Dir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeleteMode {
    Trash,
    Permanent,
}

/// Status of a changed file against HEAD (staged and unstaged together).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitFileStatus {
    /// Modified.
    M,
    /// Untracked (shown as new).
    U,
    /// Deleted.
    D,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFile {
    pub path: String,
    pub status: GitFileStatus,
}

/// `git-status` result; `available` is false without `git` or outside a work tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusResult {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub files: Vec<GitFile>,
    pub truncated: bool,
}

/// `git-diff` result: unified diff text with 3 lines of context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffResult {
    pub diff: String,
    pub binary: bool,
    pub truncated: bool,
}

/// Kind of a Git decoration ref shown on a commit in `git-log`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitRefKind {
    Head,
    Branch,
    Remote,
    Tag,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitRef {
    pub name: String,
    pub kind: GitRefKind,
}

/// One commit entry returned by read-only `git-log` (spec section 14.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitSummary {
    pub hash: String,
    pub parents: Vec<String>,
    pub refs: Vec<GitCommitRef>,
    pub author: String,
    pub timestamp_sec: i64,
    pub subject: String,
    pub on_current: bool,
}

/// `git-log` result; `available` is false without `git` or outside a work tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitLogResult {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub commits: Vec<GitCommitSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<String>,
    pub truncated: bool,
}

/// File change status within a single commit returned by `git-show`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitCommitFileStatus {
    A,
    M,
    D,
    R,
}

/// One file diff entry inside a `git-show` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitShowFile {
    pub path: String,
    pub status: GitCommitFileStatus,
    pub added: u32,
    pub removed: u32,
    pub diff: String,
    pub binary: bool,
    pub truncated: bool,
}

/// Read-only single commit detail and per-file unified diff returned by `git-show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitShowResult {
    pub hash: String,
    pub parents: Vec<String>,
    pub author: String,
    pub timestamp_sec: i64,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub files: Vec<GitShowFile>,
    pub truncated: bool,
}

/// One search hit; `line` and `col` start at 1, `col` and `len` count bytes of `text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub path: String,
    pub line: u32,
    pub col: u32,
    pub len: u32,
    pub text: String,
}

/// `fs-index` result: every non-ignored file of the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIndex {
    pub paths: Vec<String>,
    pub truncated: bool,
}

/// Why a relative path was rejected (`bad-path`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("path is empty")]
    Empty,
    #[error("path is longer than {FS_PATH_MAX_BYTES} bytes")]
    TooLong,
    #[error("path must be relative and use '/'")]
    NotRelative,
    #[error("path contains an empty, '.' or '..' segment")]
    BadSegment,
    #[error("path contains a NUL or backslash")]
    BadCharacter,
    #[error("path segment is a reserved Windows name or contains ':'")]
    Reserved,
}

/// Checks a project-relative path (spec section 14.2). `allow_root` accepts the empty path,
/// which `fs-list` uses for the project root. `platform` is the daemon's platform.
pub fn validate_relative_path(
    path: &str,
    allow_root: bool,
    platform: Platform,
) -> Result<(), PathError> {
    if path.is_empty() {
        return if allow_root {
            Ok(())
        } else {
            Err(PathError::Empty)
        };
    }
    if path.len() > FS_PATH_MAX_BYTES {
        return Err(PathError::TooLong);
    }
    if path.contains('\0') || path.contains('\\') {
        return Err(PathError::BadCharacter);
    }
    if path.starts_with('/') {
        return Err(PathError::NotRelative);
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(PathError::BadSegment);
        }
        if platform == Platform::Windows && windows_reserved(segment) {
            return Err(PathError::Reserved);
        }
    }
    Ok(())
}

/// A file name accepted by create and rename: one valid path segment.
pub fn validate_file_name(name: &str, platform: Platform) -> Result<(), PathError> {
    if name.contains('/') {
        return Err(PathError::BadSegment);
    }
    validate_relative_path(name, false, platform)
}

fn windows_reserved(segment: &str) -> bool {
    if segment.contains(':') {
        return true;
    }
    let stem = segment.split('.').next().unwrap_or("").to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

/// `searchId` rule: 1 to [`SEARCH_ID_CHARS`] characters.
pub fn valid_search_id(id: &str) -> bool {
    (1..=SEARCH_ID_CHARS).contains(&id.chars().count())
}

/// Git commit hash rule for `git-log.after` and `git-show.hash` (spec section 14.3): 7 to 40 ASCII
/// hexadecimal characters, preventing option injection.
pub fn valid_git_hash(hash: &str) -> bool {
    (7..=40).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_follow_section_14_2() {
        let linux = Platform::Linux;
        for ok in [
            "a",
            "src/main.rs",
            ".github/workflows/ci.yml",
            "中文/文件.md",
            "a..b",
        ] {
            assert_eq!(validate_relative_path(ok, false, linux), Ok(()), "{ok}");
        }
        assert_eq!(validate_relative_path("", true, linux), Ok(()));
        assert_eq!(
            validate_relative_path("", false, linux),
            Err(PathError::Empty)
        );
        assert_eq!(
            validate_relative_path("/etc/passwd", false, linux),
            Err(PathError::NotRelative)
        );
        for bad in ["..", "../x", "a/../b", "a//b", "a/", "./a", "a/."] {
            assert_eq!(
                validate_relative_path(bad, false, linux),
                Err(PathError::BadSegment),
                "{bad}"
            );
        }
        assert_eq!(
            validate_relative_path("a\\b", false, linux),
            Err(PathError::BadCharacter)
        );
        assert_eq!(
            validate_relative_path("a\0b", false, linux),
            Err(PathError::BadCharacter)
        );
        let long = "a/".repeat(FS_PATH_MAX_BYTES / 2) + "b";
        assert_eq!(
            validate_relative_path(&long, false, linux),
            Err(PathError::TooLong)
        );
    }

    #[test]
    fn windows_reserved_names_and_streams_are_rejected_only_on_windows() {
        let win = Platform::Windows;
        for bad in [
            "con",
            "NUL.txt",
            "dir/aux",
            "com1",
            "LPT9.log",
            "file.txt:stream",
            "C:",
        ] {
            assert_eq!(
                validate_relative_path(bad, false, win),
                Err(PathError::Reserved),
                "{bad}"
            );
            assert_eq!(
                validate_relative_path(bad, false, Platform::Linux),
                Ok(()),
                "{bad}"
            );
        }
        for ok in ["console", "com10", "lpt0", "nul_safe", "aux2.txt"] {
            assert_eq!(validate_relative_path(ok, false, win), Ok(()), "{ok}");
        }
    }

    #[test]
    fn file_names_are_single_segments() {
        assert_eq!(validate_file_name("a.rs", Platform::Linux), Ok(()));
        assert_eq!(
            validate_file_name("a/b", Platform::Linux),
            Err(PathError::BadSegment)
        );
        assert_eq!(
            validate_file_name("..", Platform::Linux),
            Err(PathError::BadSegment)
        );
    }

    #[test]
    fn error_codes_round_trip() {
        for code in FsErrorCode::ALL {
            assert_eq!(FsErrorCode::parse(code.as_str()), Some(code));
            let json = serde_json::to_string(&code).unwrap();
            assert_eq!(json, format!("\"{}\"", code.as_str()));
        }
        assert_eq!(FsErrorCode::parse("nope"), None);
    }

    #[test]
    fn search_ids_are_bounded() {
        assert!(valid_search_id("s1"));
        assert!(!valid_search_id(""));
        assert!(!valid_search_id(&"x".repeat(SEARCH_ID_CHARS + 1)));
    }

    #[test]
    fn git_hashes_reject_option_injection_and_out_of_range_lengths() {
        assert!(valid_git_hash("a1b2c3d"));
        assert!(valid_git_hash(&"0123456789abcdef".repeat(2)));
        assert!(valid_git_hash(&"a".repeat(40)));
        assert!(valid_git_hash("ABCDEF0"));
        assert!(!valid_git_hash("a1b2c3"));
        assert!(!valid_git_hash(&"a".repeat(41)));
        assert!(!valid_git_hash("--all"));
        assert!(!valid_git_hash("-n10000"));
        assert!(!valid_git_hash("a1b2c3g"));
        assert!(!valid_git_hash("a1b2c3d..HEAD"));
    }
}
