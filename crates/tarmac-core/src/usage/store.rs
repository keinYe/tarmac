//! The daemon is the sole writer. Readers use separate, read-only WAL snapshots.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};
use tarmac_agents::usage::history::{
    ConversationKey, HistoryBatch, HistoryCheckpoint, HistorySource, RecordKey, RecordTime,
    UsageCounts, UsageDetails, UsageRecord,
};
use tarmac_proto::Provider;
use tarmac_sys::files;

use super::{ProjectFilter, StoredUsage, UsageDate, UsageFilter};

pub(super) const FILE_NAME: &str = "usage.sqlite3";
const APPLICATION_ID: i64 = 0x5441_5255;
const VERSION: i64 = 2;
/// The version 1 database, kept as it was before its upgrade.
const BACKUP_NAME: &str = "usage.sqlite3.v1.bak";
const BUSY_WAIT: Duration = Duration::from_millis(200);

const SCHEMA_V1: &str = "
    CREATE TABLE conversations (
        id INTEGER PRIMARY KEY,
        provider TEXT NOT NULL CHECK (provider IN ('claude', 'codex', 'kimi', 'agy')),
        source_namespace BLOB NOT NULL CHECK (length(source_namespace) = 32),
        native_id TEXT NOT NULL,
        has_rollout INTEGER NOT NULL DEFAULT 0 CHECK (has_rollout IN (0, 1)),
        UNIQUE (provider, source_namespace, native_id)
    ) STRICT;
    CREATE TABLE records (
        conversation_id INTEGER NOT NULL REFERENCES conversations(id),
        record_key TEXT NOT NULL,
        partial INTEGER NOT NULL CHECK (partial IN (0, 1)),
        timestamp_ms INTEGER,
        time_kind INTEGER NOT NULL CHECK (time_kind IN (0, 1, 2)),
        project_path TEXT,
        input_tokens INTEGER NOT NULL CHECK (input_tokens >= 0),
        output_tokens INTEGER NOT NULL CHECK (output_tokens >= 0),
        cache_read_tokens INTEGER NOT NULL CHECK (cache_read_tokens >= 0),
        cache_write_tokens INTEGER NOT NULL CHECK (cache_write_tokens >= 0),
        CHECK ((timestamp_ms IS NULL) = (time_kind = 0)),
        CHECK (cache_read_tokens + cache_write_tokens <= input_tokens),
        PRIMARY KEY (conversation_id, record_key)
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX records_date ON records (timestamp_ms);
    CREATE INDEX records_project_date ON records (project_path, timestamp_ms);
    CREATE TABLE progress (
        conversation_id INTEGER PRIMARY KEY REFERENCES conversations(id),
        source TEXT NOT NULL,
        pending INTEGER NOT NULL CHECK (pending IN (0, 1)),
        checkpoint TEXT
    ) STRICT;
    CREATE INDEX progress_pending ON progress (conversation_id) WHERE pending = 1;
";

/// A new database runs both steps, so it cannot differ from an upgraded one. Conversations
/// already collected by then have their logs reread for the new columns.
const UPGRADE_V2: &str = "
    ALTER TABLE records ADD COLUMN model TEXT;
    ALTER TABLE records ADD COLUMN cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0
        CHECK (cache_write_1h_tokens BETWEEN 0 AND cache_write_tokens);
    ALTER TABLE records ADD COLUMN fast INTEGER NOT NULL DEFAULT 0 CHECK (fast IN (0, 1));
    ALTER TABLE progress ADD COLUMN details_pending INTEGER NOT NULL DEFAULT 0
        CHECK (details_pending IN (0, 1));
    UPDATE progress SET details_pending = 1;
";

pub(super) struct UsageStore(Connection);

impl UsageStore {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        let resolved = resolve_database_path(path)?;
        let path = resolved.as_path();
        let has_sidecars = check_sidecars(path)?;
        let empty = match check_file(path)? {
            Some(0) | None if has_sidecars => {
                return Err("用量数据库为空或缺失，但留有 SQLite 辅助文件".to_owned());
            }
            Some(0) => true,
            Some(_) => {
                known_version(&open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?)?;
                false
            }
            None => {
                files::create_new_private(path).map_err(file_error)?;
                true
            }
        };
        let mut connection = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        if empty {
            // An interrupted creation can leave an empty placeholder. Check the header and
            // schema again inside the writer before initializing it.
            let (id, version) = identity(&connection)?;
            if (id, version) == (0, 0)
                && connection
                    .query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .map_err(db_error)?
                    == 0
            {
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_error)?;
                transaction.execute_batch(SCHEMA_V1).map_err(db_error)?;
                transaction.execute_batch(UPGRADE_V2).map_err(db_error)?;
                transaction
                    .pragma_update(None, "application_id", APPLICATION_ID)
                    .map_err(db_error)?;
                transaction
                    .pragma_update(None, "user_version", VERSION)
                    .map_err(db_error)?;
                transaction.commit().map_err(db_error)?;
                files::sync_directory(path.parent().expect("database is in the data directory"))
                    .map_err(file_error)?;
            }
        }
        let version = known_version(&connection)?;
        check_integrity(&connection)?;
        if version < VERSION {
            back_up(&connection, path)?;
            upgrade(&mut connection)?;
        }
        validate(&connection)?;
        // Verify the expected tables/columns even if a foreign database carries our header.
        connection
            .prepare(
                "SELECT c.id, c.provider, c.source_namespace, c.native_id, c.has_rollout,
                        r.record_key, r.partial, r.timestamp_ms, r.time_kind, r.project_path,
                        r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_write_tokens,
                        r.model, r.cache_write_1h_tokens, r.fast,
                        p.source, p.pending, p.checkpoint, p.details_pending
                 FROM conversations c JOIN records r ON r.conversation_id = c.id
                 JOIN progress p ON p.conversation_id = c.id LIMIT 0",
            )
            .map_err(db_error)?;
        let mode: String = connection
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .map_err(db_error)?;
        if mode != "wal" {
            return Err("无法启用用量数据库 WAL 日志".to_owned());
        }
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(db_error)?;
        Ok(Self(connection))
    }

    pub(super) fn pending_sources(&self) -> Result<Vec<HistorySource>, String> {
        self.sources("p.pending = 1")
    }

    /// Conversations collected before details were stored and not reread since.
    pub(super) fn detail_sources(&self) -> Result<Vec<HistorySource>, String> {
        self.sources("p.details_pending = 1")
    }

    fn sources(&self, condition: &str) -> Result<Vec<HistorySource>, String> {
        let mut statement = self
            .0
            .prepare(&format!(
                "SELECT p.source, c.provider, c.source_namespace, c.native_id
                 FROM progress p JOIN conversations c ON c.id = p.conversation_id
                 WHERE {condition} ORDER BY p.conversation_id"
            ))
            .map_err(db_error)?;
        let mut rows = statement.query([]).map_err(db_error)?;
        let mut sources = Vec::new();
        while let Some(row) = rows.next().map_err(db_error)? {
            let source: HistorySource = decode(
                row.get_ref(0)
                    .map_err(db_error)?
                    .as_str()
                    .map_err(|_| bad_metadata())?,
            )?;
            let key = &source.conversation;
            if provider_name(key.provider) != row.get::<_, String>(1).map_err(db_error)?
                || key.source_namespace[..] != row.get::<_, Vec<u8>>(2).map_err(db_error)?
                || key.native_id != row.get::<_, String>(3).map_err(db_error)?
            {
                return Err(bad_metadata());
            }
            sources.push(source);
        }
        Ok(sources)
    }

    pub(super) fn has_gaps(&self) -> Result<bool, String> {
        self.0
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM progress
                 WHERE json_extract(checkpoint, '$.has_gap') = 1)",
                [],
                |row| row.get(0),
            )
            .map_err(db_error)
    }

    pub(super) fn register(&mut self, source: &HistorySource) -> Result<(), String> {
        let transaction = self.0.transaction().map_err(db_error)?;
        let id = conversation_id(&transaction, &source.conversation)?;
        transaction
            .execute(
                "INSERT INTO progress (conversation_id, source, pending) VALUES (?1, ?2, 1)
                 ON CONFLICT (conversation_id) DO UPDATE SET source = excluded.source, pending = 1",
                params![id, encode(source)?],
            )
            .map_err(db_error)?;
        transaction.commit().map_err(db_error)
    }

    pub(super) fn checkpoint(
        &self,
        key: &ConversationKey,
    ) -> Result<Option<HistoryCheckpoint>, String> {
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT p.checkpoint FROM progress p JOIN conversations c ON p.conversation_id = c.id
                 WHERE c.provider = ?1 AND c.source_namespace = ?2 AND c.native_id = ?3",
            )
            .map_err(db_error)?;
        let checkpoint: Option<String> = statement
            .query_row(conversation_params(key), |row| row.get(0))
            .map_err(db_error)?;
        checkpoint.as_deref().map(decode).transpose()
    }

    pub(super) fn commit_batch(
        &mut self,
        key: &ConversationKey,
        batch: &HistoryBatch,
        finished: bool,
    ) -> Result<(), String> {
        let Some(checkpoint) = &batch.checkpoint else {
            return if batch.records.is_empty() && !finished {
                Ok(())
            } else {
                Err("用量批次缺少已核对的断点".to_owned())
            };
        };
        if &checkpoint.conversation != key {
            return Err("用量批次与对话不匹配".to_owned());
        }
        let transaction = self.0.transaction().map_err(db_error)?;
        let id = conversation_id(&transaction, key)?;
        for record in &batch.records {
            put_record(&transaction, id, record)?;
        }
        if key.provider == Provider::Codex && !batch.records.is_empty() {
            transaction
                .execute(
                    "UPDATE conversations SET has_rollout = 1 WHERE id = ?1",
                    [id],
                )
                .map_err(db_error)?;
        }
        let updated = transaction
            .execute(
                "UPDATE progress SET checkpoint = ?2, pending = ?3 WHERE conversation_id = ?1",
                params![id, encode(checkpoint)?, !finished],
            )
            .map_err(db_error)?;
        if updated != 1 {
            return Err("用量批次缺少已登记的来源".to_owned());
        }
        transaction.commit().map_err(db_error)
    }

    pub(super) fn complete_missing(&mut self, key: &ConversationKey) -> Result<(), String> {
        self.0
            .execute(
                "UPDATE progress SET pending = 0 WHERE conversation_id = (
                     SELECT id FROM conversations
                     WHERE provider = ?1 AND source_namespace = ?2 AND native_id = ?3
                 )",
                conversation_params(key),
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Fills in the details of records that are already stored. Only a record with the same key
    /// and counts is the same request; nothing else about it, or the collection progress, changes.
    pub(super) fn put_details(
        &mut self,
        key: &ConversationKey,
        records: &[UsageRecord],
        finished: bool,
    ) -> Result<(), String> {
        let transaction = self.0.transaction().map_err(db_error)?;
        let id = conversation_id(&transaction, key)?;
        for record in records {
            transaction
                .prepare_cached(
                    "UPDATE records SET model = ?3, cache_write_1h_tokens = ?4, fast = ?5
                     WHERE conversation_id = ?1 AND record_key = ?2
                         AND input_tokens = ?6 AND output_tokens = ?7
                         AND cache_read_tokens = ?8 AND cache_write_tokens = ?9",
                )
                .map_err(db_error)?
                .execute(params![
                    id,
                    encode(&record.key)?,
                    record.details.model,
                    record.details.cache_write_1h as i64,
                    record.details.fast,
                    record.counts.input as i64,
                    record.counts.output as i64,
                    record.counts.cache_read as i64,
                    record.counts.cache_write as i64,
                ])
                .map_err(db_error)?;
        }
        if finished {
            transaction
                .execute(
                    "UPDATE progress SET details_pending = 0 WHERE conversation_id = ?1",
                    [id],
                )
                .map_err(db_error)?;
        }
        transaction.commit().map_err(db_error)
    }

    pub(super) fn commit_hooks(
        &mut self,
        records: &[(ConversationKey, UsageRecord)],
    ) -> Result<(), String> {
        let transaction = self.0.transaction().map_err(db_error)?;
        for (key, record) in records {
            let id = conversation_id(&transaction, key)?;
            put_record(&transaction, id, record)?;
        }
        transaction.commit().map_err(db_error)
    }
}

