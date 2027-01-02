//! The ledger: one embedded SQLite database (WAL) under the state directory. A record references
//! its Kind, contract and project by id, and the `envelopes` view joins them back into the record
//! every reader sees. The delivery outbox and the contract catalog live beside the records. Writers
//! return errors; only the lifecycle-hook boundary converts them to notices so telemetry cannot
//! block a tool call.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};

use crate::model::RecordMetadata;
use crate::{Config, Envelope, ProjectRef};

/// The number a store this build creates is stamped with (`PRAGMA user_version`). Each layout takes
/// its own number, so a build meets a store another layout holds with a refusal that names it,
/// never with the first statement that fails on it ([`layout`]).
pub const DATABASE_VERSION: i64 = 1;

/// The schema a fresh store is created with, and an empty read is answered from. A Kind, a contract
/// and a project repeat across most records, so each is stored once and referenced by id.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS projects (
    id INTEGER PRIMARY KEY, key TEXT NOT NULL, label TEXT NOT NULL, UNIQUE (key, label)
);
CREATE TABLE IF NOT EXISTS records (
    id INTEGER PRIMARY KEY,
    kind_id INTEGER NOT NULL REFERENCES kinds (id),
    occurred_seconds INTEGER NOT NULL, occurred_nanos INTEGER NOT NULL, ts TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    contract_id INTEGER REFERENCES contracts (id), kind_version INTEGER,
    record_id TEXT UNIQUE, observed_at TEXT, project_id INTEGER REFERENCES projects (id),
    source TEXT, run_id TEXT, correlation_id TEXT, projection INTEGER NOT NULL,
    payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_records_kind_time ON records (kind_id, occurred_seconds, occurred_nanos);
CREATE VIEW IF NOT EXISTS envelopes AS SELECT
    r.id, k.name AS kind, r.ts, r.occurred_seconds, r.occurred_nanos, r.schema_version, r.payload,
    r.projection, r.record_id, r.observed_at, p.key AS project_key, p.label AS project_label,
    r.source, r.run_id, r.correlation_id, r.kind_version, c.schema_id
FROM records r JOIN kinds k ON k.id = r.kind_id
LEFT JOIN contracts c ON c.id = r.contract_id LEFT JOIN projects p ON p.id = r.project_id;";

/// The `envelopes` columns [`envelope`] reads, in its order, from the view aliased `e`.
pub const ENVELOPE_COLUMNS: &str = "e.ts, e.kind, e.schema_version, e.payload, e.projection, \
    e.record_id, e.observed_at, e.project_key, e.project_label, e.source, e.run_id, \
    e.correlation_id, e.kind_version, e.schema_id";

/// The record a row of [`ENVELOPE_COLUMNS`] holds.
pub fn envelope(row: &rusqlite::Row<'_>) -> rusqlite::Result<Envelope> {
    let payload: String = row.get(3)?;
    Ok(Envelope {
        ts: row.get(0)?,
        kind: row.get(1)?,
        schema_version: row.get(2)?,
        payload: serde_json::from_str(&payload).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
        })?,
        metadata: RecordMetadata {
            projection: row.get(4)?,
            record_id: row.get(5)?,
            observed_at: row.get(6)?,
            project: row
                .get::<_, Option<String>>(7)?
                .zip(row.get(8)?)
                .map(|(key, label)| ProjectRef { key, label }),
            source: row.get(9)?,
            run_id: row.get(10)?,
            correlation_id: row.get(11)?,
            kind_version: row.get(12)?,
            schema_id: row.get(13)?,
        },
    })
}

fn storage(error: impl std::fmt::Display) -> crate::Error {
    crate::Error::Storage(error.to_string())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WriteReceipt {
    pub record_id: Option<String>,
    pub delivery: crate::outbox::Enqueued,
}

pub fn build_sink(cfg: &Config, registry: &crate::Registry) -> SqliteSink {
    SqliteSink::with_exports(
        cfg.database(),
        cfg.export
            .as_ref()
            .map(|e| e.targets.clone())
            .unwrap_or_default(),
        registry,
    )
}

/// One ledger, told from any other at its path. How far a source has been read holds only for the
/// ledger its records went to, so a reader keeps this beside its position and starts over in
/// another one. A new ledger has a number of its own, since on Windows its file can look the same as
/// the one moved away; a backup restored over a ledger has that ledger's number but is another file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerId {
    number: i32,
    file: crate::jsonl::FileId,
}

