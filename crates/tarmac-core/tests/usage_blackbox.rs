//! Isolated daemon and PTY fixtures for usage collection. No real agent configuration.

mod common;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use common::{TestDaemon, create_fake_agent, make_hook, session_of, wait_until};
use rusqlite::Connection;
use serde_json::{Value, json};
use tarmac_agents::usage::history::RecordTime;
use tarmac_core::usage::{CollectionState, ProjectFilter, StoredUsage, UsageDate, UsageFilter};
use tarmac_core::{Daemon, DaemonOptions};
use tarmac_proto::{AsyncClient, Provider, Request, SessionInfo};
use tarmac_proto::{UsageSummaryRequest, UsageSummaryResult, result_as};

const WAIT: Duration = Duration::from_secs(30);
const FILE_NAME: &str = "usage.sqlite3";

async fn fake_agent(
    client: &AsyncClient,
    work_dir: &Path,
    provider: Provider,
    home_env: &str,
    provider_home: &Path,
) -> SessionInfo {
    let title = match provider {
        Provider::Codex => "codex",
        Provider::Kimi => "kimi",
        _ => unreachable!("usage fixture"),
    };
    let env = BTreeMap::from([
        ("TARMAC_TEST_PROVIDER".to_owned(), title.to_owned()),
        (home_env.to_owned(), provider_home.display().to_string()),
    ]);
    let session = create_fake_agent(client, work_dir, Some(env), Some(provider)).await;
    wait_until(WAIT, || async {
        session_of(client, &session.session_id)
            .await
            .foreground
            .is_some_and(|foreground| foreground.provider == Some(provider))
    })
    .await;
    session
}

async fn hook(
    client: &AsyncClient,
    session: &SessionInfo,
    id: &str,
    provider: Provider,
    name: &str,
    payload: Value,
) -> Value {
    client
        .request(
            Request::Hook {
                event: make_hook(session, id, provider, name, payload),
            },
            WAIT,
        )
        .await
        .expect("hook succeeded over IPC")
}

fn rows(daemon: &Daemon, filter: UsageFilter<'_>) -> Result<Vec<StoredUsage>, String> {
    let mut outcomes = Vec::new();
    daemon
        .usage_stats()
        .visit(filter, |row| outcomes.push(row))?;
    Ok(outcomes)
}

