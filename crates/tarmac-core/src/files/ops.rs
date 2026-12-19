//! Blocking file operations behind the section 14.3 requests.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tarmac_proto::{
    CreateKind, DeleteMode, DirEntry, DirListing, EntryKind, FS_BINARY_SNIFF_BYTES,
    FS_LIST_MAX_ENTRIES, FS_OPEN_MAX_BYTES, FS_READ_CHUNK_BYTES, FS_WRITE_MAX_BYTES, FileChunk,
    FileIndex, FileStat, FileWritten, FsErrorCode, INDEX_MAX_PATHS, Platform, ProjectInfo, Request,
    validate_relative_path,
};
use tarmac_sys::project::{
    ProjectRoot, atomic_write, delete_permanently, move_to_trash, trash_supported,
};

use super::{FsFailure, FsResult, git};

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
/// Cached versions kept before the cache is cleared.
const VERSION_CACHE_ENTRIES: usize = 256;

/// Size, modification time and SHA-256 of a file when it was last hashed.
type CachedVersion = (u64, Option<SystemTime>, String);

/// SHA-256 of whole files, keyed by path and reused while size and modification time stay the
/// same, so that reading a large file part by part hashes it once.
#[derive(Default)]
pub struct VersionCache {
    entries: StdMutex<HashMap<PathBuf, CachedVersion>>,
}

