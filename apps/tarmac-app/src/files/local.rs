//! Copies of remote files on this machine (docs/app-rust-spec.md sections 15.3 and 15.4):
//! HTML written to a private temporary directory for the browser, and "save a copy here"
//! while a remote host is unreachable. Nothing else of a remote file touches the local disk.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tarmac_sys::files::{create_new_private, create_private_dir_all, set_private_mode};

/// Previews older than this, left by an App that did not exit cleanly, are removed at start.
pub const STALE_PREVIEW_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// `<base>/tarmac-preview/<pid>`: this App's previews; `base` is the system temp directory.
pub fn preview_dir(base: &Path, pid: u32) -> PathBuf {
    base.join("tarmac-preview").join(pid.to_string())
}

fn safe_segment(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "_".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Writes `bytes` as the preview of `path` from `host`; the directory is owner-only and the
/// file 0600 on POSIX. Returns the file to open.
pub fn write_preview(
    base: &Path,
    pid: u32,
    host: &str,
    path: &str,
    bytes: &[u8],
) -> io::Result<PathBuf> {
    let dir = preview_dir(base, pid).join(safe_segment(host));
    create_private_dir_all(&dir)?;
    let name = path.rsplit('/').next().unwrap_or(path);
    let file = dir.join(safe_segment(name));
    if file.exists() {
        fs::remove_file(&file)?;
    }
    let mut out = create_new_private(&file)?;
    out.write_all(bytes)?;
    set_private_mode(&file)?;
    Ok(file)
}

/// Removes this App's previews and any left over for longer than `stale`.
pub fn clean_previews(base: &Path, pid: u32, stale: Duration) {
    let root = base.join("tarmac-preview");
    let _ = fs::remove_dir_all(preview_dir(base, pid));
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= stale);
        if old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// `dir/name`, or `name (1).ext`, `name (2).ext`… when taken.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(at) if at > 0 => (&name[..at], &name[at..]),
        _ => (name, ""),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|candidate| !candidate.exists())
        .expect("some name is free")
}

/// Saves a copy of a file into `dir` without replacing anything there.
pub fn save_copy(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = unique_path(dir, &safe_segment(name));
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    out.write_all(bytes)?;
    Ok(path)
}

/// Writes `bytes` to a path the user chose in a save dialog (replacing it, as they asked).
pub fn write_chosen(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::write(path, bytes)
}

/// Where copies go when no save dialog can be shown: Downloads, else the home directory.
pub fn fallback_dir() -> Option<PathBuf> {
    let home = std::env::home_dir()?;
    let downloads = home.join("Downloads");
    Some(if downloads.is_dir() { downloads } else { home })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_are_private_per_app_and_cleaned_up() {
        let base = tempfile::tempdir().unwrap();
        let file =
            write_preview(base.path(), 42, "lab:1/x", "site/index.html", b"<h1>a</h1>").unwrap();
        assert_eq!(
            file,
            base.path().join("tarmac-preview/42/lab_1_x/index.html")
        );
        assert_eq!(fs::read(&file).unwrap(), b"<h1>a</h1>");
        // Writing again replaces the copy.
        write_preview(base.path(), 42, "lab:1/x", "site/index.html", b"new").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(file.parent().unwrap()), 0o700);
        }
        let other = write_preview(base.path(), 7, "local", "a.html", b"x").unwrap();
        clean_previews(base.path(), 42, STALE_PREVIEW_AGE);
        assert!(!preview_dir(base.path(), 42).exists(), "own previews go");
        assert!(other.exists(), "another App's recent previews stay");
        clean_previews(base.path(), 1, Duration::ZERO);
        assert!(!other.exists(), "stale previews go");
    }

    #[test]
    fn copies_never_replace_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let first = save_copy(dir.path(), "notes.md", b"1").unwrap();
        let second = save_copy(dir.path(), "notes.md", b"2").unwrap();
        let third = save_copy(dir.path(), "notes.md", b"3").unwrap();
        assert_eq!(first, dir.path().join("notes.md"));
        assert_eq!(second, dir.path().join("notes (1).md"));
        assert_eq!(third, dir.path().join("notes (2).md"));
        assert_eq!(fs::read(&first).unwrap(), b"1");
        assert_eq!(
            unique_path(dir.path(), "Makefile"),
            dir.path().join("Makefile")
        );
        assert_eq!(safe_segment("../.."), "_");
    }
}
