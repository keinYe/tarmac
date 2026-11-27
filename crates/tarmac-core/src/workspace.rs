//! Read-only directory facts (`workspace` request), ported from `packages/daemon/src/workspace.ts`.

use std::fs;
use std::path::{Path, PathBuf};

use tarmac_proto::DirectoryFacts;

pub const WORKSPACE_PATHS: usize = 64;
const MAX_PATH_CHARS: usize = 4096;

pub fn is_directory(dir: &Path) -> bool {
    fs::metadata(dir).is_ok_and(|meta| meta.is_dir())
}

fn locate_head(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let git = dir.join(".git");
        if let Ok(meta) = fs::metadata(&git) {
            if meta.is_dir() {
                return Some(git.join("HEAD"));
            }
            if let Ok(text) = fs::read_to_string(&git)
                && let Some(rest) = text.trim().strip_prefix("gitdir:")
            {
                let target = rest.trim();
                let target_path = Path::new(target);
                let resolved = if target_path.is_absolute() {
                    target_path.to_path_buf()
                } else {
                    dir.join(target_path)
                };
                return Some(resolved.join("HEAD"));
            }
        }
        current = dir.parent();
    }
    None
}

/// Branch name, or `HEAD:<short sha>` when detached, or empty when not in a git repository.
pub fn read_git_branch(dir: &Path) -> String {
    let Some(head) = locate_head(dir) else {
        return String::new();
    };
    let Ok(content) = fs::read_to_string(head) else {
        return String::new();
    };
    let trimmed = content.trim();
    if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
        return branch.to_owned();
    }
    if trimmed.len() >= 7 {
        format!("HEAD:{}", &trimmed[..7])
    } else {
        String::new()
    }
}

pub fn inspect_directories(paths: &[String]) -> Result<Vec<DirectoryFacts>, String> {
    if paths.len() > WORKSPACE_PATHS
        || paths.iter().any(|dir| {
            dir.len() > MAX_PATH_CHARS || dir.contains('\0') || !Path::new(dir).is_absolute()
        })
    {
        return Err("invalid workspace request".to_owned());
    }
    Ok(paths
        .iter()
        .map(|dir| {
            let path = Path::new(dir);
            let exists = is_directory(path);
            let branch = if exists {
                read_git_branch(path)
            } else {
                String::new()
            };
            DirectoryFacts {
                path: dir.clone(),
                exists,
                branch,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_directories_reads_git_branch_detached_and_worktree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("repo");
        let sub = repo.join("nested/dir");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/demo\n").unwrap();

        let detached = dir.path().join("detached");
        fs::create_dir_all(detached.join(".git")).unwrap();
        fs::write(
            detached.join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();

        let gitdir = dir.path().join("wt-gitdir");
        let wt = dir.path().join("wt");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::write(gitdir.join("HEAD"), "ref: refs/heads/worktree-branch\n").unwrap();
        fs::write(wt.join(".git"), "gitdir: ../wt-gitdir\n").unwrap();

        let missing = dir.path().join("does-not-exist");
        let non_git = dir.path().join("plain");
        fs::create_dir_all(&non_git).unwrap();

        let facts = inspect_directories(&[
            sub.to_string_lossy().into_owned(),
            detached.to_string_lossy().into_owned(),
            wt.to_string_lossy().into_owned(),
            missing.to_string_lossy().into_owned(),
            non_git.to_string_lossy().into_owned(),
        ])
        .expect("valid workspace request");

        assert!(facts[0].exists);
        assert_eq!(facts[0].branch, "feat/demo");
        assert_eq!(facts[1].branch, "HEAD:0123456");
        assert_eq!(facts[2].branch, "worktree-branch");
        assert!(!facts[3].exists);
        assert_eq!(facts[3].branch, "");
        assert!(facts[4].exists);
        assert_eq!(facts[4].branch, "");
    }

    #[test]
    fn inspect_directories_rejects_invalid_requests() {
        assert!(inspect_directories(&["relative/path".to_owned()]).is_err());
        assert!(inspect_directories(&["/tmp/with\0nul".to_owned()]).is_err());
        let too_many = vec!["/tmp".to_owned(); WORKSPACE_PATHS + 1];
        assert!(inspect_directories(&too_many).is_err());
        let too_long = vec![format!("/{}", "a".repeat(MAX_PATH_CHARS))];
        assert!(inspect_directories(&too_long).is_err());
    }
}