impl VersionCache {
    pub fn version(&self, path: &Path, meta: &Metadata) -> io::Result<String> {
        let key = (meta.len(), meta.modified().ok());
        {
            let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((len, modified, version)) = entries.get(path)
                && (*len, *modified) == key
            {
                return Ok(version.clone());
            }
        }
        let mut hasher = Sha256::new();
        let mut file = File::open(path)?;
        let mut buffer = vec![0u8; 256 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let version = hex(&hasher.finalize());
        self.remember(path, meta, version.clone());
        Ok(version)
    }

    fn remember(&self, path: &Path, meta: &Metadata, version: String) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= VERSION_CACHE_ENTRIES {
            entries.clear();
        }
        entries.insert(
            path.to_path_buf(),
            (meta.len(), meta.modified().ok(), version),
        );
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn version_of(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

pub fn dispatch(root: &ProjectRoot, request: Request, versions: &VersionCache) -> FsResult<Value> {
    let value = match request {
        Request::FsProject { .. } => to_value(project(root)),
        Request::FsList { path, .. } => to_value(list(root, &path)?),
        Request::FsStat { path, .. } => to_value(stat(root, &path, versions)?),
        Request::FsRead {
            path,
            offset,
            length,
            ..
        } => to_value(read(root, &path, offset, length, versions)?),
        Request::FsWrite {
            path,
            data,
            base_version,
            ..
        } => to_value(write(
            root,
            &path,
            &data,
            base_version.as_deref(),
            versions,
        )?),
        Request::FsCreate { path, kind, .. } => {
            create(root, &path, kind)?;
            Value::Null
        }
        Request::FsRename { from, to, .. } => {
            rename(root, &from, &to)?;
            Value::Null
        }
        Request::FsDelete { path, mode, .. } => {
            delete(root, &path, mode)?;
            Value::Null
        }
        Request::GitStatus { .. } => to_value(git::status(root.path())),
        Request::GitDiff { path, .. } => {
            check_path(&path, false)?;
            to_value(git::diff(root.path(), &path))
        }
        Request::GitLog {
            all_branches,
            limit,
            after,
            ..
        } => to_value(git::log(
            root.path(),
            all_branches,
            limit,
            after.as_deref(),
        )?),
        Request::GitShow { hash, .. } => to_value(git::show(root.path(), &hash)?),
        Request::FsIndex { .. } => to_value(index(root)),
        _ => return Err(FsFailure::new(FsErrorCode::Io, "not a file request")),
    };
    Ok(value)
}

fn to_value<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn check_path(path: &str, allow_root: bool) -> FsResult<()> {
    validate_relative_path(path, allow_root, Platform::current())
        .map_err(|error| FsFailure::new(FsErrorCode::BadPath, error.to_string()))
}

fn writable(root: &ProjectRoot) -> FsResult<()> {
    if root.is_home_or_filesystem_root() {
        return Err(FsFailure::new(
            FsErrorCode::ReadOnly,
            "the home directory and filesystem roots are read-only projects",
        ));
    }
    Ok(())
}

pub fn io_failure(error: io::Error) -> FsFailure {
    match error.kind() {
        io::ErrorKind::NotFound => FsFailure::new(FsErrorCode::NotFound, error.to_string()),
        io::ErrorKind::AlreadyExists => FsFailure::new(FsErrorCode::Exists, error.to_string()),
        _ => FsFailure::new(FsErrorCode::Io, error.to_string()),
    }
}

fn mtime_ms(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn kind_of(meta: &Metadata) -> EntryKind {
    if meta.is_dir() {
        EntryKind::Dir
    } else {
        EntryKind::File
    }
}

/// `/`-separated path of `path` relative to the root.
pub fn relative(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

fn project(root: &ProjectRoot) -> ProjectInfo {
    ProjectInfo {
        root: root.display(),
        read_only: root.is_home_or_filesystem_root(),
        trash: trash_supported(root),
        git: git::available(root.path()),
    }
}

/// Names in `dir` not excluded by the project's ignore rules (parent `.gitignore` files apply).
fn visible_names(dir: &Path) -> HashSet<OsString> {
    ignore::WalkBuilder::new(dir)
        .max_depth(Some(1))
        .hidden(false)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.depth() == 1)
        .map(|entry| entry.file_name().to_os_string())
        .collect()
}

fn list(root: &ProjectRoot, path: &str) -> FsResult<DirListing> {
    check_path(path, true)?;
    let (dir, outside) = root.resolve_read(path)?;
    let meta = fs::metadata(&dir).map_err(io_failure)?;
    if !meta.is_dir() {
        return Err(FsFailure::new(FsErrorCode::NotDir, "not a directory"));
    }
    let visible = visible_names(&dir);
    let mut entries = Vec::new();
    let mut truncated = false;
    for entry in fs::read_dir(&dir).map_err(io_failure)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        if entries.len() >= FS_LIST_MAX_ENTRIES {
            truncated = true;
            break;
        }
        let entry_path = entry.path();
        let Ok(link_meta) = fs::symlink_metadata(&entry_path) else {
            continue;
        };
        let (kind, size, mtime, leaves) = if link_meta.file_type().is_symlink() {
            match fs::metadata(&entry_path) {
                Ok(target) => {
                    let leaves = fs::canonicalize(&entry_path).map_or(true, |c| !root.contains(&c));
                    (kind_of(&target), target.len(), mtime_ms(&target), leaves)
                }
                Err(_) => (EntryKind::Symlink, 0, mtime_ms(&link_meta), false),
            }
        } else {
            (
                kind_of(&link_meta),
                link_meta.len(),
                mtime_ms(&link_meta),
                false,
            )
        };
        entries.push(DirEntry {
            ignored: !visible.contains(&name),
            name: name.to_string_lossy().into_owned(),
            kind,
            size,
            mtime,
            outside: outside || leaves,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(DirListing { entries, truncated })
}

fn stat(root: &ProjectRoot, path: &str, versions: &VersionCache) -> FsResult<FileStat> {
    check_path(path, true)?;
    let (target, _) = root.resolve_read(path)?;
    let meta = fs::metadata(&target).map_err(io_failure)?;
    let version = if meta.is_file() && meta.len() <= FS_OPEN_MAX_BYTES {
        Some(versions.version(&target, &meta).map_err(io_failure)?)
    } else {
        None
    };
    Ok(FileStat {
        kind: kind_of(&meta),
        size: meta.len(),
        mtime: mtime_ms(&meta),
        version,
    })
}

fn read(
    root: &ProjectRoot,
    path: &str,
    offset: u64,
    length: u32,
    versions: &VersionCache,
) -> FsResult<FileChunk> {
    check_path(path, false)?;
    if length > FS_READ_CHUNK_BYTES {
        return Err(FsFailure::new(FsErrorCode::Limit, "length exceeds 1 MiB"));
    }
    let (target, _) = root.resolve_read(path)?;
    let meta = fs::metadata(&target).map_err(io_failure)?;
    if !meta.is_file() {
        return Err(FsFailure::new(FsErrorCode::Io, "not a regular file"));
    }
    if meta.len() > FS_OPEN_MAX_BYTES {
        return Err(FsFailure::new(FsErrorCode::TooLarge, "file exceeds 50 MiB"));
    }
    let version = versions.version(&target, &meta).map_err(io_failure)?;
    let mut file = File::open(&target).map_err(io_failure)?;
    let mut head = Vec::with_capacity(FS_BINARY_SNIFF_BYTES);
    (&mut file)
        .take(FS_BINARY_SNIFF_BYTES as u64)
        .read_to_end(&mut head)
        .map_err(io_failure)?;
    let binary = head.contains(&0);
    let bom = head.starts_with(UTF8_BOM);
    file.seek(SeekFrom::Start(offset)).map_err(io_failure)?;
    let mut data = Vec::with_capacity(length as usize);
    file.take(u64::from(length))
        .read_to_end(&mut data)
        .map_err(io_failure)?;
    Ok(FileChunk {
        data,
        size: meta.len(),
        mtime: mtime_ms(&meta),
        version,
        binary,
        bom,
    })
}

fn write(
    root: &ProjectRoot,
    path: &str,
    data: &[u8],
    base_version: Option<&str>,
    versions: &VersionCache,
) -> FsResult<FileWritten> {
    check_path(path, false)?;
    writable(root)?;
    if data.len() > FS_WRITE_MAX_BYTES {
        return Err(FsFailure::new(FsErrorCode::Limit, "file exceeds 5 MiB"));
    }
    let target = root.resolve_write(path)?;
    match fs::metadata(&target) {
        Ok(meta) if meta.is_dir() => {
            return Err(FsFailure::new(
                FsErrorCode::Exists,
                "a directory has this name",
            ));
        }
        Ok(meta) => {
            let current = versions.version(&target, &meta).map_err(io_failure)?;
            match base_version {
                Some(base) if base == current => {}
                Some(_) => {
                    return Err(FsFailure::new(
                        FsErrorCode::Changed,
                        "the file changed on disk since it was read",
                    ));
                }
                None => {
                    return Err(FsFailure::new(
                        FsErrorCode::Exists,
                        "the file already exists",
                    ));
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if base_version.is_some() {
                return Err(FsFailure::new(
                    FsErrorCode::Changed,
                    "the file was deleted on disk since it was read",
                ));
            }
        }
        Err(error) => return Err(io_failure(error)),
    }
    atomic_write(&target, data).map_err(io_failure)?;
    let meta = fs::metadata(&target).map_err(io_failure)?;
    let version = version_of(data);
    versions.remember(&target, &meta, version.clone());
    Ok(FileWritten {
        version,
        mtime: mtime_ms(&meta),
    })
}

fn create(root: &ProjectRoot, path: &str, kind: CreateKind) -> FsResult<()> {
    check_path(path, false)?;
    writable(root)?;
    let target = root.resolve_entry(path)?;
    if fs::symlink_metadata(&target).is_ok() {
        return Err(FsFailure::new(
            FsErrorCode::Exists,
            "an entry with this name exists",
        ));
    }
    match kind {
        CreateKind::File => fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map(drop),
        CreateKind::Dir => fs::create_dir(&target),
    }
    .map_err(io_failure)
}

fn rename(root: &ProjectRoot, from: &str, to: &str) -> FsResult<()> {
    check_path(from, false)?;
    check_path(to, false)?;
    writable(root)?;
    let source = root.resolve_entry(from)?;
    let target = root.resolve_entry(to)?;
    fs::symlink_metadata(&source).map_err(io_failure)?;
    if source == target {
        return Ok(());
    }
    if fs::symlink_metadata(&target).is_ok() {
        return Err(FsFailure::new(
            FsErrorCode::Exists,
            "an entry with the new name exists",
        ));
    }
    if target.starts_with(&source) {
        return Err(FsFailure::new(
            FsErrorCode::BadPath,
            "a directory cannot move into itself",
        ));
    }
    fs::rename(&source, &target).map_err(io_failure)
}

fn delete(root: &ProjectRoot, path: &str, mode: DeleteMode) -> FsResult<()> {
    check_path(path, false)?;
    writable(root)?;
    let target = root.resolve_entry(path)?;
    fs::symlink_metadata(&target).map_err(io_failure)?;
    match mode {
        DeleteMode::Trash => {
            if !trash_supported(root) {
                return Err(FsFailure::new(
                    FsErrorCode::TrashUnavailable,
                    "this project has no trash",
                ));
            }
            move_to_trash(&target).map_err(io_failure)
        }
        DeleteMode::Permanent => delete_permanently(&target).map_err(io_failure),
    }
}

fn index(root: &ProjectRoot) -> FileIndex {
    let mut paths = Vec::new();
    let mut truncated = false;
    let walker = ignore::WalkBuilder::new(root.path())
        .hidden(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    for entry in walker.filter_map(Result::ok) {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if paths.len() >= INDEX_MAX_PATHS {
            truncated = true;
            break;
        }
        if let Some(rel) = relative(root.path(), entry.path()) {
            paths.push(rel);
        }
    }
    paths.sort();
    FileIndex { paths, truncated }
}