async fn wait_for_count(daemon: &Daemon, count: usize) {
    wait_until(WAIT, || async {
        rows(daemon, UsageFilter::default()).is_ok_and(|rows| rows.len() == count)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usage_queries_filter_by_date_project_provider_and_page_groups() {
    let td = TestDaemon::start().await;
    wait_until(WAIT, || async {
        td.daemon.usage_stats().status().store_available
    })
    .await;
    let db = Connection::open(td.data_dir.join(FILE_NAME)).unwrap();
    let first_day = 1_735_689_600_000_i64; // 2025-01-01T00:00:00Z
    let next_day = first_day + 86_400_000;
    let rows = [
        (
            "codex",
            Some("/workspace/alpha"),
            first_day + 1_000,
            100,
            20,
            50,
            5,
        ),
        (
            "codex",
            Some("/workspace/alpha"),
            first_day + 2_000,
            40,
            10,
            10,
            2,
        ),
        (
            "claude",
            Some("/workspace/beta"),
            first_day + 3_000,
            70,
            30,
            20,
            4,
        ),
        ("kimi", None, next_day + 4_000, 30, 5, 10, 1),
        (
            "agy",
            Some("/workspace/old"),
            first_day - 365 * 86_400_000,
            50,
            10,
            10,
            2,
        ),
    ];
    for (index, (provider, project, timestamp, input, output, cache_read, cache_write)) in
        rows.into_iter().enumerate()
    {
        let namespace = [index as u8; 32];
        db.execute(
            "INSERT INTO conversations (provider, source_namespace, native_id) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                provider,
                namespace.as_slice(),
                format!("conversation-{index}")
            ],
        )
        .unwrap();
        let conversation_id = db.last_insert_rowid();
        db.execute(
            "INSERT INTO progress (conversation_id, source, pending) VALUES (?1, 'null', 0)",
            [conversation_id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO records (conversation_id, record_key, partial, timestamp_ms, time_kind, project_path, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens)
             VALUES (?1, 'record', 0, ?2, 1, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![conversation_id, timestamp, project, input, output, cache_read, cache_write],
        )
        .unwrap();
    }
    let tx = db.unchecked_transaction().unwrap();
    for offset in 0..1_096_i64 {
        tx.execute(
            "INSERT INTO conversations (provider, source_namespace, native_id) VALUES ('codex', ?1, ?2)",
            rusqlite::params![[128_u8; 32].as_slice(), format!("daily-{offset}")],
        )
        .unwrap();
        let conversation_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO progress (conversation_id, source, pending) VALUES (?1, 'null', 0)",
            [conversation_id],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO records (conversation_id, record_key, partial, timestamp_ms, time_kind, project_path, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens)
             VALUES (?1, 'record', 0, ?2, 1, '/workspace/archive', 1, 0, 0, 0)",
            rusqlite::params![conversation_id, 1_640_995_200_000_i64 + offset * 86_400_000],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(db);

    let query_started = std::time::Instant::now();
    let summary = td
        .connect()
        .await
        .0
        .request(
            Request::UsageSummary {
                request: UsageSummaryRequest {
                    boundaries_utc_ms: vec![first_day, next_day, next_day + 86_400_000],
                    project_path: tarmac_proto::UsageProjectFilter::All,
                    provider: None,
                },
            },
            WAIT,
        )
        .await
        .unwrap();
    let summary: UsageSummaryResult = result_as(summary).unwrap();
    eprintln!(
        "1,101-row, three-year usage summary query: {} µs",
        query_started.elapsed().as_micros()
    );
    assert_eq!(summary.totals.usage.total_tokens, 305);
    assert_eq!(summary.days[0].usage.total_tokens, 270);
    assert_eq!(summary.days[0].record_count, 3);
    assert_eq!(summary.days[1].usage.total_tokens, 35);
    assert_eq!(summary.by_agent.len(), 3);
    assert_eq!(summary.by_project.len(), 3);
    assert_eq!(summary.unknown_date.usage.total_tokens, 0);

    let client = td.connect().await.0;
    let filtered = client
        .request(
            Request::UsageSummary {
                request: UsageSummaryRequest {
                    boundaries_utc_ms: vec![first_day, next_day],
                    project_path: tarmac_proto::UsageProjectFilter::Path(
                        "/workspace/alpha".to_owned(),
                    ),
                    provider: Some(Provider::Codex),
                },
            },
            WAIT,
        )
        .await
        .unwrap();
    let filtered: UsageSummaryResult = result_as(filtered).unwrap();
    assert_eq!(filtered.days[0].usage.total_tokens, 170);
    assert_eq!(filtered.by_agent.len(), 1);
    assert_eq!(filtered.by_project.len(), 1);

    let page = client
        .request(
            Request::UsageDay {
                request: tarmac_proto::UsageDayRequest {
                    start_utc_ms: next_day,
                    end_utc_ms: next_day + 86_400_000,
                    project_path: tarmac_proto::UsageProjectFilter::Unknown,
                    provider: None,
                    after: None,
                },
            },
            WAIT,
        )
        .await
        .unwrap();
    let page: tarmac_proto::UsageDayPage = result_as(page).unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].project_path, None);
    assert_eq!(page.items[0].totals.usage.total_tokens, 35);
}

fn lock_writes(data_dir: &Path) -> Connection {
    let connection = Connection::open(data_dir.join(FILE_NAME)).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    connection
}

fn saved_checkpoint(data_dir: &Path) -> String {
    let connection = Connection::open(data_dir.join(FILE_NAME)).unwrap();
    connection
        .query_row("SELECT checkpoint FROM progress", [], |row| row.get(0))
        .unwrap()
}

fn append_kimi(file: &Path, input: u64) {
    let mut writer = OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .unwrap();
    writeln!(
        writer,
        "{}",
        json!({
            "type":"usage.record",
            "usage":{"inputOther":input, "output":20, "inputCacheRead":3, "inputCacheCreation":2},
            "fixture_text":"transcript prompt should never enter usage.sqlite3"
        })
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_history_does_not_block_live_collection_or_hide_the_gap_after_restart() {
    let td = TestDaemon::start().await;
    let (client, _) = td.connect().await;
    let kimi = td._dir.path().join("home/.kimi-code");
    let wire = kimi.join("sessions/workspace/dialogue/agents/main/wire.jsonl");
    fs::create_dir_all(wire.parent().unwrap()).unwrap();
    append_kimi(&wire, 10);
    writeln!(
        OpenOptions::new().append(true).open(&wire).unwrap(),
        "not-json\n{}",
        json!({"type":"usage.record","usage":{"inputOther":-1,"output":20}})
    )
    .unwrap();
    append_kimi(&wire, 15);
    let session = fake_agent(
        &client,
        &td.work_dir,
        Provider::Kimi,
        "KIMI_CODE_HOME",
        &kimi,
    )
    .await;
    hook(
        &client,
        &session,
        "start-kimi",
        Provider::Kimi,
        "SessionStart",
        json!({"session_id":"dialogue"}),
    )
    .await;
    wait_for_count(&td.daemon, 2).await;
    append_kimi(&wire, 20);
    wait_for_count(&td.daemon, 3).await;
    wait_until(WAIT, || async {
        td.daemon.usage_stats().status().state == CollectionState::Degraded
    })
    .await;
    assert!(session_of(&client, &session.session_id).await.alive);
    td.stop().await;

    let restarted = Daemon::new(&td.data_dir, DaemonOptions::default()).unwrap();
    restarted.start().await.unwrap();
    wait_for_count(&restarted, 3).await;
    wait_until(WAIT, || async {
        restarted.usage_stats().status().state == CollectionState::Degraded
    })
    .await;
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_source_restarts_from_its_commit_and_outlives_the_log() {
    let td = TestDaemon::start().await;
    let other = TestDaemon::start().await;
    let (client, _) = td.connect().await;
    let home = td._dir.path().join("home");
    let kimi = home.join(".kimi-code");
    let wire = kimi.join("sessions/workspace/dialogue/agents/main/wire.jsonl");
    fs::create_dir_all(wire.parent().unwrap()).unwrap();
    append_kimi(&wire, 10);
    let session = fake_agent(
        &client,
        &td.work_dir,
        Provider::Kimi,
        "KIMI_CODE_HOME",
        &kimi,
    )
    .await;
    hook(
        &client,
        &session,
        "start-kimi",
        Provider::Kimi,
        "SessionStart",
        json!({"session_id":"dialogue"}),
    )
    .await;
    wait_for_count(&td.daemon, 1).await;
    wait_for_count(&other.daemon, 0).await;
    let first = rows(&td.daemon, UsageFilter::default())
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(first.counts.total().unwrap(), 35);
    assert_eq!(first.time, RecordTime::Unknown);
    let summary = client
        .request(
            Request::UsageSummary {
                request: UsageSummaryRequest {
                    boundaries_utc_ms: vec![0, 86_400_000, 172_800_000],
                    project_path: tarmac_proto::UsageProjectFilter::All,
                    provider: None,
                },
            },
            WAIT,
        )
        .await
        .unwrap();
    let summary: UsageSummaryResult = result_as(summary).unwrap();
    assert_eq!(summary.unknown_date.usage.total_tokens, 35);
    assert!(summary.by_agent.is_empty());
    assert!(summary.days.iter().all(|day| day.usage.total_tokens == 0));
    assert_eq!(
        summary.collection_state,
        tarmac_proto::UsageCollectionState::Ready
    );
    let invalid = client
        .request(
            Request::UsageSummary {
                request: UsageSummaryRequest {
                    boundaries_utc_ms: vec![0, 172_800_001],
                    project_path: tarmac_proto::UsageProjectFilter::All,
                    provider: None,
                },
            },
            WAIT,
        )
        .await;
    assert!(
        matches!(invalid, Err(tarmac_proto::ClientError::Daemon(code)) if code == tarmac_proto::USAGE_BAD_REQUEST)
    );
    let committed = saved_checkpoint(&td.data_dir);

    // Deny writes with a separate connection so the test also works as root and on Windows.
    let lock = lock_writes(&td.data_dir);
    append_kimi(&wire, 15);
    wait_until(WAIT, || async {
        td.daemon.usage_stats().status().state == CollectionState::Degraded
    })
    .await;
    assert!(session_of(&client, &session.session_id).await.alive);
    assert_eq!(
        rows(&td.daemon, UsageFilter::default()).unwrap(),
        std::slice::from_ref(&first)
    );
    assert_eq!(saved_checkpoint(&td.data_dir), committed);
    td.stop().await;
    assert_eq!(saved_checkpoint(&td.data_dir), committed);
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);

    let restarted = Daemon::new(
        &td.data_dir,
        DaemonOptions {
            home_dir: Some(home.clone()),
            ..DaemonOptions::default()
        },
    )
    .unwrap();
    restarted.start().await.unwrap();
    // Background recovery runs before any client reopens the original conversation.
    wait_for_count(&restarted, 2).await;
    assert_ne!(saved_checkpoint(&td.data_dir), committed);
    let unknown = rows(
        &restarted,
        UsageFilter {
            date: UsageDate::Unknown,
            project: ProjectFilter::Unknown,
            provider: Some(Provider::Kimi),
        },
    )
    .unwrap();
    assert_eq!(unknown, [first]);
    let stats = rows(&restarted, UsageFilter::default()).unwrap();
    assert!(stats.iter().any(
        |row| row.counts.total().unwrap() == 40 && matches!(row.time, RecordTime::Observed(_))
    ));
    assert!(
        rows(&other.daemon, UsageFilter::default())
            .unwrap()
            .is_empty()
    );
    restarted.stop().await;

    fs::remove_file(&wire).unwrap();
    let after_cleanup = Daemon::new(
        &td.data_dir,
        DaemonOptions {
            home_dir: Some(home),
            ..DaemonOptions::default()
        },
    )
    .unwrap();
    after_cleanup.start().await.unwrap();
    wait_for_count(&after_cleanup, 2).await;
    assert_eq!(rows(&after_cleanup, UsageFilter::default()).unwrap(), stats);
    after_cleanup.stop().await;
    assert!(
        !fs::read(td.data_dir.join(FILE_NAME))
            .unwrap()
            .windows(b"transcript prompt should never".len())
            .any(|bytes| bytes == b"transcript prompt should never")
    );
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_and_resuming_the_same_conversation_preserves_its_history() {
    let td = TestDaemon::start().await;
    let (client, _) = td.connect().await;
    let kimi = td._dir.path().join("kimi-home");
    let wire = kimi.join("sessions/workspace/dialogue/agents/main/wire.jsonl");
    fs::create_dir_all(wire.parent().unwrap()).unwrap();
    append_kimi(&wire, 10);
    let first = fake_agent(
        &client,
        &td.work_dir,
        Provider::Kimi,
        "KIMI_CODE_HOME",
        &kimi,
    )
    .await;
    hook(
        &client,
        &first,
        "first",
        Provider::Kimi,
        "SessionStart",
        json!({"session_id":"dialogue"}),
    )
    .await;
    wait_for_count(&td.daemon, 1).await;

    append_kimi(&wire, 20);
    client
        .request(
            Request::Close {
                session_id: first.session_id.clone(),
                instance_id: first.instance_id,
            },
            WAIT,
        )
        .await
        .unwrap();
    wait_until(WAIT, || async {
        !session_of(&client, &first.session_id).await.alive
    })
    .await;
    wait_for_count(&td.daemon, 2).await;

    let workspace = td.work_dir.join("other-project");
    fs::create_dir(&workspace).unwrap();
    let second = fake_agent(&client, &workspace, Provider::Kimi, "KIMI_CODE_HOME", &kimi).await;
    hook(
        &client,
        &second,
        "second",
        Provider::Kimi,
        "SessionStart",
        json!({"session_id":"dialogue"}),
    )
    .await;
    append_kimi(&wire, 30);
    wait_for_count(&td.daemon, 3).await;
    td.stop().await;
    let mut totals: Vec<_> = rows(&td.daemon, UsageFilter::default())
        .unwrap()
        .into_iter()
        .map(|row| row.counts.total().unwrap())
        .collect();
    totals.sort_unstable();
    assert_eq!(totals, [35, 45, 55]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_hook_ack_and_pty_survive_a_write_lock_then_rollout_replaces_partial_usage() {
    let td = TestDaemon::start().await;
    let (client, _) = td.connect().await;
    let codex = td._dir.path().join("codex-home");
    let sessions = codex.join("sessions/2026/11/25");
    fs::create_dir_all(&sessions).unwrap();
    let session = fake_agent(&client, &td.work_dir, Provider::Codex, "CODEX_HOME", &codex).await;
    const NATIVE_ID: &str = "00000000-0000-4000-8000-000000000001";
    hook(
        &client,
        &session,
        "start-codex",
        Provider::Codex,
        "SessionStart",
        json!({"session_id":NATIVE_ID}),
    )
    .await;
    wait_for_count(&td.daemon, 0).await;

    let lock = lock_writes(&td.data_dir);
    let payload = json!({"session_id":NATIVE_ID, "token_usage":{
        "input_tokens":100, "output_tokens":20, "cached_input_tokens":50
    }});
    let sent = hook(
        &client,
        &session,
        "model-request",
        Provider::Codex,
        "PostModelRequest",
        payload.clone(),
    )
    .await;
    let duplicate = hook(
        &client,
        &session,
        "model-request",
        Provider::Codex,
        "PostModelRequest",
        payload,
    )
    .await;
    assert_eq!(sent, json!({"duplicate":false}));
    assert_eq!(duplicate, json!({"duplicate":true}));
    wait_until(WAIT, || async {
        td.daemon.usage_stats().status().state == CollectionState::Degraded
    })
    .await;
    assert!(rows(&td.daemon, UsageFilter::default()).unwrap().is_empty());
    assert!(session_of(&client, &session.session_id).await.alive);
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    wait_for_count(&td.daemon, 1).await;
    let partial = rows(&td.daemon, UsageFilter::default())
        .unwrap()
        .pop()
        .unwrap();
    assert!(partial.partial && matches!(partial.time, RecordTime::Observed(_)));
    assert_eq!(partial.counts.total().unwrap(), 120);

    let rollout = sessions.join(format!("rollout-2026-11-25T12-00-00-{NATIVE_ID}.jsonl"));
    let timestamp = "2026-11-25T12:00:00.000Z";
    let counts = json!({"input_tokens":200,"output_tokens":30,"cached_input_tokens":100});
    fs::write(&rollout, format!("{}\n{}\n", json!({
        "timestamp": timestamp, "type":"session_meta",
        "payload":{"id":NATIVE_ID, "timestamp":timestamp, "cwd":td.work_dir, "source":"cli"}
    }), json!({
        "timestamp": timestamp, "type":"event_msg",
        "payload":{"type":"token_count", "info":{"total_token_usage":counts,"last_token_usage":counts}}
    }))).unwrap();
    hook(
        &client,
        &session,
        "verified-rollout",
        Provider::Codex,
        "SessionStart",
        json!({
            "session_id":NATIVE_ID, "transcript_path":rollout
        }),
    )
    .await;
    wait_until(WAIT, || async {
        rows(&td.daemon, UsageFilter::default()).is_ok_and(|rows| {
            rows.len() == 1 && !rows[0].partial && rows[0].counts.total().unwrap() == 230
        })
    })
    .await;
    let path = td.work_dir.to_string_lossy();
    let dated = rows(
        &td.daemon,
        UsageFilter {
            project: ProjectFilter::Path(&path),
            provider: Some(Provider::Codex),
            ..UsageFilter::default()
        },
    )
    .unwrap();
    assert_eq!(dated.len(), 1);
    assert!(matches!(dated[0].time, RecordTime::Event(_)));
    td.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_store_is_reported_and_does_not_prevent_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let file = data_dir.join(FILE_NAME);
    tarmac_sys::files::create_new_private(&file)
        .unwrap()
        .write_all(b"previous file")
        .unwrap();
    let td = TestDaemon::start_in_tempdir(temp, DaemonOptions::default()).await;
    wait_until(WAIT, || async {
        td.daemon.usage_stats().status().state == CollectionState::Degraded
    })
    .await;
    assert!(!td.daemon.usage_stats().status().store_available);
    assert!(rows(&td.daemon, UsageFilter::default()).is_err());
    assert_eq!(fs::read(&file).unwrap(), b"previous file");
    let (client, _) = td.connect().await;
    let home = td._dir.path().join("isolated-kimi");
    fs::create_dir_all(&home).unwrap();
    let session = fake_agent(
        &client,
        &td.work_dir,
        Provider::Kimi,
        "KIMI_CODE_HOME",
        &home,
    )
    .await;
    assert!(session_of(&client, &session.session_id).await.alive);
    assert!(
        fs::read_to_string(data_dir.join("daemon.log"))
            .unwrap()
            .contains("用量采集")
    );

    // The test moves its own damaged fixture away, so the unchanged worker can retry.
    let preserved = data_dir.join("preserved-fixture");
    fs::rename(&file, &preserved).unwrap();
    wait_for_count(&td.daemon, 0).await;
    assert_eq!(fs::read(preserved).unwrap(), b"previous file");
    td.stop().await;
}

/// Turns a stopped daemon's database back into what a version 1 daemon would have written.
fn downgrade_to_version_1(data_dir: &Path) {
    let db = Connection::open(data_dir.join(FILE_NAME)).unwrap();
    db.execute_batch(
        "ALTER TABLE records DROP COLUMN cache_write_1h_tokens;
         ALTER TABLE records DROP COLUMN fast;
         ALTER TABLE records DROP COLUMN model;
         ALTER TABLE progress DROP COLUMN details_pending;
         PRAGMA user_version = 1;",
    )
    .unwrap();
}

fn without_details(mut rows: Vec<StoredUsage>) -> Vec<StoredUsage> {
    for row in &mut rows {
        row.details = Default::default();
    }
    rows
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upgrading_an_old_database_recovers_models_from_the_logs_that_remain() {
    let td = TestDaemon::start().await;
    let (client, _) = td.connect().await;
    let home = td._dir.path().join("home");
    let kimi = home.join(".kimi-code");
    let wire = |id: &str| kimi.join(format!("sessions/workspace/{id}/agents/main/wire.jsonl"));
    for (id, input) in [("kept", 1000), ("cleaned", 2000)] {
        fs::create_dir_all(wire(id).parent().unwrap()).unwrap();
        let row = json!({
            "type":"usage.record", "model":"kimi-code/k3.1-pro", "time":1_794_704_400_000_i64,
            "usage":{"inputOther":input, "output":100}
        });
        fs::write(wire(id), format!("{row}\n")).unwrap();
        let session = fake_agent(
            &client,
            &td.work_dir,
            Provider::Kimi,
            "KIMI_CODE_HOME",
            &kimi,
        )
        .await;
        hook(
            &client,
            &session,
            &format!("start-{id}"),
            Provider::Kimi,
            "SessionStart",
            json!({"session_id":id}),
        )
        .await;
    }
    wait_for_count(&td.daemon, 2).await;
    td.stop().await;
    let collected = rows(&td.daemon, UsageFilter::default()).unwrap();
    assert!(collected.iter().all(|row| {
        row.time == RecordTime::Event(1_794_704_400_000)
            && row.details.model.as_deref() == Some("kimi-code/k3.1-pro")
    }));
    downgrade_to_version_1(&td.data_dir);
    fs::remove_file(wire("cleaned")).unwrap();
    let progress = |db: &Connection| -> Vec<(String, i64)> {
        let mut statement = db
            .prepare("SELECT checkpoint, pending FROM progress ORDER BY conversation_id")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let before = progress(&Connection::open(td.data_dir.join(FILE_NAME)).unwrap());

    let upgraded = Daemon::new(
        &td.data_dir,
        DaemonOptions {
            home_dir: Some(home),
            ..DaemonOptions::default()
        },
    )
    .unwrap();
    upgraded.start().await.unwrap();
    let unread = || {
        Connection::open(td.data_dir.join(FILE_NAME))
            .unwrap()
            .query_row(
                "SELECT count(*) FROM progress WHERE details_pending = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(-1)
    };
    wait_until(WAIT, || async {
        upgraded.usage_stats().status().state == CollectionState::Ready && unread() == 0
    })
    .await;
    let now = rows(&upgraded, UsageFilter::default()).unwrap();
    assert_eq!(
        without_details(now.clone()),
        without_details(collected.clone())
    );
    for row in &now {
        let expected = (row.counts.input == 1000).then_some("kimi-code/k3.1-pro");
        assert_eq!(row.details.model.as_deref(), expected);
    }
    let summary = upgraded
        .usage_stats()
        .summary(
            &[1_794_700_800_000, 1_794_787_200_000],
            tarmac_proto::UsageProjectFilter::All,
            None,
        )
        .unwrap();
    // 1,000 x $2 + 100 x $10 per million; the cleaned log's usage stays unpriced.
    assert_eq!(
        summary.totals.cost,
        Some(tarmac_proto::UsageCost {
            micro_usd: 3000,
            priced_tokens: 1100
        })
    );
    assert_eq!(summary.totals.usage.total_tokens, 3200);
    let models: Vec<_> = summary
        .by_model
        .unwrap()
        .into_iter()
        .map(|item| (item.model, item.totals.usage.total_tokens))
        .collect();
    assert_eq!(
        models,
        [(None, 2100), (Some("kimi-code/k3.1-pro".to_owned()), 1100)]
    );
    upgraded.stop().await;
    let after = progress(&Connection::open(td.data_dir.join(FILE_NAME)).unwrap());
    assert_eq!(after, before);
    assert!(td.data_dir.join("usage.sqlite3.v1.bak").is_file());
}