impl LedgerId {
    /// The ledger `cfg` names, or `None` where there is none yet.
    pub fn of(cfg: &Config) -> Option<Self> {
        let path = cfg.database();
        let file = crate::jsonl::FileId::of(&std::fs::metadata(&path).ok()?);
        let number = read(&path)
            .ok()?
            .pragma_query_value(None, "application_id", |row| row.get(0))
            .ok()?;
        Some(Self { number, file })
    }
}

/// Whether a store this build can write: one [`read`] accepts, since the first write creates the
/// schema in a store that has none.
pub fn write_readiness(path: &Path) -> crate::Result<()> {
    read(path).map(drop)
}

/// The ledger opened read-only at this build's schema. A store without a records table — absent,
/// or created and not yet initialized by its first writer — reads as the empty ledger, as a fresh
/// file would; one holding records under another layout is refused with the error a write gets.
pub(crate) fn read(path: &Path) -> crate::Result<Connection> {
    if path.try_exists().map_err(storage)? {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        match layout(&conn)? {
            Layout::Empty => {}
            Layout::Current => return Ok(conn),
            Layout::Other(version) => return Err(unsupported(version)),
        }
    }
    empty()
}

/// What a store file holds, as this build reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// No records table yet: a new file, or one its first writer has not initialized.
    Empty,
    /// The layout this build reads and writes, under [`DATABASE_VERSION`].
    Current,
    /// A records table under another number.
    Other(i64),
}

/// The layout of the store `conn` opens. The stamp and the records table are read in one statement,
/// from one snapshot: read apart, a first writer committing between the reads would show its table
/// under the stamp from before its commit.
fn layout(conn: &Connection) -> crate::Result<Layout> {
    let (version, records): (i64, bool) = conn.query_row(
        "SELECT (SELECT user_version FROM pragma_user_version),
                 EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'records')",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if version > DATABASE_VERSION {
        return Err(newer(version));
    }
    Ok(match version {
        _ if !records => Layout::Empty,
        DATABASE_VERSION => Layout::Current,
        other => Layout::Other(other),
    })
}

fn unsupported(version: i64) -> crate::Error {
    storage(format!(
        "SQLite schema {version} is not one this build created (it reads {DATABASE_VERSION}); to start a new store, stop the receiver (`hatel service --remove` if the service runs it) and move telemetry.db aside with its -wal and -shm files"
    ))
}

/// Open an initialized, supported ledger for writing without creating an absent database.
pub fn open_existing(path: &Path, timeout: std::time::Duration) -> crate::Result<Connection> {
    let conn = connect(
        path,
        OpenFlags::default().difference(OpenFlags::SQLITE_OPEN_CREATE),
        timeout,
    )?;
    match layout(&conn)? {
        Layout::Current => enable_wal(&conn, timeout)?,
        Layout::Empty => return Err(storage("SQLite ledger is not initialized")),
        Layout::Other(version) => return Err(unsupported(version)),
    }
    Ok(conn)
}

fn connect(
    path: &Path,
    flags: OpenFlags,
    timeout: std::time::Duration,
) -> crate::Result<Connection> {
    if flags.contains(OpenFlags::SQLITE_OPEN_CREATE)
        && let Some(parent) = path.parent()
    {
        crate::config::create_state_dir(parent).map_err(storage)?;
    }
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(timeout)?;
    if conn.is_readonly(rusqlite::MAIN_DB)? {
        return Err(storage(format!(
            "SQLite ledger {} is read-only; a sandbox must allow writes to it and to its -wal, -shm and -journal files",
            path.display()
        )));
    }
    crate::query::functions(&conn)?;
    Ok(conn)
}

/// A store this build initializes is owner-only; one that already holds the schema keeps the mode
/// its owner gave it. SQLite creates the WAL and shared-memory files with the database's mode, so
/// this runs before the WAL switch creates them. It changes the mode by path: closing a separately
/// opened descriptor would release the locks this process's connections hold.
#[cfg(unix)]
fn make_private(path: &Path) -> crate::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(storage)
}

#[cfg(not(unix))]
fn make_private(_path: &Path) -> crate::Result<()> {
    Ok(())
}

