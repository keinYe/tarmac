use std::time::Instant;

use serde_json::json;
use tarmac_proto::Request;

use super::client::FileError;
use super::*;

fn local(root: &str) -> ProjectKey {
    ProjectKey::new(LOCAL_HOST, root)
}

/// Answers the first queued request matching `pick` and returns it.
fn answer(
    browser: &mut FileBrowser,
    queued: &mut Vec<Outgoing>,
    pick: impl Fn(&Request) -> bool,
    result: FileResult,
) -> Outgoing {
    queued.extend(browser.drain_outbox());
    let index = queued
        .iter()
        .position(|o| pick(&o.request))
        .unwrap_or_else(|| panic!("no matching request in {queued:?}"));
    let out = queued.remove(index);
    browser.on_result(out.ticket, result);
    out
}

fn entry(name: &str, kind: EntryKind) -> Value {
    json!({"name": name, "kind": kind, "size": 1, "mtime": 0, "ignored": false, "outside": false})
}

fn chunk(data: &[u8], size: u64, version: &str, bom: bool) -> Value {
    use base64::Engine;
    json!({
        "data": base64::engine::general_purpose::STANDARD.encode(data),
        "size": size, "mtime": 0, "version": version, "binary": false, "bom": bom,
    })
}

#[test]
fn opening_a_project_loads_facts_root_listing_git_and_a_watch() {
    let mut browser = FileBrowser::default();
    browser.open_project(local("/home/me/ws"), Some("s1".to_owned()));
    let out = browser.drain_outbox();
    let kinds: Vec<&str> = out
        .iter()
        .map(|o| match &o.request {
            Request::FsProject { .. } => "project",
            Request::FsList { path, .. } if path.is_empty() => "list-root",
            Request::GitStatus { .. } => "git",
            Request::FsWatch {
                coalesce_ms: 100,
                paths,
                ..
            } if paths == &vec![String::new()] => "watch-local",
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(kinds, vec!["project", "list-root", "git", "watch-local"]);
    assert!(out.iter().all(|o| o.host == LOCAL_HOST));
    assert_eq!(browser.showing, Some(local("/home/me/ws")));
    assert_eq!(browser.last_session[&local("/home/me/ws")], "s1");

    // Re-selecting the visible project does not reload it. Switching away releases its watch.
    let project_ticket = out
        .iter()
        .find(|o| matches!(o.request, Request::FsProject { .. }))
        .unwrap()
        .ticket;
    browser.on_result(
        project_ticket,
        Ok(json!({"root": "/home/me/ws", "readOnly": false, "trash": true, "git": false})),
    );
    let watch = out
        .iter()
        .find(|o| matches!(o.request, Request::FsWatch { .. }))
        .unwrap();
    browser.on_result(watch.ticket, Ok(Value::Null));
    browser.open_project(local("/home/me/ws"), None);
    assert!(browser.drain_outbox().is_empty());
    browser.open_project(ProjectKey::new("lab", "/srv/app"), None);
    let out = browser.drain_outbox();
    assert!(out.iter().any(|o| o.host == LOCAL_HOST
        && matches!(&o.request, Request::FsWatch { paths, .. } if paths.is_empty())));
    assert!(out.iter().any(|o| o.host == "lab"
        && matches!(&o.request, Request::FsWatch { coalesce_ms: 2000, paths, .. } if !paths.is_empty())));
}

#[test]
fn listings_sort_directories_first_and_expanding_lists_and_rewatches() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    let mut queued = Vec::new();
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsList { .. }),
        Ok(json!({"entries": [
            entry("b.rs", EntryKind::File),
            entry("Src", EntryKind::Dir),
            entry("a.md", EntryKind::File),
            entry("docs", EntryKind::Dir),
        ], "truncated": false})),
    );
    let DirState::Loaded { entries, .. } = &browser.projects[&key].dirs[""] else {
        panic!("root listed");
    };
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["docs", "Src", "a.md", "b.rs"]);

    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsWatch { .. }),
        Ok(Value::Null),
    );
    queued.clear();
    browser.drain_outbox();
    browser.toggle_dir("docs");
    let out = browser.drain_outbox();
    assert!(
        out.iter()
            .any(|o| matches!(&o.request, Request::FsList { path, .. } if path == "docs"))
    );
    let expanded_watch = out.iter().find(
        |o| matches!(&o.request, Request::FsWatch { paths, .. } if paths.contains(&"docs".to_owned()))
    ).unwrap();
    browser.on_result(expanded_watch.ticket, Ok(Value::Null));
    browser.toggle_dir("docs");
    let out = browser.drain_outbox();
    assert!(
        !out.iter()
            .any(|o| matches!(o.request, Request::FsList { .. })),
        "collapse lists nothing"
    );
    assert!(out.iter().any(
        |o| matches!(&o.request, Request::FsWatch { paths, .. } if !paths.contains(&"docs".to_owned()))
    ));
}

#[test]
fn files_open_by_stat_then_parts_and_decode_text() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    browser.drain_outbox();
    browser.open_file("src/a.rs");
    let mut queued = Vec::new();
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { .. }),
        Ok(json!({"kind": "file", "size": 9, "mtime": 0, "version": "v1"})),
    );
    let first = answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { offset: 0, .. }),
        Ok(chunk(b"\xEF\xBB\xBFab", 9, "v1", true)),
    );
    assert!(matches!(
        first.request,
        Request::FsRead {
            length: FS_READ_CHUNK_BYTES,
            ..
        }
    ));
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { offset: 5, .. }),
        Ok(chunk("中c\n".as_bytes(), 9, "v1", true)),
    );
    let tab = browser.projects[&key].active_tab().unwrap();
    assert_eq!(
        tab.content,
        TabContent::Text {
            text: "ab中c\n".to_owned(),
            version: "v1".to_owned(),
            size: 9,
            bom: true,
            lossy: false,
            crlf: false,
            mixed: false,
        }
    );
    assert_eq!(tab.mode, TabMode::Edit);
    assert!(!tab.read_only(false));

    // Opening it again only activates the tab.
    browser.open_file("src/a.rs");
    assert!(browser.drain_outbox().is_empty());
}

