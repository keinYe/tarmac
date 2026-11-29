//! Project file access for the file browser (docs/app-rust-spec.md section 14): canonical
//! project roots, the boundary every path must stay inside, atomic whole-file writes and the
//! trash. Relative paths reaching this module were validated by `tarmac_proto`
//! (`validate_relative_path`): `/`-separated, no empty, `.` or `..` segments.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Why a path cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum BoundaryError {
    #[error("no such file or directory")]
    NotFound,
    #[error("path resolves outside the project root")]
    Outside,
    #[error(transparent)]
    Io(#[from] io::Error),
}

fn classify(error: io::Error) -> BoundaryError {
    if error.kind() == io::ErrorKind::NotFound {
        BoundaryError::NotFound
    } else {
        BoundaryError::Io(error)
    }
}

/// A canonical project root on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRoot {
    canonical: PathBuf,
}

impl ProjectRoot {
    /// Canonicalizes `root`, which must be an existing directory.
    pub fn open(root: &Path) -> Result<ProjectRoot, BoundaryError> {
        let canonical = fs::canonicalize(root).map_err(classify)?;
        if !canonical.is_dir() {
            return Err(BoundaryError::Io(io::Error::new(
                io::ErrorKind::NotADirectory,
                "project root is not a directory",
            )));
        }
        Ok(ProjectRoot { canonical })
    }

    pub fn path(&self) -> &Path {
        &self.canonical
    }

    /// The canonical root as the client should see it (Windows: without the `\\?\` prefix).
    pub fn display(&self) -> String {
        simplify(&self.canonical).to_string_lossy().into_owned()
    }

    /// The home directory or a filesystem root: such projects are read-only (section 14.2).
    pub fn is_home_or_filesystem_root(&self) -> bool {
        if self.canonical.parent().is_none() {
            return true;
        }
        crate::env::home_dir()
            .and_then(|home| fs::canonicalize(home).ok())
            .is_some_and(|home| home == self.canonical)
    }

    /// True when the canonical `path` lies inside the root (the root itself included).
    pub fn contains(&self, canonical: &Path) -> bool {
        canonical.starts_with(&self.canonical)
    }

    /// `rel` joined onto the root without resolving anything.
    pub fn join(&self, rel: &str) -> PathBuf {
        let mut path = self.canonical.clone();
        for segment in rel.split('/').filter(|s| !s.is_empty()) {
            path.push(segment);
        }
        path
    }

    /// For reading: the path to open, and whether it resolves outside the root through a
    /// symlink (such targets are readable but never written, section 14.2).
    pub fn resolve_read(&self, rel: &str) -> Result<(PathBuf, bool), BoundaryError> {
        let joined = self.join(rel);
        let canonical = fs::canonicalize(&joined).map_err(classify)?;
        let outside = !self.contains(&canonical);
        Ok((joined, outside))
    }

    /// The canonical parent directory of `rel`, which must exist and stay inside the root.
    fn parent_of(&self, rel: &str) -> Result<(PathBuf, String), BoundaryError> {
        let (parent_rel, name) = match rel.rfind('/') {
            Some(at) => (&rel[..at], &rel[at + 1..]),
            None => ("", rel),
        };
        if name.is_empty() {
            return Err(BoundaryError::Outside);
        }
        let parent = fs::canonicalize(self.join(parent_rel)).map_err(classify)?;
        if !self.contains(&parent) {
            return Err(BoundaryError::Outside);
        }
        Ok((parent, name.to_owned()))
    }

    /// For writing a file's content: the canonical path to replace. A symlink inside the root
    /// is written through when its target stays inside; a target outside is refused.
    pub fn resolve_write(&self, rel: &str) -> Result<PathBuf, BoundaryError> {
        let (parent, name) = self.parent_of(rel)?;
        let target = parent.join(&name);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let resolved = fs::canonicalize(&target).map_err(classify)?;
                if self.contains(&resolved) {
                    Ok(resolved)
                } else {
                    Err(BoundaryError::Outside)
                }
            }
            _ => Ok(target),
        }
    }

    /// For create, rename and delete: the entry itself (a symlink is not followed). The parent
    /// must exist inside the root.
    pub fn resolve_entry(&self, rel: &str) -> Result<PathBuf, BoundaryError> {
        let (parent, name) = self.parent_of(rel)?;
        Ok(parent.join(name))
    }
}

