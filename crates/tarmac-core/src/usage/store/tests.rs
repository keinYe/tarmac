use super::*;

fn database() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    files::ensure_private_data_dir(dir.path()).unwrap();
    let path = std::fs::canonicalize(dir.path()).unwrap().join(FILE_NAME);
    (dir, path)
}

#[cfg(unix)]
#[test]
fn accepts_a_symlinked_ancestor_but_rejects_database_and_sidecar_links() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    let alias = dir.path().join("alias");
    files::create_private_dir_all(&real.join("data")).unwrap();
    symlink(&real, &alias).unwrap();
    let path = alias.join("data").join(FILE_NAME);
    drop(UsageStore::open(&path).unwrap());
    assert!(rows(&path, UsageFilter::default()).is_empty());

    let journal = path.with_file_name("usage.sqlite3-journal");
    symlink(&path, &journal).unwrap();
    assert!(UsageStore::open(&path).is_err());
    assert!(visit(&path, UsageFilter::default(), |_| {}).is_err());
    fs::remove_file(journal).unwrap();

    let other = path.with_file_name("other.sqlite3");
    fs::rename(&path, &other).unwrap();
    symlink(&other, &path).unwrap();
    assert!(UsageStore::open(&path).is_err());
    assert!(visit(&path, UsageFilter::default(), |_| {}).is_err());
}

#[test]
fn project_pages_use_exclusive_cursors_and_persist_collection_gaps() {
    let (_dir, path) = database();
    let mut db = UsageStore::open(&path).unwrap();
    let source = source(path.parent().unwrap(), Provider::Kimi, 1);
    db.register(&source).unwrap();
    let records = (0..105)
        .map(|i| {
            record(
                RecordKey::StreamOffset(i),
                8,
                RecordTime::Unknown,
                Some(&format!("/project-{i:03}")),
            )
        })
        .collect();
    let mut batch = batch(&source, 200, records);
    batch.checkpoint.as_mut().unwrap().has_gap = true;
    db.commit_batch(&source.conversation, &batch, true).unwrap();
    assert_eq!(project_paths(&path, None).unwrap().len(), 101);
    assert_eq!(
        project_paths(&path, Some("/project-099")).unwrap(),
        [
            "/project-100",
            "/project-101",
            "/project-102",
            "/project-103",
            "/project-104"
        ]
    );
    drop(db);
    assert!(UsageStore::open(&path).unwrap().has_gaps().unwrap());
}

fn source(path: &Path, provider: Provider, namespace: u8) -> HistorySource {
    let conversation = ConversationKey {
        provider,
        source_namespace: [namespace; 32],
        native_id: "dialogue".to_owned(),
    };
    decode(
        &serde_json::json!({
            "conversation": conversation, "file": path.join("source.jsonl")
        })
        .to_string(),
    )
    .unwrap()
}

fn record(key: RecordKey, input: u64, time: RecordTime, project: Option<&str>) -> UsageRecord {
    UsageRecord {
        key,
        counts: UsageCounts {
            input,
            output: 2,
            cache_read: 1,
            cache_write: 0,
        },
        time,
        project_path: project.map(str::to_owned),
    }
}

fn batch(source: &HistorySource, end: u64, records: Vec<UsageRecord>) -> HistoryBatch {
    HistoryBatch {
        records,
        checkpoint: Some(HistoryCheckpoint {
            conversation: source.conversation.clone(),
            end,
            initial_end: 7,
            prefix_hash: [12; 32],
            file_identity: Some((1, 17)),
            codex_baseline: None,
            has_gap: false,
        }),
        caught_up: true,
    }
}

fn rows(path: &Path, filter: UsageFilter<'_>) -> Vec<StoredUsage> {
    let mut result = Vec::new();
    visit(path, filter, |row| result.push(row)).unwrap();
    result
}

#[test]
fn commits_progress_and_records_together_and_keeps_revisions_on_the_original_day() {
    let (dir, path) = database();
    let source = source(dir.path(), Provider::Claude, 1);
    let key = &source.conversation;
    let mut db = UsageStore::open(&path).unwrap();
    db.register(&source).unwrap();
    let message = RecordKey::Message("message".to_owned());
    let original = record(message.clone(), 5, RecordTime::Event(10), Some("/original"));
    let first = batch(&source, 10, vec![original]);
    db.commit_batch(key, &first, false).unwrap();

    let revised = record(message, 12, RecordTime::Observed(12), Some("/other"));
    let unknown = record(
        RecordKey::Message("other".to_owned()),
        15,
        RecordTime::Unknown,
        None,
    );
    let retry = batch(&source, 30, vec![revised, unknown]);
    db.0.execute_batch(
        "CREATE TEMP TRIGGER fail_progress BEFORE UPDATE OF checkpoint ON progress
         BEGIN SELECT RAISE(ABORT, 'interrupt after changing records'); END;",
    )
    .unwrap();
    assert!(db.commit_batch(key, &retry, true).is_err());
    assert_eq!(db.checkpoint(key).unwrap(), first.checkpoint);
    assert_eq!(db.pending_sources().unwrap(), std::slice::from_ref(&source));
    let previous = rows(&path, UsageFilter::default());
    assert_eq!(previous.len(), 1);
    assert_eq!(previous[0].counts.input, 5);

    db.0.execute_batch("DROP TRIGGER fail_progress").unwrap();
    db.commit_batch(key, &retry, true).unwrap();
    db.commit_batch(key, &retry, true).unwrap();
    assert!(db.pending_sources().unwrap().is_empty());
    drop(db);

    let reopened = UsageStore::open(&path).unwrap();
    assert_eq!(reopened.checkpoint(key).unwrap(), retry.checkpoint);
    let dated = rows(
        &path,
        UsageFilter {
            date: UsageDate::Range {
                start_ms: 10,
                end_ms: 11,
            },
            project: ProjectFilter::Path("/original"),
            provider: Some(Provider::Claude),
        },
    );
    assert_eq!(dated.len(), 1);
    assert_eq!(dated[0].counts.input, 12);
    assert_eq!(dated[0].time, RecordTime::Event(10));
    let undated = rows(
        &path,
        UsageFilter {
            date: UsageDate::Unknown,
            project: ProjectFilter::Unknown,
            provider: None,
        },
    );
    assert_eq!(undated.len(), 1);
    assert_eq!(undated[0].counts.input, 15);
    assert_eq!(rows(&path, UsageFilter::default()).len(), 2);
}