#[test]
fn a_file_changing_between_parts_is_read_again_and_bad_utf8_is_read_only() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    browser.drain_outbox();
    browser.open_file("notes.txt");
    let mut queued = Vec::new();
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { .. }),
        Ok(json!({"kind": "file", "size": 4, "mtime": 0, "version": "v1"})),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { offset: 0, .. }),
        Ok(chunk(b"ab", 4, "v1", false)),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { offset: 2, .. }),
        Ok(chunk(b"cd", 4, "v2", false)),
    );
    // Restarted from offset 0 with the new version.
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { offset: 0, .. }),
        Ok(chunk(b"\xff\xfe", 2, "v2", false)),
    );
    let tab = browser.projects[&key].active_tab().unwrap();
    let TabContent::Text { lossy, version, .. } = &tab.content else {
        panic!("text expected: {:?}", tab.content);
    };
    assert!(*lossy);
    assert_eq!(version, "v2");
    assert!(tab.read_only(false));
}

#[test]
fn binary_too_large_missing_and_markdown_tabs() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    browser.drain_outbox();
    let mut queued = Vec::new();
    browser.open_file("big.log");
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { path, .. } if path == "big.log"),
        Ok(json!({"kind": "file", "size": 60_000_000u64, "mtime": 0})),
    );
    browser.open_file("gone.txt");
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { path, .. } if path == "gone.txt"),
        Err(FileError::new("not-found", "x")),
    );
    browser.open_file("README.md");
    let tabs = &browser.projects[&key].tabs;
    assert!(matches!(
        tabs[0].content,
        TabContent::TooLarge { size: 60_000_000 }
    ));
    assert_eq!(tabs[1].content, TabContent::Missing);
    assert_eq!(tabs[2].mode, TabMode::Preview);
}

#[test]
fn closing_tabs_keeps_a_sensible_active_tab() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    for path in ["a", "b", "c"] {
        browser.open_file(path);
    }
    browser.activate_tab(1);
    browser.close_tab(1);
    assert_eq!(
        browser.projects[&key].active,
        Some(1),
        "the next tab takes over"
    );
    assert_eq!(browser.projects[&key].active_tab().unwrap().path, "c");
    browser.close_tab(1);
    assert_eq!(browser.projects[&key].active, Some(0));
    browser.close_tab(0);
    assert_eq!(browser.projects[&key].active, None);
}

#[test]
fn change_events_refresh_listings_open_files_and_git() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    browser.toggle_dir("src");
    browser.open_file("src/a.rs");
    browser.drain_outbox();
    browser.on_changed(
        LOCAL_HOST,
        "/p",
        &["src/a.rs".to_owned(), "hidden/x".to_owned()],
        false,
    );
    let out = browser.drain_outbox();
    assert!(
        out.iter()
            .any(|o| matches!(&o.request, Request::FsList { path, .. } if path == "src"))
    );
    assert!(
        !out.iter()
            .any(|o| matches!(&o.request, Request::FsList { path, .. } if path == "hidden"))
    );
    assert!(
        out.iter()
            .any(|o| matches!(&o.request, Request::FsStat { path, .. } if path == "src/a.rs"))
    );
    assert!(
        out.iter()
            .any(|o| matches!(o.request, Request::GitStatus { .. }))
    );
    browser.on_changed("other-host", "/p", &["x".to_owned()], true);
    assert!(
        browser.drain_outbox().is_empty(),
        "other projects are ignored"
    );
}

#[test]
fn late_and_orphaned_requests_fail_without_panics() {
    let mut browser = FileBrowser::default();
    let key = ProjectKey::new("lab", "/p");
    browser.open_project(key.clone(), None);
    browser.drain_outbox();
    browser.host_disconnected("lab");
    let project = &browser.projects[&key];
    assert_eq!(project.error.as_deref(), Some("与 daemon 的连接已断开"));
    assert!(matches!(project.dirs[""], DirState::Failed(_)));
    browser.on_result(9999, Ok(Value::Null));
    browser.host_connected("lab");
    answer(
        &mut browser,
        &mut Vec::new(),
        |r| matches!(r, Request::FsWatch { .. }),
        Ok(Value::Null),
    );
    assert!(
        !browser.drain_outbox().is_empty(),
        "a reconnect reloads the project"
    );
    browser.expire(Instant::now() + REQUEST_DEADLINE);
    assert_eq!(browser.projects[&key].error.as_deref(), Some("请求超时"));
    browser.close_project(&key);
    assert!(browser.showing.is_none());
    let out = browser.drain_outbox();
    assert!(matches!(&out[0].request, Request::FsWatch { paths, .. } if paths.is_empty()));
}

#[test]
fn saved_state_round_trips_and_ignores_bad_entries() {
    let mut browser = FileBrowser::default();
    let key = local("/home/me/ws");
    browser.open_project(key.clone(), Some("s9".to_owned()));
    browser.toggle_dir("src");
    browser.open_file("README.md");
    browser.open_file("src/a.rs");
    browser.projects.get_mut(&key).unwrap().side_view = SideView::Changes;
    let mut extra = Map::new();
    browser.save_into(&mut extra);
    assert!(!browser.dirty);
    let restored = FileBrowser::from_json(&extra["fileBrowser"]);
    let project = &restored.projects[&key];
    let paths: Vec<&str> = project.tabs.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(paths, vec!["README.md", "src/a.rs"]);
    assert_eq!(project.tabs[0].mode, TabMode::Preview);
    assert_eq!(project.active, Some(1));
    assert!(project.expanded.contains("src"));
    assert_eq!(project.side_view, SideView::Changes);
    assert_eq!(
        restored.showing, None,
        "no file window is open after a restart"
    );
    assert!(
        !extra["fileBrowser"]
            .as_object()
            .unwrap()
            .contains_key("showing")
    );
    assert_eq!(restored.last_session[&key], "s9");

    let odd = json!({"projects": [{"host": 1}, {"root": "/x"}, {"host": "local", "root": "/y", "active": 7, "tabs": [{"mode": "edit"}]}], "showing": {"host": "local", "root": "/zzz"}});
    let restored = FileBrowser::from_json(&odd);
    assert_eq!(restored.projects.len(), 1);
    assert_eq!(restored.projects[&local("/y")].active, None);
    assert_eq!(restored.showing, None);
}