/// Removes the Windows verbatim prefix (`\\?\C:\x` becomes `C:\x`) where that is lossless.
pub fn simplify(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\")
            && rest.len() >= 3
            && rest.as_bytes()[1] == b':'
            && rest.len() < 260
        {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Replaces `path` with `data`: a temporary file in the same directory is written, synced and
/// renamed over the target, keeping the target's permissions. A missing target is created.
pub fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    let name = path
        .file_name()
        .unwrap_or(OsStr::new("file"))
        .to_string_lossy();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let unique = format!(
        ".{name}.tarmac-{}-{nanos:x}-{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let temp = dir.join(unique);
    let permissions = fs::metadata(path).ok().map(|meta| meta.permissions());
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        if let Some(permissions) = permissions {
            fs::set_permissions(&temp, permissions)?;
        }
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        let _ = crate::files::sync_directory(dir);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Whether moving files of this project to the trash works (section 14.3 `fs-project.trash`).
pub fn trash_supported(root: &ProjectRoot) -> bool {
    imp::trash_supported(root.path())
}

/// Moves `path` (file or directory, symlinks not followed) to the trash.
pub fn move_to_trash(path: &Path) -> io::Result<()> {
    trash::delete(path).map_err(|error| io::Error::other(error.to_string()))
}

/// Deletes `path` for good: a directory with its content, a symlink as the link itself.
pub fn delete_permanently(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    /// The freedesktop home trash, or the nearest existing ancestor of where it would be.
    fn home_trash() -> Option<PathBuf> {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| crate::env::home_dir().map(|h| h.join(".local/share")))?;
        Some(data.join("Trash"))
    }

    /// The home trash works when it lives on the project's filesystem (a rename, no copy).
    pub fn trash_supported(root: &Path) -> bool {
        let Ok(root_dev) = std::fs::metadata(root).map(|m| m.dev()) else {
            return false;
        };
        let Some(mut probe) = home_trash() else {
            return false;
        };
        loop {
            if let Ok(meta) = std::fs::metadata(&probe) {
                return meta.dev() == root_dev;
            }
            if !probe.pop() {
                return false;
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::path::Path;

    pub fn trash_supported(_root: &Path) -> bool {
        true
    }
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Path, Prefix};

    /// The recycle bin covers local fixed disks; network and removable drives have none.
    pub fn trash_supported(root: &Path) -> bool {
        let letter = match root.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
                _ => return false,
            },
            _ => return false,
        };
        let drive: Vec<u16> = std::ffi::OsStr::new(&format!("{}:\\", letter as char))
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: `drive` is a NUL-terminated UTF-16 string that outlives the call.
        #[allow(unsafe_code)]
        let kind =
            unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(drive.as_ptr()) };
        // DRIVE_FIXED (WindowsProgramming); kept literal to avoid another windows-sys feature.
        const DRIVE_FIXED: u32 = 3;
        kind == DRIVE_FIXED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> (tempfile::TempDir, ProjectRoot) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();
        let root = ProjectRoot::open(dir.path()).unwrap();
        (dir, root)
    }

    #[test]
    fn reads_inside_the_root_resolve_and_missing_files_are_not_found() {
        let (_dir, root) = project();
        let (path, outside) = root.resolve_read("src/a.rs").unwrap();
        assert!(!outside);
        assert_eq!(fs::read_to_string(path).unwrap(), "fn a() {}\n");
        assert!(matches!(
            root.resolve_read("src/none.rs"),
            Err(BoundaryError::NotFound)
        ));
        assert!(matches!(
            root.resolve_write("none/x.rs"),
            Err(BoundaryError::NotFound)
        ));
    }

    #[test]
    fn writes_create_and_replace_atomically_keeping_permissions() {
        let (dir, root) = project();
        let target = root.resolve_write("src/new.txt").unwrap();
        atomic_write(&target, b"one").unwrap();
        assert_eq!(fs::read(dir.path().join("src/new.txt")).unwrap(), b"one");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
            atomic_write(&target, b"two").unwrap();
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
        }
        assert_eq!(fs::read(&target).unwrap().len(), 3);
        let leftovers: Vec<_> = fs::read_dir(dir.path().join("src"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tarmac-"))
            .collect();
        assert!(leftovers.is_empty(), "no temporary files remain");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_leaving_the_root_are_readable_but_never_written() {
        let (dir, root) = project();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("dirlink")).unwrap();
        let (_, is_outside) = root.resolve_read("link").unwrap();
        assert!(is_outside);
        assert!(matches!(
            root.resolve_write("link"),
            Err(BoundaryError::Outside)
        ));
        assert!(matches!(
            root.resolve_write("dirlink/new"),
            Err(BoundaryError::Outside)
        ));
        assert!(matches!(
            root.resolve_entry("dirlink/secret"),
            Err(BoundaryError::Outside)
        ));
        // The link entry itself can be renamed or deleted: it lies inside the root.
        assert_eq!(
            root.resolve_entry("link").unwrap(),
            root.path().join("link")
        );
        // A link to a file inside the root is written through, keeping the link.
        std::os::unix::fs::symlink(dir.path().join("src/a.rs"), dir.path().join("inner")).unwrap();
        let through = root.resolve_write("inner").unwrap();
        assert_eq!(through, root.path().join("src/a.rs"));
        atomic_write(&through, b"x").unwrap();
        assert!(
            fs::symlink_metadata(dir.path().join("inner"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(dir.path().join("inner")).unwrap(), b"x");
    }

    #[test]
    fn filesystem_roots_are_read_only_projects() {
        let (_dir, root) = project();
        assert!(!root.is_home_or_filesystem_root());
        let top = ProjectRoot::open(Path::new(if cfg!(windows) { "C:\\" } else { "/" })).unwrap();
        assert!(top.is_home_or_filesystem_root());
    }

    #[test]
    fn permanent_delete_removes_files_and_trees() {
        let (dir, root) = project();
        delete_permanently(&root.resolve_entry("src").unwrap()).unwrap();
        assert!(!dir.path().join("src").exists());
    }
}