/// How long a writer waits for another one's lock. A slow disk stretches every commit by its fsync
/// and parallel tool calls queue their hooks behind one another, so a writer can wait through
/// several commits. A shorter wait would lose its record to save time nothing is spending: the hook
/// is wired asynchronously, so no tool call waits on it.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A fresh file starts in rollback mode, and switching it to WAL needs the database to itself, so
/// SQLite answers a concurrent switch with BUSY at once instead of waiting on the busy timeout.
/// Once one switch lands the mode is stored in the file, so retrying lets every first writer
/// through.
fn enable_wal(conn: &Connection, timeout: std::time::Duration) -> crate::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
            Ok(mode) if mode == "wal" => return Ok(()),
            Ok(mode) => {
                return Err(storage(format!(
                    "SQLite refused WAL mode: journal_mode={mode}"
                )));
            }
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::DatabaseBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn newer(version: i64) -> crate::Error {
    storage(format!(
        "SQLite schema {version} is newer than supported {DATABASE_VERSION}"
    ))
}

/// Create the schema in a store that has none. A store holding records under another layout is
/// refused rather than altered: a hook writing on every lifecycle event must never convert data.
fn initialize(conn: &mut Connection) -> crate::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match layout(&tx)? {
        Layout::Empty => {
            tx.execute_batch(crate::catalog::SCHEMA)?;
            tx.execute_batch(SCHEMA)?;
            tx.execute_batch(crate::outbox::SCHEMA)?;
            tx.pragma_update(None, "user_version", DATABASE_VERSION)?;
            let number = uuid::Uuid::new_v4().as_fields().0.cast_signed();
            tx.pragma_update(None, "application_id", number)?;
        }
        Layout::Current => {}
        Layout::Other(version) => return Err(unsupported(version)),
    }
    tx.commit().map_err(crate::Error::from)
}

/// An empty in-memory ledger at the current schema, which answers a read of a store that has
/// never been written exactly as an empty file would.
pub(crate) fn empty() -> crate::Result<Connection> {
    let mut conn = Connection::open_in_memory()?;
    initialize(&mut conn)?;
    crate::query::functions(&conn)?;
    Ok(conn)
}

pub(crate) fn record_by_id(conn: &Connection, id: &str) -> crate::Result<Envelope> {
    conn.query_row(
        &format!("SELECT {ENVELOPE_COLUMNS} FROM envelopes e WHERE e.record_id = ?1"),
        [id],
        envelope,
    )
    .map_err(crate::Error::from)
}

/// Every Kind the ledger holds records for, sorted — an exact statement about storage, which is
/// what lets a diagnostic compare what was collected against what the current registry can read.
///
/// A store that has never been written yields an empty list; one that cannot be read yields an
/// error, because "nothing was collected" and "nothing could be looked at" are the two answers a
/// diagnostic must never confuse.
pub fn stored_kinds(cfg: &Config) -> std::io::Result<Vec<String>> {
    let conn = read(&cfg.database()).map_err(std::io::Error::other)?;
    let io = |e: rusqlite::Error| std::io::Error::other(crate::Error::from(e));
    let mut stmt = conn
        .prepare(
            "SELECT name FROM kinds k WHERE EXISTS (SELECT 1 FROM records WHERE kind_id = k.id) \
             ORDER BY name",
        )
        .map_err(io)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(io)?;
    rows.collect::<rusqlite::Result<Vec<String>>>().map_err(io)
}

/// What the ledger occupies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    /// The database file and its write-ahead log, in bytes.
    pub bytes: u64,
    /// The records each Kind holds, most first.
    pub records: Vec<(String, i64)>,
}

/// Measure the ledger. Counting reads only the Kind index, not the records themselves.
pub fn usage(cfg: &Config) -> crate::Result<Usage> {
    let path = cfg.database();
    let conn = read(&path)?;
    let mut stmt = conn.prepare(
        "SELECT k.name, COUNT(*) FROM records r JOIN kinds k ON k.id = r.kind_id \
             GROUP BY r.kind_id ORDER BY 2 DESC, 1",
    )?;
    let records = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut wal = path.clone().into_os_string();
    wal.push("-wal");
    let bytes = file_len(&path).map_err(storage)? + file_len(Path::new(&wal)).map_err(storage)?;
    Ok(Usage { bytes, records })
}

fn file_len(path: &Path) -> std::io::Result<u64> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