#[test]
fn tree_rows_follow_expansion_git_and_loading_state() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    let mut queued = Vec::new();
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsList { path, .. } if path.is_empty()),
        Ok(
            json!({"entries": [entry("src", EntryKind::Dir), entry("README.md", EntryKind::File)], "truncated": false}),
        ),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::GitStatus { .. }),
        Ok(
            json!({"available": true, "branch": "main", "files": [{"path": "src/a.rs", "status": "M"}], "truncated": false}),
        ),
    );
    browser.toggle_dir("src");
    let rows = tree_rows(&browser.projects[&key]);
    assert!(
        matches!(&rows[0], TreeRow::Entry { name, expanded: true, has_changes: true, .. } if name == "src")
    );
    assert!(matches!(&rows[1], TreeRow::Note { depth: 1, text } if text == "正在加载…"));
    assert!(matches!(&rows[2], TreeRow::Entry { name, depth: 0, .. } if name == "README.md"));
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsList { path, .. } if path == "src"),
        Ok(json!({"entries": [entry("a.rs", EntryKind::File)], "truncated": true})),
    );
    let rows = tree_rows(&browser.projects[&key]);
    assert!(
        matches!(&rows[1], TreeRow::Entry { path, git: Some(GitFileStatus::M), depth: 1, .. } if path == "src/a.rs")
    );
    assert!(matches!(&rows[2], TreeRow::Note { text, .. } if text == "只显示前 10000 项"));
    assert_eq!(browser.projects[&key].branch.as_deref(), Some("main"));
}

#[test]
fn sidebar_counts_read_closed_projects_and_reuse_the_status_of_open_ones() {
    let mut browser = FileBrowser::default();
    let (closed, open) = (local("/closed"), local("/open"));
    let remote = ProjectKey::new("h1", "/srv");
    let live = BTreeSet::from([closed.clone(), open.clone(), remote.clone()]);
    browser.host_disconnected("h1");
    browser.open_window(open.clone(), None);
    let mut queued = browser.drain_outbox();
    let status = |files: &[&str], branch: Option<&str>| {
        let files: Vec<Value> = files
            .iter()
            .map(|path| json!({"path": path, "status": "M"}))
            .collect();
        Ok(json!({"available": true, "branch": branch, "files": files, "truncated": false}))
    };

    browser.tick_changes(live.clone(), Instant::now(), true);
    queued.extend(browser.drain_outbox());
    let asked: Vec<&str> = queued
        .iter()
        .filter_map(|out| match &out.request {
            Request::GitStatus { root } => Some(root.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(asked, ["/open", "/closed"], "one each, none offline");
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::GitStatus { root } if root == "/open"),
        status(&["a", "b"], Some("main")),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::GitStatus { root } if root == "/closed"),
        status(&["a"], None),
    );
    assert_eq!(browser.changes.count(&open).unwrap().files, 2);
    assert_eq!(browser.changes.count(&closed).unwrap().files, 1);
    assert_eq!(
        std::mem::take(&mut browser.branches),
        [(open, Some("main".to_owned())), (closed.clone(), None)]
    );
    assert!(browser.notices.is_empty());

    // The reconnected host is read; losing it again drops the request and shows no message.
    browser.host_connected("h1");
    browser.tick_changes(live, Instant::now(), true);
    let out = browser.drain_outbox();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].host, "h1");
    browser.host_disconnected("h1");
    assert_eq!(browser.changes.count(&remote), None);
    assert!(browser.notices.is_empty() && browser.branches.is_empty());
}

#[test]
fn git_status_of_the_showing_project_refreshes_periodically_one_at_a_time() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    let mut queued = browser.drain_outbox();
    let start = Instant::now();
    browser.tick(start + GIT_REFRESH_LOCAL);
    assert!(
        browser.drain_outbox().is_empty(),
        "the first status is still pending"
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::GitStatus { .. }),
        Ok(json!({"available": true, "files": [], "truncated": false})),
    );
    browser.tick(Instant::now());
    assert!(browser.drain_outbox().is_empty(), "not due yet");
    browser.tick(Instant::now() + GIT_REFRESH_LOCAL);
    let out = browser.drain_outbox();
    assert_eq!(out.len(), 1);
    assert!(matches!(out[0].request, Request::GitStatus { .. }));
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsWatch { .. }),
        Ok(Value::Null),
    );
    browser.hide();
    assert!(matches!(
        browser.drain_outbox().as_slice(),
        [Outgoing { request: Request::FsWatch { paths, .. }, .. }] if paths.is_empty()
    ));
    browser.tick(Instant::now() + GIT_REFRESH_LOCAL * 3);
    assert!(
        browser.drain_outbox().is_empty(),
        "hidden browsers do not poll"
    );
}

/// Opens `path` in a fresh project and loads `text` as version `v1`.
fn open_text(path: &str, text: &str) -> (FileBrowser, ProjectKey, Vec<Outgoing>) {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    answer(
        &mut browser,
        &mut Vec::new(),
        |r| matches!(r, Request::FsWatch { .. }),
        Ok(Value::Null),
    );
    browser.drain_outbox();
    browser.open_file(path);
    let mut queued = Vec::new();
    let size = text.len() as u64;
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { .. }),
        Ok(json!({"kind": "file", "size": size, "mtime": 0, "version": "v1"})),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { .. }),
        Ok(chunk(text.as_bytes(), size, "v1", false)),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsWatch { .. }),
        Ok(Value::Null),
    );
    queued.clear();
    browser.editor_synced(&key, path, "v1");
    (browser, key, queued)
}