#[test]
fn switches_partial_codex_usage_in_the_same_commit_and_only_for_its_namespace() {
    let (dir, path) = database();
    let source_one = source(dir.path(), Provider::Codex, 1);
    let source_two = source(dir.path(), Provider::Codex, 2);
    let key_one = &source_one.conversation;
    let key_two = &source_two.conversation;
    let hook_key = RecordKey::CodexHook("event".to_owned());
    let hook = record(hook_key.clone(), 9, RecordTime::Observed(10), None);
    let mut db = UsageStore::open(&path).unwrap();
    db.commit_hooks(&[(key_one.clone(), hook.clone()), (key_two.clone(), hook)])
        .unwrap();
    let duplicate = record(hook_key, 15, RecordTime::Observed(20), None);
    db.commit_hooks(&[(key_one.clone(), duplicate)]).unwrap();
    assert!(
        rows(&path, UsageFilter::default())
            .iter()
            .all(|row| row.partial && row.counts.input == 9)
    );

    db.register(&source_one).unwrap();
    let rollout = record(RecordKey::StreamOffset(0), 12, RecordTime::Event(30), None);
    let next = batch(&source_one, 60, vec![rollout]);
    db.0.execute_batch(
        "CREATE TEMP TRIGGER fail_progress BEFORE UPDATE OF checkpoint ON progress
         BEGIN SELECT RAISE(ABORT, 'interrupt before checkpoint'); END;",
    )
    .unwrap();
    assert!(db.commit_batch(key_one, &next, false).is_err());
    assert!(
        rows(&path, UsageFilter::default())
            .iter()
            .all(|row| row.partial)
    );
    assert!(db.checkpoint(key_one).unwrap().is_none());
    db.0.execute_batch("DROP TRIGGER fail_progress").unwrap();
    db.commit_batch(key_one, &next, false).unwrap();
    let now = rows(&path, UsageFilter::default());
    assert_eq!(now.len(), 2);
    assert!(now.iter().any(|row| row.partial && row.counts.input == 9));
    assert!(now.iter().any(|row| !row.partial && row.counts.input == 12));
    let persisted: i64 =
        db.0.query_row("SELECT count(*) FROM records", [], |row| row.get(0))
            .unwrap();
    assert_eq!(persisted, 3);
}

#[test]
fn a_wal_read_snapshot_can_outlive_a_concurrent_commit_and_files_are_private() {
    let (dir, path) = database();
    let source = source(dir.path(), Provider::Kimi, 1);
    let key = &source.conversation;
    let mut db = UsageStore::open(&path).unwrap();
    db.register(&source).unwrap();
    let existing = record(RecordKey::StreamOffset(0), 9, RecordTime::Event(10), None);
    let next = record(RecordKey::StreamOffset(20), 12, RecordTime::Event(11), None);
    db.commit_batch(key, &batch(&source, 20, vec![existing]), false)
        .unwrap();
    let mut seen = 0;
    let next_batch = batch(&source, 60, vec![next]);
    visit(&path, UsageFilter::default(), |_| {
        seen += 1;
        db.commit_batch(key, &next_batch, false).unwrap();
    })
    .unwrap();
    assert_eq!(seen, 1);
    assert_eq!(rows(&path, UsageFilter::default()).len(), 2);
    assert_eq!(identity(&db.0).unwrap(), (APPLICATION_ID, VERSION));
    assert_eq!(
        db.0.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    assert_eq!(
        db.0.pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
    for name in [FILE_NAME, "usage.sqlite3-wal", "usage.sqlite3-shm"] {
        assert!(
            files::private_mode(&fs::metadata(dir.path().join(name)).unwrap()),
            "{name}"
        );
    }
}

#[test]
fn leaves_corrupt_and_unsupported_files_untouched() {
    let (_dir, path) = database();
    use std::io::Write;
    files::create_new_private(&path)
        .unwrap()
        .write_all(b"not a database")
        .unwrap();
    assert!(UsageStore::open(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"not a database");

    let (_dir, path) = database();
    drop(UsageStore::open(&path).unwrap());
    let connection = open(&path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    connection
        .pragma_update(None, "user_version", VERSION + 1)
        .unwrap();
    drop(connection);
    let bytes = fs::read(&path).unwrap();
    assert!(
        UsageStore::open(&path)
            .err()
            .unwrap()
            .contains("数据库版本")
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);

    let (_dir, path) = database();
    let wal = path.with_file_name("usage.sqlite3-wal");
    files::create_new_private(&wal)
        .unwrap()
        .write_all(b"orphan fixture")
        .unwrap();
    assert!(UsageStore::open(&path).is_err());
    assert!(!path.exists());
    assert_eq!(fs::read(wal).unwrap(), b"orphan fixture");
}
