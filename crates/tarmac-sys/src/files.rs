//! The daemon token file and the ownership and permission checks of the data directory
//! (docs/app-rust-spec.md section 4.1).

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Name of the token file inside the data directory.
pub const TOKEN_FILE: &str = "daemon.token";

/// Whether a directory must be fsynced after a rename inside it. Windows cannot: FlushFileBuffers
/// needs write access a directory handle lacks, and NTFS journals the rename itself.
pub const SYNCS_DIRECTORIES: bool = cfg!(not(windows));

/// Writes `token` and a newline to `<data_dir>/daemon.token` atomically: a 0600 temporary file in
/// the same directory is written and fsynced, renamed over the target, and on POSIX the directory
/// is fsynced too.
pub fn write_token(data_dir: &Path, token: &str) -> io::Result<()> {
    let temporary = data_dir.join(format!("{TOKEN_FILE}.{}.tmp", std::process::id()));
    let result = write_new(&temporary, format!("{token}\n").as_bytes())
        .and_then(|()| fs::rename(&temporary, data_dir.join(TOKEN_FILE)));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    sync_directory(data_dir)
}

fn write_new(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        let file = options.open(path)?;
        // A leftover file keeps its old mode through O_CREAT; make it private either way.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        write_synced(file, content)
    }
    #[cfg(not(unix))]
    write_synced(options.open(path)?, content)
}

/// Creates `path`, failing when it exists; owner-only (0600) on POSIX. For temporary files that
/// are written, fsynced and renamed over a target.
pub fn create_new_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Creates `path` and missing parents; directories it creates are owner-only (0700) on POSIX.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Ensures `path` exists as an owned, non-symlink directory (0700 on POSIX).
pub fn ensure_private_data_dir(path: &Path) -> Result<(), crate::Error> {
    create_private_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() || !owned_by_current_user(&metadata)
    {
        return Err(crate::Error::NotPrivateDataDir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Opens `path` for append, creating it with 0600 permissions on POSIX.
pub fn open_private_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Flushes an existing file's data to disk by path. Windows `FlushFileBuffers` needs a handle with
/// write access: a read-only handle fails with ERROR_ACCESS_DENIED, and an append handle lacks
/// FILE_WRITE_DATA. Opens without create or truncate.
pub fn sync_file(path: &Path) -> io::Result<()> {
    OpenOptions::new().write(true).open(path)?.sync_all()
}

/// Restricts `path` to owner-only read/write (0600) on POSIX; a no-op on Windows.
pub fn set_private_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Whether `path` exists as a non-symlink directory owned by the current user with private mode.
pub fn is_private_owned_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && owned_by_current_user(&metadata)
            && private_mode(&metadata)
    })
}

/// Whether `path` (absolute) resolves to itself, that is no component is a symlink, junction or
/// `..`. Windows `canonicalize` returns verbatim paths (`\\?\C:\…`, `\\?\UNC\…`) with the
/// on-disk case; those are compared without the prefix and case-insensitively.
pub fn resolves_to_itself(path: &Path) -> io::Result<bool> {
    let resolved = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        let text = resolved.to_string_lossy();
        let plain = match text.strip_prefix(r"\\?\UNC\") {
            Some(rest) => format!(r"\\{rest}"),
            None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned(),
        };
        Ok(plain.eq_ignore_ascii_case(&path.to_string_lossy()))
    }
    #[cfg(not(windows))]
    Ok(resolved == path)
}

/// Device and inode of a file, telling a replaced file from one that was appended to. `None` on
/// Windows, where stable Rust exposes no file index.
pub fn identity(metadata: &Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn write_synced(mut file: File, content: &[u8]) -> io::Result<()> {
    file.write_all(content)?;
    file.sync_all()
}

/// The token in `<data_dir>/daemon.token`, or `None` when the file is missing, unreadable or does
/// not hold exactly 64 lower-case hex digits (surrounding whitespace aside).
pub fn read_token(data_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(data_dir.join(TOKEN_FILE)).ok()?;
    let token = text.trim();
    let valid = token.len() == 64
        && token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    valid.then(|| token.to_owned())
}

/// Flushes a directory's entries after a rename. A no-op where [`SYNCS_DIRECTORIES`] is false.
pub fn sync_directory(directory: &Path) -> io::Result<()> {
    if SYNCS_DIRECTORIES {
        File::open(directory)?.sync_all()?;
    }
    Ok(())
}

/// Whether the current user owns the file. Always true on Windows, whose per-user profile ACL
/// protects the data directory and whose metadata has no owner.
pub fn owned_by_current_user(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.uid() == crate::unix::current_uid()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        true
    }
}