#[test]
fn returning_to_terminal_pauses_io_and_resumes_after_the_watch_is_restored() {
    let (mut browser, key, mut queued) = open_text("draft.txt", "disk\n");
    browser.mark_dirty(&key, "draft.txt");

    browser.toggle_dir("src");
    browser.open_file("waiting.rs");
    browser.start_search("main", false, false);
    let out = browser.drain_outbox();
    let watch = out
        .iter()
        .find(|out| matches!(out.request, Request::FsWatch { .. }))
        .unwrap();
    let stat = out
        .iter()
        .find(|out| matches!(&out.request, Request::FsStat { path, .. } if path == "waiting.rs"))
        .unwrap();
    let search = out
        .iter()
        .find(|out| matches!(out.request, Request::FsSearch { .. }))
        .unwrap();

    browser.hide();
    browser.on_changed(LOCAL_HOST, "/p", &["draft.txt".to_owned()], true);
    browser.on_result(
        stat.ticket,
        Ok(json!({"kind": "file", "size": 5, "mtime": 0, "version": "v2"})),
    );
    assert!(browser.drain_outbox().is_empty());
    assert!(flags(&browser, &key, "draft.txt").dirty);
    assert_eq!(browser.projects[&key].tabs.len(), 2);

    browser.on_result(search.ticket, Ok(Value::Null));
    assert!(matches!(
        browser.drain_outbox().as_slice(),
        [Outgoing {
            request: Request::FsSearchCancel { .. },
            ..
        }]
    ));
    browser.on_result(watch.ticket, Ok(Value::Null));
    let canceled = browser.drain_outbox();
    assert!(matches!(
        canceled.as_slice(),
        [Outgoing { request: Request::FsWatch { paths, .. }, .. }] if paths.is_empty()
    ));

    browser.open_project(key.clone(), None);
    assert!(browser.drain_outbox().is_empty());
    browser.on_result(canceled[0].ticket, Ok(Value::Null));
    let restored = browser.drain_outbox();
    assert!(matches!(
        restored.as_slice(),
        [Outgoing { request: Request::FsWatch { paths, .. }, .. }]
            if paths.iter().any(|path| path == "draft.txt") && paths.iter().any(|path| path == "src")
    ));
    browser.on_result(restored[0].ticket, Ok(Value::Null));
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { path, .. } if path == "draft.txt"),
        Ok(json!({"kind": "file", "size": 5, "mtime": 1, "version": "v2"})),
    );
    let flags = flags(&browser, &key, "draft.txt");
    assert!(flags.dirty && flags.conflict);
    assert_eq!(
        browser.tab(&key, "draft.txt").unwrap().content.version(),
        Some("v1")
    );
    assert!(
        queued
            .iter()
            .any(|out| matches!(&out.request, Request::FsList { path, .. } if path == "src"))
    );
    assert!(browser.drain_outbox().is_empty(), "the draft is not reread");
}

#[test]
fn hidden_projects_are_not_reloaded_when_their_host_reconnects() {
    let mut browser = FileBrowser::default();
    let key = ProjectKey::new("lab", "/p");
    browser.open_project(key.clone(), None);
    browser.drain_outbox();
    browser.hide();
    browser.host_disconnected("lab");
    browser.host_connected("lab");
    assert!(browser.drain_outbox().is_empty());
    assert!(browser.is_open(&key));
}

fn flags(browser: &FileBrowser, key: &ProjectKey, path: &str) -> TabFlags {
    browser.tab(key, path).unwrap().flags.clone()
}

fn is_write(r: &Request) -> bool {
    matches!(r, Request::FsWrite { .. })
}

#[test]
fn saving_sends_the_base_version_and_the_files_line_endings() {
    let (mut browser, key, mut queued) = open_text("a.txt", "one\r\ntwo\r\n");
    browser.mark_dirty(&key, "a.txt");
    assert_eq!(browser.unsaved(), vec![(key.clone(), "a.txt".to_owned())]);
    browser.save(&key, "a.txt", "one\r\ntwo\r\nthree\n".to_owned());
    let out = answer(
        &mut browser,
        &mut queued,
        is_write,
        Ok(json!({"version": "v2", "mtime": 1})),
    );
    let Request::FsWrite {
        data, base_version, ..
    } = out.request
    else {
        unreachable!()
    };
    assert_eq!(data, b"one\r\ntwo\r\nthree\r\n");
    assert_eq!(base_version.as_deref(), Some("v1"));
    let saved = flags(&browser, &key, "a.txt");
    assert!(!saved.dirty && !saved.conflict && saved.error.is_none());
    assert_eq!(saved.editor_version, "v2");
    assert_eq!(
        browser.tab(&key, "a.txt").unwrap().content.version(),
        Some("v2")
    );
    assert!(browser.unsaved().is_empty());
}

#[test]
fn a_changed_file_on_save_is_a_conflict_and_save_anyway_writes_over_the_disk_version() {
    let (mut browser, key, mut queued) = open_text("a.txt", "a\n");
    browser.mark_dirty(&key, "a.txt");
    browser.save(&key, "a.txt", "mine\n".to_owned());
    answer(
        &mut browser,
        &mut queued,
        is_write,
        Err(FileError::new("changed", "changed")),
    );
    let after = flags(&browser, &key, "a.txt");
    assert!(after.conflict && after.dirty && after.error.is_some());

    browser.save_overwriting(&key, "a.txt", "mine\n".to_owned());
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { .. }),
        Ok(json!({"kind": "file", "size": 6, "mtime": 0, "version": "disk"})),
    );
    let out = answer(
        &mut browser,
        &mut queued,
        is_write,
        Ok(json!({"version": "v3", "mtime": 2})),
    );
    assert!(
        matches!(out.request, Request::FsWrite { base_version: Some(ref v), .. } if v == "disk")
    );
    let saved = flags(&browser, &key, "a.txt");
    assert!(!saved.conflict && !saved.dirty && !saved.overwrite);
}

