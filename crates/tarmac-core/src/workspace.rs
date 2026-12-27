//! Read-only directory facts (`workspace` request), ported from `packages/daemon/src/workspace.ts`.

use std::fs;
use std::path::{Component, Path, PathBuf};

use tarmac_proto::DirectoryFacts;

pub const WORKSPACE_PATHS: usize = 64;
const MAX_PATH_CHARS: usize = 4096;

pub fn is_directory(dir: &Path) -> bool {
    fs::metadata(dir).is_ok_and(|meta| meta.is_dir())
}

/// The Git directory of the work tree that contains a path.
struct GitDir {
    path: PathBuf,
    /// Named by a `.git` file rather than being the `.git` directory itself.
    linked: bool,
}

fn locate_git_dir(start: &Path) -> Option<GitDir> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let git = dir.join(".git");
        if let Ok(meta) = fs::metadata(&git) {
            if meta.is_dir() {
                return Some(GitDir {
                    path: git,
                    linked: false,
                });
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
                return Some(GitDir {
                    path: resolved,
                    linked: true,
                });
            }
        }
        current = dir.parent();
    }
    None
}

/// Resolves `.` and `..` by name, without touching the disk or following links.
fn lexically_normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// Root of the main work tree when `git` is `<main>/.git/worktrees/<name>`. Submodules, work
/// trees of a bare repository and main work trees that are gone give nothing.
fn main_work_tree(git: &GitDir) -> Option<PathBuf> {
    if !git.linked {
        return None;
    }
    let path = lexically_normal(&git.path);
    let worktrees = path.parent()?;
    let common = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || common.file_name()? != ".git" {
        return None;
    }
    let config = fs::read_to_string(common.join("config")).ok()?;
    let bare = config.lines().any(|line| {
        line.split_once('=')
            .is_some_and(|(key, value)| key.trim() == "bare" && value.trim() == "true")
    });
    if bare {
        return None;
    }
    common.parent().map(Path::to_path_buf)
}

/// Branch name, or `HEAD:<short sha>` when detached, or empty when it cannot be read.
fn read_git_branch(git: &GitDir) -> String {
    let Ok(content) = fs::read_to_string(git.path.join("HEAD")) else {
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
            let git = exists.then(|| locate_git_dir(path)).flatten();
            DirectoryFacts {
                path: dir.clone(),
                exists,
                branch: git.as_ref().map(read_git_branch).unwrap_or_default(),
                worktree_of: git
                    .as_ref()
                    .and_then(main_work_tree)
                    .map(|main| main.to_string_lossy().into_owned()),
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
    fn linked_worktrees_name_their_main_work_tree_and_nothing_else_does() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let git_dir = |path: &str, config: &str| {
            fs::create_dir_all(root.join(path)).unwrap();
            fs::write(root.join(path).join("HEAD"), "ref: refs/heads/fix/login\n").unwrap();
            if !config.is_empty() {
                let common = root.join(path.split("/worktrees").next().unwrap());
                fs::write(common.join("config"), config).unwrap();
            }
        };
        let work_tree = |path: &str, gitdir: &str| {
            fs::create_dir_all(root.join(path).join("src")).unwrap();
            fs::write(root.join(path).join(".git"), format!("gitdir: {gitdir}\n")).unwrap();
            root.join(path).to_string_lossy().into_owned()
        };
        let at = |path: &str| root.join(path).to_string_lossy().into_owned();
        let normal = "[core]\n\tbare = false\n";
        git_dir("main/.git/worktrees/fix", normal);
        git_dir("main/.git/modules/lib", normal);
        git_dir("main/.git/modules/lib/worktrees/lib-fix", "");
        git_dir("store.git/worktrees/fix", "[core]\n\tbare = true\n");
        git_dir("hub/.git/worktrees/fix", "[core]\n\tbare = true\n");

        let absolute = work_tree("fix", &at("main/.git/worktrees/fix"));
        let relative = work_tree("near/fix", "../../main/.git/worktrees/fix");
        let nested = format!("{absolute}/src");
        let others = [
            work_tree("main/lib", "../.git/modules/lib"),
            work_tree("lib-fix", &at("main/.git/modules/lib/worktrees/lib-fix")),
            work_tree("of-bare", &at("store.git/worktrees/fix")),
            work_tree("of-bare-dot-git", &at("hub/.git/worktrees/fix")),
            work_tree("orphan", &at("gone/.git/worktrees/fix")),
            at("main"),
        ];

        for path in [absolute, relative, nested] {
            let facts = inspect_directories(std::slice::from_ref(&path)).unwrap();
            assert_eq!(facts[0].branch, "fix/login", "{path}");
            assert_eq!(facts[0].worktree_of, Some(at("main")), "{path}");
        }
        for facts in inspect_directories(&others).unwrap() {
            assert_eq!(facts.worktree_of, None, "{}", facts.path);
        }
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