fn put_record(transaction: &Transaction<'_>, id: i64, record: &UsageRecord) -> Result<(), String> {
    let key = encode(&record.key)?;
    let (time_kind, timestamp) = match record.time {
        RecordTime::Unknown => (0, None),
        RecordTime::Event(at) => (1, Some(at)),
        RecordTime::Observed(at) => (2, Some(at)),
    };
    let counts = record.counts;
    validate_counts(counts)?;
    let revise = matches!(record.key, RecordKey::Message(_) | RecordKey::Step(_));
    transaction
        .prepare_cached(
            "INSERT INTO records
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT (conversation_id, record_key) DO UPDATE SET
                 input_tokens = excluded.input_tokens, output_tokens = excluded.output_tokens,
                 cache_read_tokens = excluded.cache_read_tokens,
                 cache_write_tokens = excluded.cache_write_tokens,
                 model = excluded.model,
                 cache_write_1h_tokens = excluded.cache_write_1h_tokens,
                 fast = excluded.fast
             WHERE ?14",
        )
        .map_err(db_error)?
        .execute(params![
            id,
            key,
            !record.included(true),
            timestamp,
            time_kind,
            record.project_path,
            counts.input as i64,
            counts.output as i64,
            counts.cache_read as i64,
            counts.cache_write as i64,
            record.details.model,
            record.details.cache_write_1h as i64,
            record.details.fast,
            revise,
        ])
        .map_err(db_error)?;
    Ok(())
}