#[test]
fn external_changes_reload_clean_tabs_and_flag_dirty_ones() {
    // Clean: read again and marked "reloaded".
    let (mut browser, key, mut queued) = open_text("a.txt", "a\n");
    browser.on_changed(LOCAL_HOST, "/p", &["a.txt".to_owned()], false);
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { .. }),
        Ok(json!({"kind": "file", "size": 2, "mtime": 1, "version": "v2"})),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { .. }),
        Ok(chunk(b"b\n", 2, "v2", false)),
    );
    assert!(flags(&browser, &key, "a.txt").reloaded);
    assert_eq!(
        browser.tab(&key, "a.txt").unwrap().content.version(),
        Some("v2")
    );

    // Dirty: never replaced, a conflict instead; "keep mine" makes the next save overwrite.
    browser.mark_dirty(&key, "a.txt");
    browser.on_changed(LOCAL_HOST, "/p", &["a.txt".to_owned()], false);
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { .. }),
        Ok(json!({"kind": "file", "size": 2, "mtime": 2, "version": "v3"})),
    );
    queued.extend(browser.drain_outbox());
    assert!(
        !queued
            .iter()
            .any(|o| matches!(o.request, Request::FsRead { .. }))
    );
    assert!(flags(&browser, &key, "a.txt").conflict);
    browser.keep_mine(&key, "a.txt");
    let kept = flags(&browser, &key, "a.txt");
    assert!(!kept.conflict && kept.overwrite && kept.dirty);

    // "Reload" drops the edits and reads the disk again.
    browser.reload(&key, "a.txt");
    assert!(
        browser
            .drain_outbox()
            .iter()
            .any(|o| matches!(o.request, Request::FsRead { offset: 0, .. }))
    );
    assert_eq!(flags(&browser, &key, "a.txt"), TabFlags::default());
}

#[test]
fn a_deleted_file_keeps_its_text_and_saving_creates_it_again() {
    let (mut browser, key, mut queued) = open_text("a.txt", "keep\n");
    browser.on_changed(LOCAL_HOST, "/p", &["a.txt".to_owned()], false);
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { .. }),
        Err(FileError::new("not-found", "gone")),
    );
    let tab = browser.tab(&key, "a.txt").unwrap();
    assert!(tab.flags.deleted);
    assert!(matches!(&tab.content, TabContent::Text { text, .. } if text == "keep\n"));
    browser.save(&key, "a.txt", "keep\n".to_owned());
    let out = answer(
        &mut browser,
        &mut queued,
        is_write,
        Ok(json!({"version": "v9", "mtime": 3})),
    );
    assert!(matches!(
        out.request,
        Request::FsWrite {
            base_version: None,
            ..
        }
    ));
    assert!(!flags(&browser, &key, "a.txt").deleted);
}

#[test]
fn read_only_tabs_refuse_to_save() {
    let (mut browser, key, _) = open_text("a.txt", "x");
    if let Some(TabContent::Text { lossy, .. }) = browser
        .projects
        .get_mut(&key)
        .and_then(|p| p.tabs.first_mut())
        .map(|t| &mut t.content)
    {
        *lossy = true;
    }
    browser.save(&key, "a.txt", "y".to_owned());
    assert!(browser.drain_outbox().is_empty());
    assert!(flags(&browser, &key, "a.txt").error.is_some());
}

#[test]
fn closing_after_a_save_waits_for_success_and_keeps_the_tab_on_failure() {
    let (mut browser, key, mut queued) = open_text("a.txt", "a");
    browser.mark_dirty(&key, "a.txt");
    browser.save_and_close(&key, "a.txt", "b".to_owned());
    assert!(
        browser.tab(&key, "a.txt").is_some(),
        "still open while saving"
    );
    answer(
        &mut browser,
        &mut queued,
        is_write,
        Err(FileError::new("io", "disk full")),
    );
    assert!(
        browser.tab(&key, "a.txt").is_some(),
        "a failed save keeps the tab"
    );
    assert!(flags(&browser, &key, "a.txt").dirty);

    browser.save_and_close(&key, "a.txt", "b".to_owned());
    answer(
        &mut browser,
        &mut queued,
        is_write,
        Ok(json!({"version": "v2", "mtime": 1})),
    );
    assert!(browser.tab(&key, "a.txt").is_none());
}

#[test]
fn closing_a_project_after_saves_waits_for_all_of_them() {
    let (mut browser, key, mut queued) = open_text("a.txt", "a");
    browser.mark_dirty(&key, "a.txt");
    browser.save(&key, "a.txt", "b".to_owned());
    browser.close_project_after_saves(&key);
    assert!(browser.is_open(&key));
    assert!(browser.saving());
    answer(
        &mut browser,
        &mut queued,
        is_write,
        Ok(json!({"version": "v2", "mtime": 1})),
    );
    assert!(!browser.is_open(&key));
    assert!(!browser.saving());
}

#[test]
fn image_tabs_read_all_parts_and_markdown_assets_load_once() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    browser.drain_outbox();
    browser.open_file("logo.png");
    let mut queued = Vec::new();
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { .. }),
        Ok(json!({"kind": "file", "size": 4, "mtime": 0, "version": "i1"})),
    );
    let mut binary = chunk(b"\x89PNG", 4, "i1", false);
    binary["binary"] = json!(true);
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { .. }),
        Ok(binary),
    );
    let tab = browser.tab(&key, "logo.png").unwrap();
    assert!(matches!(&tab.content, TabContent::Image { image, .. } if image.bytes == b"\x89PNG"));

    browser.want_assets(&key, ["docs/a.png".to_owned(), "notes.txt".to_owned()]);
    browser.want_assets(&key, ["docs/a.png".to_owned()]);
    let reads: Vec<Outgoing> = browser.drain_outbox();
    assert_eq!(reads.len(), 1, "one read per image, none for other files");
    queued.extend(reads);
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { .. }),
        Ok(chunk(b"img", 3, "a1", false)),
    );
    assert!(matches!(
        browser.assets.get(&(key.clone(), "docs/a.png".to_owned())),
        Some(Asset::Ready(_))
    ));
    assert!(matches!(
        browser.assets.get(&(key, "notes.txt".to_owned())),
        Some(Asset::Failed(_))
    ));
}

#[test]
fn network_images_load_only_for_the_document_that_allowed_them() {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    let url = "https://e.com/a.png";
    assert!(!browser.net_allowed(&key, "a.md", url));
    assert!(
        browser.allow_net_image(&key, "a.md", url),
        "first allow fetches"
    );
    assert!(
        !browser.allow_net_image(&key, "b.md", url),
        "already fetching"
    );
    assert!(browser.net_allowed(&key, "b.md", url));
    assert!(!browser.net_allowed(&key, "c.md", url));
    browser.net_image_done(url, Ok(b"GIF89a\x01\x00\x01\x00".to_vec()));
    assert!(matches!(browser.net_images.get(url), Some(Asset::Ready(_))));
    browser.net_image_done("https://e.com/b", Ok(b"<html>".to_vec()));
    assert!(matches!(
        browser.net_images.get("https://e.com/b"),
        Some(Asset::Failed(_))
    ));
}