/// The sessions that recorded `kind` at or after `since` (epoch seconds), each with its earliest
/// such occurrence. A session is named by the payload's `session_id`; a record without one names
/// none.
pub fn sessions_since(
    cfg: &Config,
    kind: &str,
    since: i64,
) -> crate::Result<std::collections::BTreeMap<String, i64>> {
    let conn = read(&cfg.database())?;
    let mut stmt = conn.prepare(
        "SELECT json_extract(payload, '$.session_id'), MIN(occurred_seconds) FROM records \
             WHERE kind_id = (SELECT id FROM kinds WHERE name = ?1) AND occurred_seconds >= ?2 \
             AND typeof(json_extract(payload, '$.session_id')) = 'text' \
             GROUP BY json_extract(payload, '$.session_id')",
    )?;
    stmt.query_map(rusqlite::params![kind, since], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?
    .collect::<rusqlite::Result<_>>()
    .map_err(crate::Error::from)
}

/// When the ledger last recorded an occurrence of `kind`, in epoch seconds, or `None` when it holds
/// none or cannot say. How long a kind nothing writes any more is kept follows from it
/// ([`Config::stored_until`]).
pub fn last_written(cfg: &Config, kind: &str) -> Option<i64> {
    let conn = read(&cfg.database()).ok()?;
    conn.query_row(
        "SELECT occurred_seconds FROM records WHERE kind_id = (SELECT id FROM kinds WHERE name = ?1) \
         ORDER BY occurred_seconds DESC LIMIT 1",
        [kind],
        |row| row.get(0),
    )
    .ok()
}

/// Rows deleted per DELETE statement during the retention sweep. Batching keeps each writer-lock
/// window short, so a first sweep over a months-old backlog can't hold the WAL write lock long
/// enough to starve concurrent hook inserts.
const PRUNE_BATCH: i64 = 5_000;

/// Pages one incremental-vacuum step returns to the file system. Each step is its own write
/// transaction, so a writer waits for one step at most rather than for the whole reclaim.
const RECLAIM_PAGES: u32 = 1_024;

/// Remove records that occurred before their Kind's retention horizon, with their delivery
/// references and the queue capacity they held, then return the freed pages to the file system. Destructive, so it
/// belongs to exactly one caller: the receiver (which holds the single-writer state lock) — never
/// the hook, and never a read path. Returns rows deleted; a missing DB is zero, and any error is
/// logged (fail-open) rather than propagated.
pub fn prune(cfg: &Config, retention: &crate::config::Retention) -> usize {
    let path = cfg.database();
    if !path.exists() {
        return 0;
    }
    let result = (|| -> crate::Result<usize> {
        let mut conn = open_existing(&path, BUSY_TIMEOUT)?;
        conn.execute_batch("CREATE TEMP TABLE prune_records (id INTEGER PRIMARY KEY);")?;
        let kinds = conn
            .prepare("SELECT id, name FROM kinds")?
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut total = 0;
        for (kind_id, kind) in kinds {
            total += prune_kind(&mut conn, kind_id, retention.cutoff_for(&kind))?;
        }
        reclaim(&conn)?;
        Ok(total)
    })();
    match result {
        Ok(count) => count,
        Err(error) => {
            eprintln!("hatel: sqlite retention failed: {error}");
            0
        }
    }
}

fn prune_kind(conn: &mut Connection, kind_id: i64, cutoff: i64) -> rusqlite::Result<usize> {
    let mut total = 0;
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM prune_records", [])?;
        let count = tx.execute(
            "INSERT INTO prune_records SELECT id FROM records \
             WHERE kind_id = ?1 AND occurred_seconds < ?2 LIMIT ?3",
            rusqlite::params![kind_id, cutoff, PRUNE_BATCH],
        )?;
        if count == 0 {
            tx.commit()?;
            return Ok(total);
        }
        let pending = tx
            .prepare(
                "SELECT d.destination, COUNT(*), SUM(d.size_bytes) FROM deliveries d \
                 JOIN records r ON r.record_id = d.record_id \
                 WHERE r.id IN (SELECT id FROM prune_records) AND d.status = 'pending' \
                 GROUP BY d.destination",
            )?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (destination, count, bytes) in pending {
            tx.execute(
                "UPDATE delivery_queues SET pending_records = pending_records - ?1, \
                 pending_bytes = pending_bytes - ?2 WHERE destination = ?3",
                rusqlite::params![count, bytes, destination],
            )?;
        }
        tx.execute(
            "DELETE FROM deliveries WHERE record_id IN \
             (SELECT record_id FROM records WHERE id IN (SELECT id FROM prune_records))",
            [],
        )?;
        tx.execute(
            "DELETE FROM records WHERE id IN (SELECT id FROM prune_records)",
            [],
        )?;
        tx.commit()?;
        total += count;
    }
}

