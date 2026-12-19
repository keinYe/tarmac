//! Protocol v5 project file requests against a real daemon (docs/app-rust-spec.md section 14).
//! Trash moves are not exercised here: they would land in the user's real trash; they are
//! covered by the manual acceptance on real machines.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use tarmac_proto::{
    AsyncClient, ClientError, CreateKind, DeleteMode, DesktopRegistered, DirListing, EntryKind,
    FileChunk, FileIndex, FileStat, FileWritten, GIT_HISTORY_VERSION, GitCommitFileStatus,
    GitDiffResult, GitFileStatus, GitLogResult, GitShowResult, GitStatusResult, ProjectInfo,
    Request, ServerEvent, result_as,
};
use tokio::sync::mpsc::UnboundedReceiver;

use common::{TestDaemon, create_fake_agent};

const WAIT: Duration = Duration::from_secs(10);

struct Fixture {
    daemon: TestDaemon,
    client: AsyncClient,
    events: UnboundedReceiver<ServerEvent>,
    project: PathBuf,
    root: String,
}

/// A daemon with one session whose directory is `work/project`.
/// The fake agent's config directories, outside the project: written in the background, they
/// would otherwise show up in the project's listing and Git status.
fn agent_env(work_dir: &Path) -> std::collections::BTreeMap<String, String> {
    let configs = work_dir.join("agent-config");
    ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "KIMI_CODE_HOME"]
        .into_iter()
        .map(|name| (name.to_owned(), configs.join(name).display().to_string()))
        .collect()
}

async fn fixture() -> Fixture {
    let daemon = TestDaemon::start().await;
    let (client, events) = daemon.connect().await;
    let project = daemon.work_dir.join("project");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    create_fake_agent(&client, &project, Some(agent_env(&daemon.work_dir)), None).await;
    let root = project.display().to_string();
    Fixture {
        daemon,
        client,
        events,
        project,
        root,
    }
}

async fn call(client: &AsyncClient, request: Request) -> Result<Value, ClientError> {
    client.request(request, WAIT).await
}

fn code(error: &ClientError) -> &str {
    error.code().unwrap_or("<no code>")
}

async fn write(
    f: &Fixture,
    path: &str,
    data: &[u8],
    base: Option<String>,
) -> Result<FileWritten, ClientError> {
    call(
        &f.client,
        Request::FsWrite {
            root: f.root.clone(),
            path: path.to_owned(),
            data: data.to_vec(),
            base_version: base,
        },
    )
    .await
    .map(|v| result_as(v).unwrap())
}

async fn read(f: &Fixture, path: &str, offset: u64, length: u32) -> Result<FileChunk, ClientError> {
    call(
        &f.client,
        Request::FsRead {
            root: f.root.clone(),
            path: path.to_owned(),
            offset,
            length,
        },
    )
    .await
    .map(|v| result_as(v).unwrap())
}