#[test]
fn restored_tabs_of_deleted_files_are_dropped_but_open_ones_are_kept() {
    let saved = json!({"projects": [{"host": "local", "root": "/p", "active": 1,
        "tabs": [{"path": "gone.md", "mode": "preview"}, {"path": "kept.rs", "mode": "edit"}]}],
        "showing": {"host": "local", "root": "/p"}});
    let mut browser = FileBrowser::from_json(&saved);
    let key = local("/p");
    // Older files still carry `showing`; without an open window nothing is watched or polled.
    browser.host_connected(LOCAL_HOST);
    browser.tick(Instant::now() + GIT_REFRESH_LOCAL);
    assert!(browser.drain_outbox().is_empty());
    browser.open_window(key.clone(), None);
    let mut queued = Vec::new();
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsWatch { .. }),
        Ok(Value::Null),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { path, .. } if path == "gone.md"),
        Err(FileError::new("not-found", "gone")),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { path, .. } if path == "kept.rs"),
        Ok(json!({"kind": "file", "size": 1, "mtime": 0, "version": "k1"})),
    );
    let project = &browser.projects[&key];
    let paths: Vec<&str> = project.tabs.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(paths, ["kept.rs"]);
    assert_eq!(project.active, Some(0));
    assert!(!project.tabs[0].flags.restored);

    // A tab opened in this run whose file disappears stays, marked missing.
    browser.open_file("new.rs");
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { path, .. } if path == "new.rs"),
        Err(FileError::new("not-found", "gone")),
    );
    assert!(matches!(
        browser.tab(&key, "new.rs").map(|t| &t.content),
        Some(TabContent::Missing)
    ));
}

#[test]
fn a_conflict_diff_reads_the_disk_version_and_resolving_drops_it() {
    let (mut browser, key, mut queued) = open_text("a.txt", "a\n");
    browser.load_disk_copy(&key, "a.txt");
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { .. }),
        Ok(chunk(b"disk\n", 5, "v2", false)),
    );
    let id = (key.clone(), "a.txt".to_owned());
    assert_eq!(
        browser.disk_copies.get(&id),
        Some(&DiskCopy::Ready("disk\n".to_owned()))
    );
    browser.keep_mine(&key, "a.txt");
    assert!(!browser.disk_copies.contains_key(&id));
}

#[test]
fn undoing_every_edit_makes_the_tab_clean_again() {
    let (mut browser, key, _) = open_text("a.txt", "abc\n");
    browser.edited(&key, "a.txt", "abcd\n");
    assert!(flags(&browser, &key, "a.txt").dirty);
    browser.edited(&key, "a.txt", "abc\n");
    assert!(!flags(&browser, &key, "a.txt").dirty);
    browser.with_tab(&key, "a.txt", |tab| tab.flags.deleted = true);
    browser.edited(&key, "a.txt", "abc\n");
    assert!(
        flags(&browser, &key, "a.txt").dirty,
        "a deleted file still needs saving"
    );
}

fn shown_project() -> (FileBrowser, ProjectKey, Vec<Outgoing>) {
    let mut browser = FileBrowser::default();
    let key = local("/p");
    browser.open_project(key.clone(), None);
    browser.drain_outbox();
    (browser, key, Vec::new())
}

#[test]
fn the_file_index_is_read_once_and_again_after_changes() {
    let (mut browser, key, mut queued) = shown_project();
    browser.want_index();
    browser.want_index();
    let out = browser.drain_outbox();
    assert_eq!(
        out.iter()
            .filter(|o| matches!(o.request, Request::FsIndex { .. }))
            .count(),
        1,
        "one read while loading"
    );
    queued.extend(out);
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsIndex { .. }),
        Ok(json!({"paths": ["a.rs", "src/b.rs"], "truncated": false})),
    );
    browser.want_index();
    assert!(browser.drain_outbox().is_empty(), "fresh");
    browser.on_changed(LOCAL_HOST, "/p", &["c.rs".to_owned()], false);
    browser.drain_outbox();
    assert!(matches!(
        browser.index.get(&key),
        Some(IndexState::Ready { stale: true, .. })
    ));
    browser.want_index();
    assert!(
        browser
            .drain_outbox()
            .iter()
            .any(|o| matches!(o.request, Request::FsIndex { .. }))
    );
    assert!(
        matches!(browser.index.get(&key), Some(IndexState::Ready { .. })),
        "the old list stays usable while the new one loads"
    );
}

#[test]
fn diffs_open_in_diff_mode_and_refresh_when_the_file_or_git_changes() {
    let (mut browser, key, mut queued) = shown_project();
    browser.open_diff("src/a.rs");
    let tab = browser.projects[&key].active_tab().unwrap();
    assert_eq!(tab.mode, TabMode::Diff);
    assert_eq!(browser.recent[&key], ["src/a.rs"]);
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::GitDiff { path, .. } if path == "src/a.rs"),
        Ok(json!({"diff": "@@ -1 +1 @@\n-a\n+b\n", "binary": false, "truncated": false})),
    );
    let Some(DiffState::Ready { diff, .. }) =
        browser.diffs.get(&(key.clone(), "src/a.rs".to_owned()))
    else {
        panic!("diff not ready");
    };
    assert_eq!((diff.added, diff.removed), (1, 1));
    queued.clear();
    browser.drain_outbox();
    browser.on_changed(LOCAL_HOST, "/p", &["src/a.rs".to_owned()], false);
    assert!(
        browser
            .drain_outbox()
            .iter()
            .any(|o| matches!(o.request, Request::GitDiff { .. }))
    );
    browser.on_changed(LOCAL_HOST, "/p", &[], true);
    assert!(
        browser
            .drain_outbox()
            .iter()
            .any(|o| matches!(o.request, Request::GitDiff { .. }))
    );
    browser.on_changed(LOCAL_HOST, "/p", &["other.rs".to_owned()], false);
    assert!(
        !browser
            .drain_outbox()
            .iter()
            .any(|o| matches!(o.request, Request::GitDiff { .. }))
    );
}