/// Return free pages to the file system in [`RECLAIM_PAGES`] steps until none are left, or until a
/// step frees nothing, as in a file created without incremental auto-vacuum.
fn reclaim(conn: &Connection) -> rusqlite::Result<()> {
    let free = || conn.query_row("PRAGMA freelist_count", [], |r| r.get::<_, i64>(0));
    loop {
        let before = free()?;
        if before == 0 {
            return Ok(());
        }
        let mut step = conn.prepare(&format!("PRAGMA incremental_vacuum({RECLAIM_PAGES})"))?;
        let mut pages = step.raw_query();
        while pages.next()?.is_some() {}
        if free()? == before {
            return Ok(());
        }
    }
}

pub struct SqliteSink {
    conn: crate::Result<Connection>,
    targets: Vec<crate::ExportTarget>,
    registry: crate::Registry,
}

impl SqliteSink {
    pub fn open(path: PathBuf, registry: &crate::Registry) -> Self {
        Self {
            conn: Self::init(&path),
            targets: Vec::new(),
            registry: registry.clone(),
        }
    }

    pub fn with_exports(
        path: PathBuf,
        targets: Vec<crate::ExportTarget>,
        registry: &crate::Registry,
    ) -> Self {
        let mut sink = Self::open(path, registry);
        sink.targets = targets;
        sink
    }

    fn init(path: &Path) -> crate::Result<Connection> {
        let mut conn = connect(path, OpenFlags::default(), BUSY_TIMEOUT)?;
        match layout(&conn)? {
            Layout::Current => enable_wal(&conn, BUSY_TIMEOUT)?,
            Layout::Other(version) => return Err(unsupported(version)),
            Layout::Empty => {
                // The retention sweep returns deleted records' pages through incremental vacuum.
                // SQLite fixes the auto-vacuum mode when it writes the first page, which the WAL
                // switch does.
                conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
                make_private(path)?;
                enable_wal(&conn, BUSY_TIMEOUT)?;
                initialize(&mut conn)?;
            }
        }
        Ok(conn)
    }

    pub fn write_record(&mut self, env: &Envelope) -> crate::Result<WriteReceipt> {
        let conn = self.conn.as_mut().map_err(|e| e.clone())?;
        // Immediate, because the ids looked up first decide what is inserted: a deferred
        // transaction that read before another writer committed could not take the write lock.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(delivery) = insert(&tx, &self.registry, &self.targets, env)? else {
            let id = env.metadata.record_id.as_deref().ok_or_else(|| {
                crate::Error::InvalidPayload("duplicate record without id".into())
            })?;
            let stored = record_by_id(&tx, id)?;
            if !env.same_record(&stored) {
                return Err(crate::Error::InvalidPayload(
                    "record id already describes different data".into(),
                ));
            }
            tx.commit()?;
            return Ok(WriteReceipt {
                record_id: Some(id.into()),
                delivery: Default::default(),
            });
        };
        tx.commit()?;
        Ok(WriteReceipt {
            record_id: env.metadata.record_id.clone(),
            delivery,
        })
    }

    /// Write records that each carry a stable id, [`WRITE_BATCH`] to a transaction, keeping
    /// whatever the ledger already holds under an id: the first write of an id owns it. A source
    /// that presents one occurrence more than once records it once this way — a transcript read
    /// again, or a forked session's copy of its parent's history, whose session differs from the
    /// original's. Returns how many records were new and what their delivery queues accepted.
    pub fn write_new(&mut self, envs: &[Envelope]) -> crate::Result<NewRecords> {
        let conn = self.conn.as_mut().map_err(|e| e.clone())?;
        let mut written = NewRecords::default();
        for batch in envs.chunks(WRITE_BATCH) {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for env in batch {
                if env.metadata.record_id.is_none() {
                    return Err(crate::Error::InvalidPayload(
                        "a record written once per id needs an id".into(),
                    ));
                }
                if let Some(delivery) = insert(&tx, &self.registry, &self.targets, env)? {
                    written.records += 1;
                    written.delivery.queued += delivery.queued;
                    written.delivery.not_queued += delivery.not_queued;
                }
            }
            tx.commit()?;
        }
        Ok(written)
    }
}