fn conversation_id(transaction: &Transaction<'_>, key: &ConversationKey) -> Result<i64, String> {
    transaction
        .prepare_cached(
            "INSERT INTO conversations (provider, source_namespace, native_id) VALUES (?1, ?2, ?3)
             ON CONFLICT (provider, source_namespace, native_id) DO NOTHING",
        )
        .map_err(db_error)?
        .execute(conversation_params(key))
        .map_err(db_error)?;
    transaction
        .prepare_cached(
            "SELECT id FROM conversations WHERE provider = ?1 AND source_namespace = ?2 AND native_id = ?3",
        )
        .map_err(db_error)?
        .query_row(conversation_params(key), |row| row.get(0))
        .map_err(db_error)
}

fn conversation_params(key: &ConversationKey) -> impl rusqlite::Params + '_ {
    (
        provider_name(key.provider),
        &key.source_namespace[..],
        &key.native_id,
    )
}

pub(super) fn visit(
    path: &Path,
    filter: UsageFilter<'_>,
    mut emit: impl FnMut(StoredUsage),
) -> Result<(), String> {
    let connection = open_snapshot(path)?;

    let index_hint = match (&filter.date, &filter.project) {
        (UsageDate::Range { .. }, ProjectFilter::Path(_)) => " INDEXED BY records_project_date",
        (UsageDate::Range { .. } | UsageDate::Unknown, _) => " INDEXED BY records_date",
        _ => "",
    };
    let mut query = format!(
        "SELECT c.provider, r.project_path, r.time_kind, r.timestamp_ms, r.partial,
                r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_write_tokens,
                r.model, r.cache_write_1h_tokens, r.fast
         FROM records r{index_hint} JOIN conversations c ON c.id = r.conversation_id
         WHERE (r.partial = 0 OR c.has_rollout = 0)"
    );
    let mut bindings = Vec::<rusqlite::types::Value>::new();
    match filter.date {
        UsageDate::All => {}
        UsageDate::Range { start_ms, end_ms } => {
            query.push_str(" AND r.timestamp_ms >= ? AND r.timestamp_ms < ?");
            bindings.extend([start_ms.into(), end_ms.into()]);
        }
        UsageDate::Unknown => query.push_str(" AND r.timestamp_ms IS NULL"),
    }
    match filter.project {
        ProjectFilter::All => {}
        ProjectFilter::Path(path) => {
            query.push_str(" AND r.project_path = ?");
            bindings.push(path.to_owned().into());
        }
        ProjectFilter::Unknown => query.push_str(" AND r.project_path IS NULL"),
    }
    if let Some(provider) = filter.provider {
        query.push_str(" AND c.provider = ?");
        bindings.push(provider_name(provider).to_owned().into());
    }
    let mut statement = connection.prepare(&query).map_err(db_error)?;
    let mut rows = statement
        .query(rusqlite::params_from_iter(bindings))
        .map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let provider = match row
            .get_ref(0)
            .map_err(db_error)?
            .as_str()
            .map_err(|_| bad_metadata())?
        {
            "claude" => Provider::Claude,
            "codex" => Provider::Codex,
            "kimi" => Provider::Kimi,
            "agy" => Provider::Agy,
            _ => return Err(bad_metadata()),
        };
        let time = match row.get(2).map_err(db_error)? {
            0 => RecordTime::Unknown,
            1 => RecordTime::Event(row.get(3).map_err(db_error)?),
            2 => RecordTime::Observed(row.get(3).map_err(db_error)?),
            _ => return Err(bad_metadata()),
        };
        let counts = UsageCounts {
            input: read_count(row, 5)?,
            output: read_count(row, 6)?,
            cache_read: read_count(row, 7)?,
            cache_write: read_count(row, 8)?,
        };
        validate_counts(counts)?;
        emit(StoredUsage {
            provider,
            project_path: row.get(1).map_err(db_error)?,
            time,
            partial: row.get(4).map_err(db_error)?,
            counts,
            details: UsageDetails {
                model: row.get(9).map_err(db_error)?,
                cache_write_1h: read_count(row, 10)?,
                fast: row.get(11).map_err(db_error)?,
            },
        });
    }
    Ok(())
}