#[test]
fn searches_collect_batches_and_ignore_replaced_ones() {
    let (mut browser, key, _) = shown_project();
    let hit = |path: &str| tarmac_proto::SearchHit {
        path: path.to_owned(),
        line: 3,
        col: 5,
        len: 4,
        text: "let read = 1;".to_owned(),
    };
    browser.start_search("read", false, true);
    let out = browser.drain_outbox();
    let Request::FsSearch {
        search_id: first,
        query,
        case_sensitive,
        ..
    } = &out[0].request
    else {
        panic!("expected a search");
    };
    assert_eq!((query.as_str(), *case_sensitive), ("read", true));
    let first = first.clone();
    browser.on_result(out[0].ticket, Ok(Value::Null));
    browser.on_search_hits(LOCAL_HOST, &first, vec![hit("a.rs")]);
    browser.on_search_hits("lab", &first, vec![hit("wrong-host.rs")]);

    // A new query cancels the first; late hits of the first are dropped.
    browser.start_search("write", true, false);
    let out = browser.drain_outbox();
    assert!(
        matches!(&out[0].request, Request::FsSearchCancel { search_id } if *search_id == first)
    );
    let Request::FsSearch {
        search_id: second, ..
    } = &out[1].request
    else {
        panic!("expected the second search");
    };
    let second = second.clone();
    browser.on_search_hits(LOCAL_HOST, &first, vec![hit("late.rs")]);
    browser.on_search_hits(LOCAL_HOST, &second, vec![hit("b.rs"), hit("c.rs")]);
    browser.on_search_done(LOCAL_HOST, &second, 2, false, None);
    let search = &browser.searches[&key];
    let paths: Vec<&str> = search.hits.iter().map(|h| h.path.as_str()).collect();
    assert_eq!(paths, ["b.rs", "c.rs"]);
    assert!(search.done && search.regex && !search.case_sensitive);

    // Leaving the search view stops a running search; an empty query sends nothing.
    browser.set_side_view(SideView::Search);
    browser.start_search("x", false, false);
    answer(
        &mut browser,
        &mut Vec::new(),
        |r| matches!(r, Request::FsSearch { .. }),
        Ok(Value::Null),
    );
    browser.set_side_view(SideView::Files);
    assert!(
        browser
            .drain_outbox()
            .iter()
            .any(|o| matches!(o.request, Request::FsSearchCancel { .. }))
    );
    browser.start_search("", false, false);
    assert!(browser.drain_outbox().is_empty());
    assert!(browser.searches[&key].hits.is_empty());
}

#[test]
fn an_invalid_pattern_ends_the_search_with_its_error() {
    let (mut browser, key, mut queued) = shown_project();
    browser.start_search("(", true, false);
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsSearch { .. }),
        Ok(Value::Null),
    );
    let id = browser.searches[&key].id.clone();
    browser.on_search_done(
        LOCAL_HOST,
        &id,
        0,
        false,
        Some("regex parse error".to_owned()),
    );
    let search = &browser.searches[&key];
    assert!(search.done);
    assert_eq!(search.error.as_deref(), Some("regex parse error"));
}

#[test]
fn opening_a_hit_shows_the_editor_and_targets_the_match() {
    let (mut browser, key, _) = shown_project();
    browser.open_hit("docs/a.md", 12, 4, 3);
    let tab = browser.projects[&key].active_tab().unwrap();
    assert_eq!(
        tab.mode,
        TabMode::Edit,
        "Markdown opens in the editor to show the match"
    );
    assert_eq!(
        browser.cursor_target,
        Some(CursorTarget {
            key: key.clone(),
            path: "docs/a.md".to_owned(),
            line: 12,
            column: 4,
            len: 3
        })
    );
    browser.open_file("b.rs");
    browser.open_file("docs/a.md");
    assert_eq!(browser.recent[&key], ["docs/a.md", "b.rs"]);
}

#[test]
fn creating_refreshes_the_parent_and_opens_new_files() {
    let (mut browser, key, mut queued) = shown_project();
    browser.create("src/new.rs", CreateKind::File);
    let out = answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsCreate { .. }),
        Ok(Value::Null),
    );
    assert!(
        matches!(out.request, Request::FsCreate { ref path, kind: CreateKind::File, .. } if path == "src/new.rs")
    );
    let after = browser.drain_outbox();
    assert!(
        after
            .iter()
            .any(|o| matches!(&o.request, Request::FsList { path, .. } if path == "src"))
    );
    assert_eq!(
        browser.projects[&key].active_tab().unwrap().path,
        "src/new.rs"
    );

    browser.create("src", CreateKind::Dir);
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsCreate { .. }),
        Err(FileError::new("exists", "exists")),
    );
    assert_eq!(browser.notices.len(), 1);
    assert!(browser.notices[0].contains("已存在同名"));
}

#[test]
fn renaming_moves_tabs_expanded_dirs_and_recent_files() {
    let (mut browser, key, mut queued) = open_text("src/a.rs", "a");
    browser.toggle_dir("src");
    browser.toggle_dir("src/inner");
    browser.drain_outbox();
    browser.mark_dirty(&key, "src/a.rs");
    browser.rename("src", "lib");
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRename { .. }),
        Ok(Value::Null),
    );
    let project = &browser.projects[&key];
    assert_eq!(project.tabs[0].path, "lib/a.rs");
    assert!(
        project.tabs[0].flags.dirty,
        "unsaved edits stay with the tab"
    );
    assert!(project.expanded.contains("lib") && project.expanded.contains("lib/inner"));
    assert!(!project.expanded.contains("src"));
    assert_eq!(browser.recent[&key], ["lib/a.rs"]);
    assert_eq!(
        browser.renames,
        [(key.clone(), "src".to_owned(), "lib".to_owned())]
    );
}