/// Records [`SqliteSink::write_new`] commits in one transaction: enough that a long transcript is
/// not one commit per response, few enough that a concurrent hook waits one batch at most.
pub const WRITE_BATCH: usize = 500;

#[derive(Debug, Clone, Default)]
pub struct NewRecords {
    pub records: usize,
    pub delivery: crate::outbox::Enqueued,
}

/// Insert `env` and queue its deliveries, or `None` when its id is already stored.
fn insert(
    tx: &rusqlite::Transaction<'_>,
    registry: &crate::Registry,
    targets: &[crate::ExportTarget],
    env: &Envelope,
) -> crate::Result<Option<crate::outbox::Enqueued>> {
    let payload = serde_json::to_string(&env.payload).map_err(storage)?;
    let occurred = env
        .ts
        .parse::<jiff::Timestamp>()
        .map_err(|_| crate::Error::InvalidPayload("invalid record timestamp".into()))?;
    let (seconds, nanos) = crate::model::timestamp_parts(occurred);
    let kind_id = crate::catalog::kind_id(tx, &env.kind)?;
    let contract_id = crate::catalog::contract_id(tx, registry, env, kind_id)?;
    let project_id = env
        .metadata
        .project
        .as_ref()
        .map(|project| project_id(tx, project))
        .transpose()?;
    let m = &env.metadata;
    let inserted = tx.execute(
        "INSERT INTO records (kind_id, occurred_seconds, occurred_nanos, ts, schema_version, \
             contract_id, kind_version, record_id, observed_at, project_id, source, run_id, \
             correlation_id, projection, payload) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15) \
             ON CONFLICT DO NOTHING",
        rusqlite::params![
            kind_id,
            seconds,
            nanos,
            env.ts,
            env.schema_version,
            contract_id,
            m.kind_version,
            m.record_id,
            m.observed_at,
            project_id,
            m.source,
            m.run_id,
            m.correlation_id,
            m.projection,
            payload,
        ],
    )?;
    if inserted == 0 {
        return Ok(None);
    }
    crate::outbox::enqueue(tx, env, targets, crate::now_epoch())
        .map(Some)
        .map_err(crate::Error::from)
}