pub(super) fn project_paths(path: &Path, after: Option<&str>) -> Result<Vec<String>, String> {
    let connection = open_snapshot(path)?;
    // Stored project paths are nonempty. Ask the index for only the next page and a lookahead.
    let mut statement = connection
        .prepare(
            "SELECT DISTINCT r.project_path
             FROM records r JOIN conversations c ON c.id = r.conversation_id
             WHERE r.project_path > ?1 AND (r.partial = 0 OR c.has_rollout = 0)
             ORDER BY r.project_path LIMIT 101",
        )
        .map_err(db_error)?;
    statement
        .query_map([after.unwrap_or_default()], |row| row.get(0))
        .map_err(db_error)?
        .collect::<Result<_, _>>()
        .map_err(db_error)
}

fn open_snapshot(path: &Path) -> Result<Connection, String> {
    let resolved = resolve_database_path(path)?;
    let path = resolved.as_path();
    check_sidecars(path)?;
    check_file(path)?.ok_or_else(|| "用量数据库尚未创建".to_owned())?;
    let connection = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    validate(&connection)?;
    Ok(connection)
}

fn read_count(row: &rusqlite::Row<'_>, column: usize) -> Result<u64, String> {
    u64::try_from(row.get::<_, i64>(column).map_err(db_error)?).map_err(|_| bad_metadata())
}