async fn list(f: &Fixture, path: &str) -> DirListing {
    result_as(
        call(
            &f.client,
            Request::FsList {
                root: f.root.clone(),
                path: path.to_owned(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join(".no-global-config"))
        .args([
            "-c",
            "user.name=Jane Doe",
            "-c",
            "user.email=jane@example.com",
        ])
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(status.status.success(), "git {args:?}: {status:?}");
}

async fn next_event(
    events: &mut UnboundedReceiver<ServerEvent>,
    mut wanted: impl FnMut(&ServerEvent) -> bool,
) -> ServerEvent {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("event arrives in time")
            .expect("connection open");
        if wanted(&event) {
            return event;
        }
    }
}

#[tokio::test]
async fn only_session_directories_are_projects() {
    let daemon = TestDaemon::start().await;
    let (client, _events) = daemon.connect().await;
    let project = daemon.work_dir.join("p");
    fs::create_dir_all(project.join("sub")).unwrap();
    let root = project.display().to_string();
    let error = call(&client, Request::FsProject { root: root.clone() })
        .await
        .unwrap_err();
    assert_eq!(code(&error), "not-project", "no session yet");

    create_fake_agent(&client, &project, Some(agent_env(&daemon.work_dir)), None).await;
    let info: ProjectInfo = result_as(
        call(&client, Request::FsProject { root: root.clone() })
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!info.read_only);
    assert!(!info.git);
    assert_eq!(
        Path::new(&info.root),
        fs::canonicalize(&project).unwrap(),
        "canonical root"
    );
    for other in [
        "/".to_owned(),
        "relative/dir".to_owned(),
        project.join("sub").display().to_string(),
        daemon.work_dir.display().to_string(),
    ] {
        let error = call(
            &client,
            Request::FsList {
                root: other.clone(),
                path: String::new(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(code(&error), "not-project", "{other}");
    }
}

#[tokio::test]
async fn writes_check_the_base_version() {
    let f = fixture().await;
    let created = write(&f, "notes.md", "第一版\n".as_bytes(), None)
        .await
        .unwrap();
    let error = write(&f, "notes.md", b"x", None).await.unwrap_err();
    assert_eq!(code(&error), "exists", "null base needs a missing file");
    let error = write(&f, "notes.md", b"x", Some("0".repeat(64)))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "changed");
    let second = write(&f, "notes.md", b"second\n", Some(created.version.clone()))
        .await
        .unwrap();
    assert_ne!(second.version, created.version);
    assert_eq!(fs::read(f.project.join("notes.md")).unwrap(), b"second\n");

    // Someone else (an agent) edits the file: the editor's base no longer matches.
    fs::write(f.project.join("notes.md"), "agent edit\n").unwrap();
    let error = write(&f, "notes.md", b"mine", Some(second.version.clone()))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "changed");
    assert_eq!(
        fs::read(f.project.join("notes.md")).unwrap(),
        b"agent edit\n"
    );

    // Deleted on disk: an old base fails, a null base recreates it.
    fs::remove_file(f.project.join("notes.md")).unwrap();
    let error = write(&f, "notes.md", b"mine", Some(second.version))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "changed");
    write(&f, "notes.md", b"mine", None).await.unwrap();

    let error = write(&f, "missing/dir/a.txt", b"x", None)
        .await
        .unwrap_err();
    assert_eq!(code(&error), "not-found");
    let error = write(&f, "big.bin", &vec![0u8; 5 * 1024 * 1024 + 1], None)
        .await
        .unwrap_err();
    assert_eq!(code(&error), "limit");
}

#[tokio::test]
async fn reads_come_in_parts_with_one_version_and_content_flags() {
    let f = fixture().await;
    let mut big = Vec::new();
    while big.len() < 2_500_000 {
        big.extend_from_slice("行内容 line\n".as_bytes());
    }
    fs::write(f.project.join("big.txt"), &big).unwrap();
    let first = read(&f, "big.txt", 0, 1024 * 1024).await.unwrap();
    let second = read(&f, "big.txt", 1024 * 1024, 1024 * 1024).await.unwrap();
    let third = read(&f, "big.txt", 2 * 1024 * 1024, 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(first.version, second.version);
    assert_eq!(first.version, third.version);
    assert_eq!(first.size, big.len() as u64);
    let joined = [first.data, second.data, third.data].concat();
    assert_eq!(joined, big);
    let stat: FileStat = result_as(
        call(
            &f.client,
            Request::FsStat {
                root: f.root.clone(),
                path: "big.txt".to_owned(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(stat.version.as_deref(), Some(first.version.as_str()));

    fs::write(f.project.join("bom.txt"), b"\xEF\xBB\xBFhi").unwrap();
    let bom = read(&f, "bom.txt", 0, 1024).await.unwrap();
    assert!(bom.bom && !bom.binary);
    fs::write(f.project.join("bin.dat"), b"PK\x03\x04\x00\x00").unwrap();
    assert!(read(&f, "bin.dat", 0, 1024).await.unwrap().binary);

    let error = read(&f, "big.txt", 0, 1024 * 1024 + 1).await.unwrap_err();
    assert_eq!(code(&error), "limit");
    let huge = fs::File::create(f.project.join("huge.log")).unwrap();
    huge.set_len(50 * 1024 * 1024 + 1).unwrap();
    let error = read(&f, "huge.log", 0, 1024).await.unwrap_err();
    assert_eq!(code(&error), "too-large");
    let stat: FileStat = result_as(
        call(
            &f.client,
            Request::FsStat {
                root: f.root.clone(),
                path: "huge.log".to_owned(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(stat.version, None);
    let error = read(&f, "nope.txt", 0, 10).await.unwrap_err();
    assert_eq!(code(&error), "not-found");
}

#[tokio::test]
async fn paths_must_stay_inside_the_root() {
    let f = fixture().await;
    for bad in [
        "../outside.txt",
        "/etc/passwd",
        "src/../../x",
        "a//b",
        "src\\main.rs",
        "",
    ] {
        let error = write(&f, bad, b"x", None).await.unwrap_err();
        assert_eq!(code(&error), "bad-path", "{bad:?}");
        let error = read(&f, bad, 0, 10).await.unwrap_err();
        assert_eq!(code(&error), "bad-path", "{bad:?}");
    }
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), f.project.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            f.project.join("link.txt"),
        )
        .unwrap();
        let listing = list(&f, "").await;
        let elsewhere = listing
            .entries
            .iter()
            .find(|e| e.name == "elsewhere")
            .unwrap();
        assert_eq!(elsewhere.kind, EntryKind::Dir);
        assert!(elsewhere.outside);
        let inner = list(&f, "elsewhere").await;
        assert!(inner.entries.iter().all(|e| e.outside));
        assert_eq!(read(&f, "link.txt", 0, 100).await.unwrap().data, b"secret");
        for target in ["link.txt", "elsewhere/secret.txt", "elsewhere/new.txt"] {
            let error = write(&f, target, b"x", None).await.unwrap_err();
            assert_eq!(code(&error), "outside-root", "{target}");
        }
        let error = call(
            &f.client,
            Request::FsDelete {
                root: f.root.clone(),
                path: "elsewhere/secret.txt".to_owned(),
                mode: DeleteMode::Permanent,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(code(&error), "outside-root");
        assert_eq!(
            fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
            "secret"
        );
        // Deleting the link removes only the link.
        call(
            &f.client,
            Request::FsDelete {
                root: f.root.clone(),
                path: "link.txt".to_owned(),
                mode: DeleteMode::Permanent,
            },
        )
        .await
        .unwrap();
        assert!(outside.path().join("secret.txt").exists());
    }
}

#[tokio::test]
async fn create_rename_and_delete_entries() {
    let f = fixture().await;
    let create = |path: &str, kind| Request::FsCreate {
        root: f.root.clone(),
        path: path.to_owned(),
        kind,
    };
    call(&f.client, create("docs", CreateKind::Dir))
        .await
        .unwrap();
    call(&f.client, create("docs/a.md", CreateKind::File))
        .await
        .unwrap();
    let error = call(&f.client, create("docs/a.md", CreateKind::File))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "exists");
    let rename = |from: &str, to: &str| Request::FsRename {
        root: f.root.clone(),
        from: from.to_owned(),
        to: to.to_owned(),
    };
    call(&f.client, rename("docs/a.md", "docs/b.md"))
        .await
        .unwrap();
    assert!(f.project.join("docs/b.md").exists());
    let error = call(&f.client, rename("docs/b.md", "src/main.rs"))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "exists", "no overwrite");
    let error = call(&f.client, rename("docs", "docs/inner"))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "bad-path");
    let error = call(&f.client, rename("none", "x")).await.unwrap_err();
    assert_eq!(code(&error), "not-found");
    call(
        &f.client,
        Request::FsDelete {
            root: f.root.clone(),
            path: "docs".to_owned(),
            mode: DeleteMode::Permanent,
        },
    )
    .await
    .unwrap();
    assert!(!f.project.join("docs").exists());
}

#[tokio::test]
async fn home_and_filesystem_roots_are_read_only() {
    let daemon = TestDaemon::start().await;
    let (client, _events) = daemon.connect().await;
    create_fake_agent(&client, Path::new("/"), None, None).await;
    let info: ProjectInfo = result_as(
        call(
            &client,
            Request::FsProject {
                root: "/".to_owned(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(info.read_only);
    let error = call(
        &client,
        Request::FsWrite {
            root: "/".to_owned(),
            path: "tarmac-should-not-exist.txt".to_owned(),
            data: b"x".to_vec(),
            base_version: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(code(&error), "read-only");
    assert!(!Path::new("/tarmac-should-not-exist.txt").exists());
    // Reading still works.
    call(
        &client,
        Request::FsList {
            root: "/".to_owned(),
            path: String::new(),
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn listing_hides_git_and_marks_ignored_entries_and_git_reports_changes() {
    let f = fixture().await;
    git(&f.project, &["init", "-q"]);
    fs::write(f.project.join(".gitignore"), "target/\n").unwrap();
    fs::write(f.project.join("src/old.rs"), "old\n").unwrap();
    fs::write(f.project.join("src/keep.rs"), "a\nb\nc\n").unwrap();
    git(&f.project, &["add", "-A"]);
    git(&f.project, &["commit", "-q", "-m", "init"]);
    fs::create_dir_all(f.project.join("target/debug")).unwrap();
    fs::write(f.project.join("src/keep.rs"), "a\nB\nc\n").unwrap();
    fs::write(f.project.join("src/new.rs"), "new 1\nnew 2\n").unwrap();
    fs::remove_file(f.project.join("src/old.rs")).unwrap();

    let listing = list(&f, "").await;
    let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
    assert!(!names.contains(&".git"), "{names:?}");
    assert!(names.contains(&".gitignore"), "dot files are listed");
    let target = listing.entries.iter().find(|e| e.name == "target").unwrap();
    assert!(target.ignored);
    assert!(
        !listing
            .entries
            .iter()
            .find(|e| e.name == "src")
            .unwrap()
            .ignored
    );

    let info: ProjectInfo = result_as(
        call(
            &f.client,
            Request::FsProject {
                root: f.root.clone(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(info.git);
    let status: GitStatusResult = result_as(
        call(
            &f.client,
            Request::GitStatus {
                root: f.root.clone(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(status.available);
    assert_eq!(status.branch.as_deref(), Some("main"));
    let mut files: Vec<(String, GitFileStatus)> = status
        .files
        .into_iter()
        .map(|f| (f.path, f.status))
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        files,
        vec![
            ("src/keep.rs".to_owned(), GitFileStatus::M),
            ("src/new.rs".to_owned(), GitFileStatus::U),
            ("src/old.rs".to_owned(), GitFileStatus::D),
        ]
    );
    let diff = |path: &str| Request::GitDiff {
        root: f.root.clone(),
        path: path.to_owned(),
    };
    let keep: GitDiffResult =
        result_as(call(&f.client, diff("src/keep.rs")).await.unwrap()).unwrap();
    assert!(keep.diff.contains("-b\n+B\n"), "{}", keep.diff);
    let new: GitDiffResult = result_as(call(&f.client, diff("src/new.rs")).await.unwrap()).unwrap();
    assert!(
        new.diff.contains("@@ -0,0 +1,2 @@\n+new 1\n+new 2\n"),
        "{}",
        new.diff
    );
    let old: GitDiffResult = result_as(call(&f.client, diff("src/old.rs")).await.unwrap()).unwrap();
    assert!(old.diff.contains("-old\n"), "{}", old.diff);

    let index: FileIndex = result_as(
        call(
            &f.client,
            Request::FsIndex {
                root: f.root.clone(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(index.paths.contains(&"src/new.rs".to_owned()));
    assert!(index.paths.contains(&".gitignore".to_owned()));
    assert!(
        index
            .paths
            .iter()
            .all(|p| !p.starts_with(".git/") && !p.starts_with("target/"))
    );
}

#[tokio::test]
async fn git_is_unavailable_outside_a_work_tree() {
    let f = fixture().await;
    let status: GitStatusResult = result_as(
        call(
            &f.client,
            Request::GitStatus {
                root: f.root.clone(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    // The temporary directory is not inside a repository.
    assert!(!status.available);
    assert!(status.files.is_empty());
}

#[tokio::test]
async fn search_streams_hits_skips_binary_and_ignored_files_and_reports_bad_patterns() {
    let mut f = fixture().await;
    git(&f.project, &["init", "-q"]);
    fs::write(f.project.join(".gitignore"), "build/\n").unwrap();
    fs::create_dir_all(f.project.join("build")).unwrap();
    fs::write(f.project.join("build/out.rs"), "read_temperature()\n").unwrap();
    fs::write(
        f.project.join("src/a.rs"),
        "fn read_temperature() {}\nREAD_TEMPERATURE\n",
    )
    .unwrap();
    fs::write(f.project.join("src/blob.bin"), b"read_temperature\x00\x01").unwrap();
    let search = |id: &str, query: &str, regex: bool, case_sensitive: bool| Request::FsSearch {
        root: f.root.clone(),
        search_id: id.to_owned(),
        query: query.to_owned(),
        regex,
        case_sensitive,
    };
    call(&f.client, search("s1", "read_temperature", false, false))
        .await
        .unwrap();
    let mut hits = Vec::new();
    let total = loop {
        match next_event(&mut f.events, |e| {
            matches!(e, ServerEvent::FsSearchHits { search_id, .. } | ServerEvent::FsSearchDone { search_id, .. } if search_id == "s1")
        })
        .await
        {
            ServerEvent::FsSearchHits { hits: batch, .. } => hits.extend(batch),
            ServerEvent::FsSearchDone { total, error, .. } => {
                assert_eq!(error, None);
                break total;
            }
            _ => unreachable!(),
        }
    };
    assert_eq!(total, 2, "{hits:?}");
    // Same answer as ripgrep with the same rules (hidden files searched, `.git` skipped).
    if let Ok(output) = Command::new("rg")
        .current_dir(&f.project)
        .args([
            "--hidden",
            "-g",
            "!.git",
            "-i",
            "--count-matches",
            "--no-filename",
        ])
        .args(["read_temperature", "."])
        .output()
    {
        let rg_total: u32 = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .sum();
        assert_eq!(rg_total, total, "rg agrees");
    }
    assert!(hits.iter().all(|h| h.path == "src/a.rs"));
    assert_eq!((hits[0].line, hits[0].col, hits[0].len), (1, 4, 16));

    call(&f.client, search("s2", "read_temperature", false, true))
        .await
        .unwrap();
    let done = next_event(
        &mut f.events,
        |e| matches!(e, ServerEvent::FsSearchDone { search_id, .. } if search_id == "s2"),
    )
    .await;
    assert!(
        matches!(done, ServerEvent::FsSearchDone { total: 1, .. }),
        "{done:?}"
    );

    call(&f.client, search("s3", "retr(y", true, false))
        .await
        .unwrap();
    let done = next_event(
        &mut f.events,
        |e| matches!(e, ServerEvent::FsSearchDone { search_id, .. } if search_id == "s3"),
    )
    .await;
    assert!(
        matches!(done, ServerEvent::FsSearchDone { error: Some(_), .. }),
        "{done:?}"
    );
}

#[tokio::test]
async fn search_results_stop_at_the_limit() {
    let mut f = fixture().await;
    fs::write(f.project.join("many.txt"), "hit\n".repeat(1500)).unwrap();
    call(
        &f.client,
        Request::FsSearch {
            root: f.root.clone(),
            search_id: "many".to_owned(),
            query: "hit".to_owned(),
            regex: false,
            case_sensitive: true,
        },
    )
    .await
    .unwrap();
    let mut received = 0usize;
    loop {
        match next_event(&mut f.events, |e| {
            matches!(
                e,
                ServerEvent::FsSearchHits { .. } | ServerEvent::FsSearchDone { .. }
            )
        })
        .await
        {
            ServerEvent::FsSearchHits { hits, .. } => {
                assert!(hits.len() <= 100);
                received += hits.len();
            }
            ServerEvent::FsSearchDone {
                total, truncated, ..
            } => {
                assert_eq!(total, 1000);
                assert!(truncated);
                break;
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(received, 1000);
}

#[tokio::test]
async fn watched_directories_report_coalesced_changes_until_unwatched() {
    let mut f = fixture().await;
    // Only this test creates inotify instances in this binary, so their count is exact even
    // while other tests open and close descriptors in parallel.
    let open_fds = || {
        fs::read_dir("/proc/self/fd").map_or(0, |dir| {
            dir.filter_map(Result::ok)
                .filter(|entry| {
                    fs::read_link(entry.path())
                        .is_ok_and(|target| target.to_string_lossy().contains("inotify"))
                })
                .count()
        })
    };
    let fds_before = open_fds();
    let watch = |paths: Vec<String>| Request::FsWatch {
        root: f.root.clone(),
        paths,
        coalesce_ms: 50,
    };
    call(&f.client, watch(vec![String::new(), "src".to_owned()]))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(f.project.join("src/added.rs"), "x").unwrap();
    fs::write(f.project.join("top.txt"), "y").unwrap();
    let mut seen = std::collections::BTreeSet::new();
    while !(seen.contains("src/added.rs") && seen.contains("top.txt")) {
        if let ServerEvent::FsChanged { root, paths, .. } = next_event(&mut f.events, |e| {
            matches!(e, ServerEvent::FsChanged { .. })
        })
        .await
        {
            assert_eq!(root, f.root, "the root as the client sent it");
            seen.extend(paths);
        }
    }
    call(&f.client, watch(Vec::new())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    while f.events.try_recv().is_ok() {}
    fs::write(f.project.join("src/after.rs"), "z").unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    while let Ok(event) = f.events.try_recv() {
        assert!(!matches!(event, ServerEvent::FsChanged { .. }), "{event:?}");
    }
    if cfg!(target_os = "linux") {
        assert_eq!(
            open_fds(),
            fds_before,
            "the watcher's descriptors are released"
        );
    }
    let error = call(&f.client, watch(vec!["x".to_owned(); 513]))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "limit");
    if cfg!(target_os = "linux") {
        call(&f.client, watch(vec![String::new()])).await.unwrap();
        fs::rename(&f.project, f.project.with_file_name("moved-project")).unwrap();
        let error = call(
            &f.client,
            Request::FsProject {
                root: f.root.clone(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(code(&error), "not-project");
        call(&f.client, watch(Vec::new())).await.unwrap();
        assert_eq!(
            open_fds(),
            fds_before,
            "a vanished project can still be unwatched"
        );
    }
    drop(f.daemon);
}

fn percentile(samples: &mut [Duration], pct: f64) -> Duration {
    samples.sort();
    let index = ((samples.len() as f64 - 1.0) * pct).round() as usize;
    samples[index]
}

fn rss_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

/// F2 checkpoint 6 baseline. Run with
/// `cargo test --release -p tarmac-core --test files_blackbox -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "benchmark; run explicitly in release mode"]
async fn bench_file_service_latency() {
    let mut f = fixture().await;
    let megabyte: Vec<u8> = "0123456789abcdef 中文 line\n"
        .as_bytes()
        .iter()
        .copied()
        .cycle()
        .take(1024 * 1024)
        .collect();
    fs::write(f.project.join("one-mb.txt"), &megabyte).unwrap();

    let started = std::time::Instant::now();
    let first = read(&f, "one-mb.txt", 0, 1024 * 1024).await.unwrap();
    let cold = started.elapsed();
    let mut reads = Vec::new();
    for _ in 0..50 {
        let started = std::time::Instant::now();
        read(&f, "one-mb.txt", 0, 1024 * 1024).await.unwrap();
        reads.push(started.elapsed());
    }
    let mut writes = Vec::new();
    let mut base = first.version;
    for _ in 0..50 {
        let started = std::time::Instant::now();
        base = write(&f, "one-mb.txt", &megabyte, Some(base))
            .await
            .unwrap()
            .version;
        writes.push(started.elapsed());
    }

    call(
        &f.client,
        Request::FsWatch {
            root: f.root.clone(),
            paths: vec![String::new()],
            coalesce_ms: 100,
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut pushes = Vec::new();
    for i in 0..20 {
        while f.events.try_recv().is_ok() {}
        let name = format!("push-{i}.txt");
        let started = std::time::Instant::now();
        fs::write(f.project.join(&name), "x").unwrap();
        loop {
            if let ServerEvent::FsChanged { paths, .. } = next_event(&mut f.events, |e| {
                matches!(e, ServerEvent::FsChanged { .. })
            })
            .await
                && paths.contains(&name)
            {
                break;
            }
        }
        pushes.push(started.elapsed());
    }

    let tree = f.project.join("tree");
    for d in 0..100 {
        let dir = tree.join(format!("d{d:03}"));
        fs::create_dir_all(&dir).unwrap();
        for n in 0..100 {
            let needle = if (d * 100 + n) % 100 == 0 {
                "needle_word"
            } else {
                "hay"
            };
            let body = format!("line one\n{needle} in file {d}-{n}\n").repeat(10);
            fs::write(dir.join(format!("f{n:03}.rs")), body).unwrap();
        }
    }
    let started = std::time::Instant::now();
    let index: FileIndex = result_as(
        call(
            &f.client,
            Request::FsIndex {
                root: f.root.clone(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let index_time = started.elapsed();
    let started = std::time::Instant::now();
    call(
        &f.client,
        Request::FsSearch {
            root: f.root.clone(),
            search_id: "bench".to_owned(),
            query: "needle_word".to_owned(),
            regex: false,
            case_sensitive: true,
        },
    )
    .await
    .unwrap();
    let total = loop {
        if let ServerEvent::FsSearchDone { total, .. } = next_event(
            &mut f.events,
            |e| matches!(e, ServerEvent::FsSearchDone { search_id, .. } if search_id == "bench"),
        )
        .await
        {
            break total;
        }
    };
    let search_time = started.elapsed();

    let rss_before = rss_kib();
    let dirs: Vec<String> = (0..100).map(|d| format!("tree/d{d:03}")).collect();
    call(
        &f.client,
        Request::FsWatch {
            root: f.root.clone(),
            paths: dirs,
            coalesce_ms: 100,
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rss_after = rss_kib();

    println!(
        "BENCH read1MB cold={cold:?} p50={:?} p95={:?} | write1MB p50={:?} p95={:?} | \
         push(coalesce 100ms) p50={:?} p95={:?} | index {} files {index_time:?} | \
         search 10000 files {} hits {search_time:?} | watch 100 dirs RSS {rss_before}->{rss_after} KiB",
        percentile(&mut reads, 0.5),
        percentile(&mut reads, 0.95),
        percentile(&mut writes, 0.5),
        percentile(&mut writes, 0.95),
        percentile(&mut pushes, 0.5),
        percentile(&mut pushes, 0.95),
        index.paths.len(),
        total,
    );
}

#[tokio::test]
async fn git_history_capability_log_show_and_root_boundary() {
    let f = fixture().await;
    let registered: DesktopRegistered = result_as(
        call(
            &f.client,
            Request::DesktopRegister {
                app_id: None,
                theme: None,
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(registered.git_history_version, Some(GIT_HISTORY_VERSION));
    assert_eq!(
        registered.terminal_theme_version,
        Some(tarmac_proto::TERMINAL_THEME_VERSION)
    );
    assert!(
        call(
            &f.client,
            Request::SetTheme {
                theme: tarmac_proto::TerminalTheme::Light
            }
        )
        .await
        .is_ok()
    );

    git(&f.project, &["init", "-b", "main", "-q"]);
    git(&f.project, &["config", "user.email", "me@example.com"]);
    git(&f.project, &["config", "user.name", "Me"]);
    fs::write(f.project.join("src/a.rs"), "fn a() {}\n").unwrap();
    git(&f.project, &["add", "."]);
    git(&f.project, &["commit", "-q", "-m", "init: base"]);

    git(&f.project, &["checkout", "-q", "-b", "feat/x"]);
    fs::write(f.project.join("src/b.rs"), "fn b() {}\n").unwrap();
    git(&f.project, &["add", "."]);
    git(&f.project, &["commit", "-q", "-m", "feat: add b"]);

    git(&f.project, &["checkout", "-q", "main"]);
    fs::write(f.project.join("src/a.rs"), "fn a() { 1 }\n").unwrap();
    git(&f.project, &["add", "."]);
    git(&f.project, &["commit", "-q", "-m", "fix: update a"]);

    let log: GitLogResult = result_as(
        call(
            &f.client,
            Request::GitLog {
                root: f.root.clone(),
                all_branches: true,
                limit: Some(10),
                after: None,
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(log.available);
    assert_eq!(log.branch.as_deref(), Some("main"));
    assert_eq!(log.commits.len(), 3);
    let feat_commit = log
        .commits
        .iter()
        .find(|c| c.subject == "feat: add b")
        .unwrap();
    assert!(!feat_commit.on_current);

    let shown: GitShowResult = result_as(
        call(
            &f.client,
            Request::GitShow {
                root: f.root.clone(),
                hash: feat_commit.hash.clone(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(shown.subject, "feat: add b");
    assert_eq!(shown.files.len(), 1);
    assert_eq!(shown.files[0].path, "src/b.rs");
    assert_eq!(shown.files[0].status, GitCommitFileStatus::A);
    assert!(shown.files[0].diff.contains("+fn b() {}"));

    // Invalid hash and outside root are rejected cleanly without disconnecting.
    let bad_hash = call(
        &f.client,
        Request::GitShow {
            root: f.root.clone(),
            hash: "--all".to_owned(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(code(&bad_hash), "bad-path");

    let outside = call(
        &f.client,
        Request::GitLog {
            root: f.daemon.work_dir.display().to_string(),
            all_branches: true,
            limit: None,
            after: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(code(&outside), "not-project");
}