/// Whether group and others have no permission bits. Always true on Windows, whose mode bits are
/// synthesized from the read-only attribute and say nothing about access.
pub fn private_mode(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        mode_is_private(metadata.mode())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        true
    }
}

#[cfg(unix)]
const fn mode_is_private(mode: u32) -> bool {
    mode & 0o077 == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    #[test]
    fn token_file_is_written_atomically_and_read_back_only_when_valid() {
        let dir = temp_dir();
        assert_eq!(
            read_token(dir.path()),
            None,
            "a missing token is retried, not invented"
        );
        let token = "0123456789abcdef".repeat(4);
        write_token(dir.path(), &token).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join(TOKEN_FILE)).unwrap(),
            format!("{token}\n")
        );
        assert_eq!(read_token(dir.path()), Some(token.clone()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(TOKEN_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            leftovers,
            [TOKEN_FILE],
            "the temporary file is renamed away"
        );

        // Replacing keeps the file private and swaps the content.
        let next = "f".repeat(64);
        write_token(dir.path(), &next).unwrap();
        assert_eq!(read_token(dir.path()), Some(next));
    }

    #[test]
    fn malformed_token_files_count_as_missing() {
        let dir = temp_dir();
        for content in [
            "not-a-token\n",
            &"A".repeat(64),
            &"a".repeat(63),
            &"a".repeat(65),
            "",
        ] {
            fs::write(dir.path().join(TOKEN_FILE), content).unwrap();
            assert_eq!(read_token(dir.path()), None, "{content:?}");
        }
        fs::write(dir.path().join(TOKEN_FILE), [0xff, 0xfe]).unwrap();
        assert_eq!(read_token(dir.path()), None, "non-UTF-8 content");
    }

    #[test]
    fn directories_are_fsynced_only_on_posix() {
        assert_eq!(SYNCS_DIRECTORIES, !cfg!(windows));
        let dir = temp_dir();
        sync_directory(dir.path()).unwrap();
    }

    /// Regression: on Windows, a daemon's batched journal flush used a read-only handle, failed
    /// with ERROR_ACCESS_DENIED and poisoned the input journal, so every later hook was rejected.
    #[test]
    fn appended_files_sync_by_path_without_truncating_or_creating() {
        let dir = temp_dir();
        let path = dir.path().join("journal.jsonl");
        open_private_append(&path)
            .unwrap()
            .write_all(b"a\n")
            .unwrap();
        open_private_append(&path)
            .unwrap()
            .write_all(b"b\n")
            .unwrap();
        sync_file(&path).unwrap();
        sync_file(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"a\nb\n");

        let missing = dir.path().join("missing.jsonl");
        assert_eq!(
            sync_file(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!missing.exists(), "a flush never creates the file");
    }

    #[cfg(unix)]
    #[test]
    fn posix_keeps_uid_and_mode_checks() {
        use std::os::unix::fs::PermissionsExt;
        assert!(!mode_is_private(0o40777));
        assert!(!mode_is_private(0o40750));
        assert!(mode_is_private(0o40700));
        assert!(mode_is_private(0o100600));
        let dir = temp_dir();
        let metadata = fs::metadata(dir.path()).unwrap();
        assert!(owned_by_current_user(&metadata));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!private_mode(&fs::metadata(dir.path()).unwrap()));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(private_mode(&fs::metadata(dir.path()).unwrap()));
    }

    // Pending verification on a real Windows machine.
    #[cfg(windows)]
    #[test]
    fn windows_ownership_relies_on_the_profile_acl() {
        let dir = temp_dir();
        let metadata = fs::metadata(dir.path()).unwrap();
        assert!(owned_by_current_user(&metadata));
        assert!(private_mode(&metadata));
    }
}