fn validate_counts(counts: UsageCounts) -> Result<(), String> {
    counts.total().map_err(|err| err.to_string())?;
    if counts.cache_read > counts.input || counts.cache_write > counts.input - counts.cache_read {
        return Err(bad_metadata());
    }
    Ok(())
}

fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
        Provider::Kimi => "kimi",
        Provider::Agy => "agy",
    }
}

fn resolve_database_path(path: &Path) -> Result<PathBuf, String> {
    let dir = path.parent().expect("database is in the data directory");
    if !files::is_private_owned_dir(dir) {
        return Err("用量数据库目录的类型或权限不安全".to_owned());
    }
    // SQLite's NOFOLLOW also rejects symlinks in ancestors. Resolve the validated
    // directory, then check the database and sidecars at their original leaf names.
    Ok(fs::canonicalize(dir)
        .map_err(file_error)?
        .join(path.file_name().expect("database has a filename")))
}

fn open(path: &Path, access: OpenFlags) -> Result<Connection, String> {
    let flags = access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let connection = Connection::open_with_flags(path, flags).map_err(db_error)?;
    connection.busy_timeout(BUSY_WAIT).map_err(db_error)?;
    connection
        .pragma_update(None, "trusted_schema", false)
        .map_err(db_error)?;
    connection
        .pragma_update(None, "foreign_keys", true)
        .map_err(db_error)?;
    Ok(connection)
}

fn identity(connection: &Connection) -> Result<(i64, i64), String> {
    let id = connection.pragma_query_value(None, "application_id", |row| row.get(0));
    let version = connection.pragma_query_value(None, "user_version", |row| row.get(0));
    Ok((id.map_err(db_error)?, version.map_err(db_error)?))
}

/// The version of a database this daemon can read, or upgrade and then read.
fn known_version(connection: &Connection) -> Result<i64, String> {
    let (id, version) = identity(connection)?;
    if id != APPLICATION_ID {
        return Err("文件不是 Tarmac 用量数据库".to_owned());
    }
    if !(1..=VERSION).contains(&version) {
        return Err(format!("不支持的用量数据库版本 {version}"));
    }
    Ok(version)
}