fn project_id(conn: &Connection, project: &ProjectRef) -> rusqlite::Result<i64> {
    let key = [&project.key, &project.label];
    let stored = conn
        .query_row(
            "SELECT id FROM projects WHERE key = ?1 AND label = ?2",
            key,
            |r| r.get(0),
        )
        .optional()?;
    match stored {
        Some(id) => Ok(id),
        None => conn.query_row(
            "INSERT INTO projects (key, label) VALUES (?1, ?2) RETURNING id",
            key,
            |r| r.get(0),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_another_sink_preserves_process_locks() {
        const DATABASE: &str = "HATEL_TEST_LOCK_DATABASE";
        if let Some(path) = std::env::var_os(DATABASE) {
            let conn = Connection::open(path).unwrap();
            conn.busy_timeout(std::time::Duration::ZERO).unwrap();
            conn.pragma_update(None, "locking_mode", "EXCLUSIVE")
                .unwrap();
            let result = conn.query_row("SELECT COUNT(*) FROM records", [], |r| r.get::<_, i64>(0));
            assert!(
                matches!(result, Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::DatabaseBusy),
                "another process must not take exclusive access to a live ledger"
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.db");
        let first = SqliteSink::init(&path).unwrap();
        let second = SqliteSink::init(&path).unwrap();
        let third = open_existing(&path, BUSY_TIMEOUT).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sink::tests::opening_another_sink_preserves_process_locks",
                "--nocapture",
            ])
            .env(DATABASE, &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        drop(second);
        drop(third);
        first
            .execute("INSERT INTO kinds(name) VALUES ('sample')", [])
            .unwrap();
        drop(first);
        let conn = Connection::open(path).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM kinds", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_store_is_private_and_an_existing_one_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.db");
        let conn = SqliteSink::init(&path).unwrap();
        for name in ["telemetry.db", "telemetry.db-wal", "telemetry.db-shm"] {
            assert_eq!(mode(&dir.path().join(name)), 0o600, "{name}");
        }
        drop(conn);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        drop(SqliteSink::init(&path).unwrap());
        drop(open_existing(&path, BUSY_TIMEOUT).unwrap());
        assert_eq!(mode(&path), 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_store_stays_read_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let initialized = dir.path().join("initialized.db");
        drop(SqliteSink::init(&initialized).unwrap());
        let uninitialized = dir.path().join("uninitialized.db");
        std::fs::write(&uninitialized, []).unwrap();
        for path in [initialized, uninitialized] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
            assert!(open_existing(&path, BUSY_TIMEOUT).is_err());
            assert!(SqliteSink::init(&path).is_err());
            assert!(read(&path).is_ok());
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                0o400,
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn an_existing_rollback_store_is_opened_in_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.db");
        let conn = SqliteSink::init(&path).unwrap();
        conn.execute("INSERT INTO kinds(name) VALUES ('sample')", [])
            .unwrap();
        drop(conn);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
        drop(conn);

        let reader = read(&path).unwrap();
        assert_eq!(
            reader
                .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                .unwrap(),
            "delete"
        );
        drop(reader);
        let writer = SqliteSink::init(&path).unwrap();
        assert_eq!(
            writer
                .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                .unwrap(),
            "wal"
        );
        assert_eq!(
            writer
                .query_row("SELECT name FROM kinds", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "sample"
        );
        assert_eq!(
            writer
                .pragma_query_value(None, "auto_vacuum", |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn an_unsupported_wal_mode_is_rejected() {
        let conn = Connection::open_in_memory().unwrap();
        let error = enable_wal(&conn, BUSY_TIMEOUT).unwrap_err();
        assert!(error.to_string().contains("memory"), "{error}");
    }

    #[test]
    fn an_unsupported_layout_keeps_its_journal_mode() {
        for version in [0, DATABASE_VERSION + 1] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("telemetry.db");
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE records(value TEXT)")
                .unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
            drop(conn);
            assert!(SqliteSink::init(&path).is_err());
            assert!(open_existing(&path, BUSY_TIMEOUT).is_err());
            let conn = Connection::open(path).unwrap();
            assert_eq!(
                conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                    .unwrap(),
                "delete"
            );
            assert_eq!(
                conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                    .unwrap(),
                version
            );
        }
    }

    #[test]
    fn an_existing_writer_never_creates_or_initializes_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent/telemetry.db");
        assert!(open_existing(&path, BUSY_TIMEOUT).is_err());
        assert!(!path.parent().unwrap().exists());
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        std::fs::write(&path, []).unwrap();
        let error = open_existing(&path, BUSY_TIMEOUT).unwrap_err();
        assert!(error.to_string().contains("not initialized"), "{error}");
        assert_eq!(std::fs::metadata(path).unwrap().len(), 0);
    }

    #[test]
    fn an_existing_writer_honors_its_timeout_and_restores_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.db");
        drop(SqliteSink::init(&path).unwrap());
        let blocker = Connection::open(&path).unwrap();
        blocker
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        blocker
            .execute_batch("BEGIN; SELECT COUNT(*) FROM records")
            .unwrap();
        let error = open_existing(&path, std::time::Duration::ZERO).unwrap_err();
        assert!(error.to_string().contains("Error code 5:"), "{error}");
        blocker.execute_batch("ROLLBACK").unwrap();
        drop(blocker);
        let writer = open_existing(&path, std::time::Duration::from_millis(100)).unwrap();
        assert_eq!(
            writer
                .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                .unwrap(),
            "wal"
        );
        assert_eq!(
            writer
                .pragma_query_value(None, "busy_timeout", |r| r.get::<_, i64>(0))
                .unwrap(),
            100
        );
    }

    /// A store's number is how a build tells which layout it holds, so a layout change that keeps
    /// the number reaches a build as the first statement that fails on the other layout. When this
    /// fails because the layout changed, give the new layout the next `DATABASE_VERSION`, add a
    /// command that converts the layout it replaces in place in one transaction, have
    /// `scripts/install.sh` run it before it restarts the receiver, and record the new fingerprint.
    /// An edit that leaves the layout as it was, such as spacing, records the new fingerprint
    /// alone. Hooks never convert data.
    #[test]
    fn each_layout_has_its_own_number() {
        let layout = [crate::catalog::SCHEMA, SCHEMA, crate::outbox::SCHEMA].concat();
        assert_eq!(
            (
                DATABASE_VERSION,
                blake3::hash(layout.as_bytes()).to_hex().to_string()
            ),
            (
                1,
                "541d825768685e2e21014fa742a54407132c8c261af2a008da382799e6915676".to_string()
            )
        );
    }
}