#[test]
fn deleting_marks_open_files_deleted_and_keeps_their_text() {
    let (mut browser, key, mut queued) = open_text("src/a.rs", "keep");
    browser.delete("src", false);
    let out = answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsDelete { .. }),
        Ok(Value::Null),
    );
    assert!(matches!(
        out.request,
        Request::FsDelete {
            mode: DeleteMode::Trash,
            ..
        }
    ));
    let tab = &browser.projects[&key].tabs[0];
    assert!(tab.flags.deleted);
    assert!(matches!(&tab.content, TabContent::Text { text, .. } if text == "keep"));

    browser.delete("x.rs", true);
    let out = answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsDelete { .. }),
        Err(FileError::new("trash-unavailable", "no trash")),
    );
    assert!(matches!(
        out.request,
        Request::FsDelete {
            mode: DeleteMode::Permanent,
            ..
        }
    ));
    assert!(browser.notices.last().unwrap().contains("回收站"));
}

#[test]
fn inserts_go_to_the_sessions_host_and_report_back() {
    let (mut browser, _, mut queued) = shown_project();
    let target = ops::Target {
        session_id: "lab:s1".to_owned(),
        instance_id: "i1".to_owned(),
        expect_pid: 4242,
        host: "lab".to_owned(),
        root: "/w".to_owned(),
        label: "Claude · w · 等待输入".to_owned(),
        disabled: None,
    };
    browser.insert_text("lab", &target, "src/a.rs:3 ".to_owned());
    queued.extend(browser.drain_outbox());
    assert_eq!(queued[0].host, "lab");
    assert!(
        matches!(&queued[0].request, Request::RemoteText { session_id, expect_pid: 4242, text, .. }
        if session_id == "s1" && text == "src/a.rs:3 ")
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::RemoteText { .. }),
        Ok(Value::Null),
    );
    assert_eq!(
        browser.inserted,
        [("lab:s1".to_owned(), target.label.clone())]
    );

    browser.insert_text("lab", &target, "x ".to_owned());
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::RemoteText { .. }),
        Err(FileError::new(
            tarmac_proto::FOREGROUND_REJECTED,
            tarmac_proto::FOREGROUND_REJECTED,
        )),
    );
    assert!(browser.notices.last().unwrap().contains("前台程序"));
}

#[test]
fn a_disconnected_host_keeps_edits_refuses_saves_and_checks_the_base_on_reconnect() {
    let mut browser = FileBrowser::default();
    let key = ProjectKey::new("lab", "/srv/w");
    browser.open_project(key.clone(), None);
    browser.drain_outbox();
    browser.open_file("a.txt");
    let mut queued = Vec::new();
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { .. }),
        Ok(json!({"kind": "file", "size": 2, "mtime": 0, "version": "v1"})),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsRead { .. }),
        Ok(chunk(b"a\n", 2, "v1", false)),
    );
    browser.editor_synced(&key, "a.txt", "v1");
    browser.mark_dirty(&key, "a.txt");

    browser.host_disconnected("lab");
    assert!(browser.is_offline("lab"));
    browser.save(&key, "a.txt", "mine\n".to_owned());
    assert!(browser.drain_outbox().is_empty(), "no save while offline");
    let tab = browser.tab(&key, "a.txt").unwrap();
    assert!(tab.flags.dirty);
    assert!(tab.flags.error.as_deref().unwrap().contains("连接已断开"));
    assert!(matches!(&tab.content, TabContent::Text { text, .. } if text == "a\n"));
    assert_eq!(browser.bytes_for(&key, "a.txt", "mine\n"), b"mine\n");

    // Back online: the file is checked again; a change on the host is a conflict.
    browser.host_connected("lab");
    assert!(!browser.is_offline("lab"));
    queued.clear();
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsWatch { .. }),
        Ok(Value::Null),
    );
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsStat { path, .. } if path == "a.txt"),
        Ok(json!({"kind": "file", "size": 4, "mtime": 1, "version": "v2"})),
    );
    let tab = browser.tab(&key, "a.txt").unwrap();
    assert!(tab.flags.conflict && tab.flags.dirty);
    browser.save(&key, "a.txt", "mine\n".to_owned());
    let out = answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsWrite { .. }),
        Err(FileError::new("changed", "changed")),
    );
    assert!(matches!(out.request, Request::FsWrite { base_version: Some(ref v), .. } if v == "v1"));
}

#[test]
fn independent_file_windows_stay_watched_concurrently_and_closing_one_unwatches_only_that_project()
{
    let mut browser = FileBrowser::default();
    let key_a = ProjectKey::new(LOCAL_HOST, "/home/me/app-a");
    let key_b = ProjectKey::new(LOCAL_HOST, "/home/me/app-b");

    browser.open_window(key_a.clone(), Some("s1".to_owned()));
    let mut queued = Vec::new();
    answer(
        &mut browser,
        &mut queued,
        |r| matches!(r, Request::FsWatch { root, paths, .. } if root == "/home/me/app-a" && !paths.is_empty()),
        Ok(Value::Null),
    );
    browser.drain_outbox();

    // Opening window B must NOT unwatch window A.
    browser.open_window(key_b.clone(), Some("s2".to_owned()));
    let out = browser.drain_outbox();
    assert!(
        !out.iter().any(|o| matches!(
            &o.request,
            Request::FsWatch { root, paths, .. } if root == "/home/me/app-a" && paths.is_empty()
        )),
        "opening window B must keep window A watched"
    );
    assert!(browser.is_visible(&key_a));
    assert!(browser.is_visible(&key_b));

    // Answer B's watch so its watch queue is clear.
    for o in out {
        if matches!(o.request, Request::FsWatch { .. }) {
            browser.on_result(o.ticket, Ok(Value::Null));
        }
    }

    // fs-changed events reach window A even when window B is most recently focused.
    browser.on_changed(LOCAL_HOST, "/home/me/app-a", &["src".to_owned()], true);
    let refreshed = browser.drain_outbox();
    assert!(refreshed.iter().any(|o| matches!(
        &o.request,
        Request::GitStatus { root } if root == "/home/me/app-a"
    )));

    // Closing window A unwatches only A; window B remains open and visible.
    browser.close_project(&key_a);
    let closed_out = browser.drain_outbox();
    assert!(closed_out.iter().any(|o| matches!(
        &o.request,
        Request::FsWatch { root, paths, .. } if root == "/home/me/app-a" && paths.is_empty()
    )));
    assert!(!browser.is_visible(&key_a));
    assert!(browser.is_visible(&key_b));
    assert_eq!(browser.showing, Some(key_b));
}