fn validate(connection: &Connection) -> Result<(), String> {
    match known_version(connection)? {
        VERSION => Ok(()),
        version => Err(format!("不支持的用量数据库版本 {version}")),
    }
}

fn check_integrity(connection: &Connection) -> Result<(), String> {
    let integrity: String = connection
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(db_error)?;
    if integrity != "ok" {
        return Err("用量数据库完整性检查失败".to_owned());
    }
    Ok(())
}

/// Keeps a readable copy of the version 1 database beside it. An existing copy is never
/// replaced; one that cannot be read stops the upgrade.
fn back_up(connection: &Connection, path: &Path) -> Result<(), String> {
    let backup = path.with_file_name(BACKUP_NAME);
    if check_file(&backup)?.is_some() {
        return check_backup(&backup);
    }
    // Only a finished copy gets the final name, so an interrupted one is never taken for it.
    let partial = path.with_file_name(format!("{BACKUP_NAME}.partial"));
    if check_file(&partial)?.is_some() {
        fs::remove_file(&partial).map_err(file_error)?;
    }
    files::create_new_private(&partial).map_err(file_error)?;
    let copied = copy_database(connection, &partial).and_then(|()| {
        fs::rename(&partial, &backup).map_err(file_error)?;
        files::sync_directory(path.parent().expect("database is in the data directory"))
            .map_err(file_error)
    });
    if copied.is_err() {
        let _ = fs::remove_file(&partial);
    }
    copied
}

fn copy_database(connection: &Connection, target: &Path) -> Result<(), String> {
    let mut copy = open(target, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    // One step copies everything, or reports a lock for the worker's next attempt.
    let step = Backup::new(connection, &mut copy)
        .and_then(|backup| backup.step(-1))
        .map_err(db_error)?;
    if step != StepResult::Done {
        return Err("用量数据库正被占用，暂时无法备份".to_owned());
    }
    // The copy inherits WAL mode. Make it a single file that needs no companions.
    copy.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))
        .map_err(db_error)?;
    copy.close().map_err(|(_, error)| db_error(error))?;
    check_backup(target)?;
    files::sync_file(target).map_err(file_error)
}

fn check_backup(path: &Path) -> Result<(), String> {
    let readable = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY).and_then(|copy| {
        check_integrity(&copy)?;
        known_version(&copy)
    });
    match readable {
        Ok(1) => Ok(()),
        _ => Err(format!("用量数据库升级前的备份 {BACKUP_NAME} 无法使用")),
    }
}

fn upgrade(connection: &mut Connection) -> Result<(), String> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    transaction.execute_batch(UPGRADE_V2).map_err(db_error)?;
    transaction
        .pragma_update(None, "user_version", VERSION)
        .map_err(db_error)?;
    transaction.commit().map_err(db_error)
}

fn check_sidecars(path: &Path) -> Result<bool, String> {
    let mut present = false;
    for name in [
        "usage.sqlite3-wal",
        "usage.sqlite3-shm",
        "usage.sqlite3-journal",
    ] {
        present |= check_file(&path.with_file_name(name))?.is_some();
    }
    Ok(present)
}

fn check_file(path: &Path) -> Result<Option<u64>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.is_file()
                && files::owned_by_current_user(&meta)
                && files::private_mode(&meta) =>
        {
            Ok(Some(meta.len()))
        }
        Ok(_) => Err("用量数据库文件的类型或权限不安全".to_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(file_error(error)),
    }
}

fn encode(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|_| bad_metadata())
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, String> {
    serde_json::from_str(value).map_err(|_| bad_metadata())
}

fn bad_metadata() -> String {
    "用量数据库的统计元数据无效".to_owned()
}

fn db_error(error: rusqlite::Error) -> String {
    // SQLite errors may include a path or offending value. Keep diagnostics structural.
    error.sqlite_error().map_or_else(bad_metadata, |code| {
        format!("用量数据库操作失败 (SQLite {})", code.extended_code)
    })
}

fn file_error(error: io::Error) -> String {
    format!("无法访问用量数据库文件 ({:?})", error.kind())
}

#[cfg(test)]
mod tests;
