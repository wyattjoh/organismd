//! The alarm index of either layout: in layout 1 an entry for each alarm
//! under `alarms/`, in layout 2 a database that workerd keeps as an object
//! of its own at `system/alarms/`. In both, each object's own database holds
//! its alarm, and the index only says when to wake which object.

use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use rusqlite::config::DbConfig;

use super::log;

/// workerd's own statements, copied by hand to the letter, since
/// [`check_schema`] compares them (`alarm_system.rs`, 1.20261229.1).
pub const SCHEMA: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS cluster_alarms (
        namespace TEXT NOT NULL,
        actor TEXT NOT NULL,
        due_ms INTEGER NOT NULL,
        name BLOB,
        epoch INTEGER NOT NULL,
        seq INTEGER NOT NULL,
        owner_node TEXT,
        PRIMARY KEY (namespace, actor)
    ) WITHOUT ROWID;",
    "CREATE INDEX IF NOT EXISTS cluster_alarms_due
        ON cluster_alarms (due_ms);",
    "CREATE INDEX IF NOT EXISTS cluster_alarms_ns_due
        ON cluster_alarms (namespace, due_ms);",
];

/// An object, as both layouts key it: its namespace's hash and its id.
pub type Id = (String, String);

/// One alarm of layout 2's index. A conversion's rows have `seq` 0 and no
/// `owner_node`, as workerd's own have for an alarm it finds in an object it
/// opens, so that whatever the object does next wins over them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: Id,
    pub due_ms: i64,
    /// The object's name, if it was made from one.
    pub name: Option<Vec<u8>>,
    /// The object's epoch.
    pub epoch: i64,
}

/// SQLite's integers are signed; workerd clamps likewise.
pub fn clamp(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The object and the time of layout 1's entry
/// `alarms/<node>/<due>/<namespace>/<actor>[/<seq>]`.
pub fn parse_entry(key: &str) -> Option<(Id, u64)> {
    let mut parts = key.strip_prefix("alarms/")?.split('/').skip(1);
    let due = log::parse(parts.next()?, true)?;
    let id = (parts.next()?.to_string(), parts.next()?.to_string());
    if let Some(seq) = parts.next() {
        log::parse(seq, true)?;
    }
    parts.next().is_none().then_some((id, due))
}

/// The node that [`entry`]'s entries are under: no Instance's, each of which
/// takes a random one. workerd of layout 1 adopts the entries of a node that
/// has no `nodes/<node>.json` (`Index::orphans` in its `alarms.rs`).
pub const NODE: &str = "00000000000000000000000000000000";

/// The key of layout 1's entry for `row`, the `seq`-th (`Entry::key`). A
/// time before 1970 is 0, as workerd reads one (`nonneg_u64`).
pub fn entry(row: &Row, seq: u64) -> String {
    let due = log::ascending(u64::try_from(row.due_ms).unwrap_or(0));
    let ((namespace, actor), seq) = (&row.id, log::ascending(seq));
    format!("alarms/{NODE}/{due}/{namespace}/{actor}/{seq}")
}

/// The index of `rows` as a database file, the WAL checkpointed into it.
pub fn database(rows: &[Row]) -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("alarms.sqlite");
    let mut connection = Connection::open(&path)?;
    connection.pragma_update(None, "page_size", 4096)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    for statement in SCHEMA {
        connection.execute_batch(statement)?;
    }
    let transaction = connection.transaction()?;
    {
        let mut insert = transaction
            .prepare("INSERT INTO cluster_alarms VALUES (?1, ?2, ?3, ?4, ?5, 0, NULL)")?;
        for row in rows {
            let (namespace, actor) = &row.id;
            insert.execute((namespace, actor, row.due_ms, &row.name, row.epoch))?;
        }
    }
    transaction.commit()?;
    connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", (), |row| {
        match row.get::<_, i64>(0)? {
            0 => Ok(()),
            _ => Err(rusqlite::Error::ExecuteReturnedResults),
        }
    })?;
    connection.close().map_err(|(_, error)| error)?;
    Ok(std::fs::read(&path)?)
}

/// The rows of an index that workerd wrote, by object, once SQLite finds its
/// `database` sound. None for a database without the table, which workerd
/// creates when it opens one (`SystemAlarmsDb::open`).
pub fn sound_rows(database: &[u8]) -> anyhow::Result<Vec<Row>> {
    if database.is_empty() {
        return Ok(Vec::new());
    }
    let (_dir, connection) = open_copy(database)?;
    let found: String = connection.query_row("PRAGMA integrity_check(1)", (), |row| row.get(0))?;
    // What it found can quote the schema, which the App can write.
    anyhow::ensure!(found == "ok", "its database is damaged");
    let tables: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = 'cluster_alarms'",
        (),
        |row| row.get(0),
    )?;
    if tables == 0 {
        return Ok(Vec::new());
    }
    read_rows(&connection, log::LIMIT)
}

/// The longest that SQLite may be at work on an index: one of 1 GiB takes far
/// less.
const TIME_LIMIT: Duration = Duration::from_secs(300);

/// Opens a database that the App may have made: no value of it may take more
/// than 1 MiB, no statement of its schema more than 4 KiB, and SQLite gives up
/// after `limit`. It looks at the time only between two of its steps, and one
/// can compute for minutes, so [`open_copy`] lets no schema but workerd's run.
pub fn open(path: &Path, limit: Duration) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    let deadline = Instant::now() + limit;
    connection.progress_handler(100_000, Some(move || Instant::now() > deadline));
    connection.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, 1 << 20);
    connection.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_SQL_LENGTH, 4096);
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    Ok(connection)
}

const OTHER_SCHEMA: &str = "its schema is not workerd's";

/// Whether a database file's schema has no more entries than workerd's, seen
/// without SQLite, which reads all of any schema before its first statement.
/// workerd's fits on the first page: a leaf (13) with a cell for each entry,
/// after the file's header of 100 bytes.
fn has_few_schema_entries(database: &[u8]) -> bool {
    match database.get(100..105) {
        Some(&[kind, _, _, high, low]) => {
            kind == 13 && usize::from(u16::from_be_bytes([high, low])) <= SCHEMA.len()
        }
        _ => false,
    }
}

/// Refuses any schema that holds more than workerd's own statements make. One
/// with less is of a workerd that died between two of them.
fn check_schema(connection: &Connection) -> anyhow::Result<()> {
    type Item = (String, String, String, String);
    let schema_of = |connection: &Connection| -> rusqlite::Result<Vec<Item>> {
        connection
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_schema")?
            .query_map((), |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect()
    };
    let model = Connection::open_in_memory()?;
    model.execute_batch(&SCHEMA.concat())?;
    let expected = schema_of(&model)?;
    let found = schema_of(connection).map_err(|error| {
        let error = anyhow::Error::from(error);
        // SQLite's words can quote the schema, which the App can write.
        if is_local(&error) {
            error
        } else {
            anyhow::anyhow!(OTHER_SCHEMA)
        }
    })?;
    anyhow::ensure!(
        found.iter().all(|item| expected.contains(item)),
        OTHER_SCHEMA
    );
    Ok(())
}

/// [`open`]s `database` as a file in a directory of its own, which has to
/// outlive the connection, once its schema is found to be workerd's.
pub fn open_copy(database: &[u8]) -> anyhow::Result<(tempfile::TempDir, Connection)> {
    anyhow::ensure!(has_few_schema_entries(database), OTHER_SCHEMA);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("alarms.sqlite");
    std::fs::write(&path, database)?;
    let connection = open(&path, TIME_LIMIT)?;
    check_schema(&connection)?;
    // The file can ask for a cache of any size, here 64 MiB.
    connection.pragma_update(None, "cache_size", -65_536)?;
    Ok((dir, connection))
}

/// Whether [`sound_rows`] failed for want of disk or memory here, which says
/// nothing about the database.
pub fn is_local(error: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{CannotOpen, DiskFull, OutOfMemory, SystemIoFailure};
    let code =
        (error.downcast_ref::<rusqlite::Error>()).and_then(|error| error.sqlite_error_code());
    error.is::<std::io::Error>()
        || matches!(
            code,
            Some(CannotOpen | DiskFull | OutOfMemory | SystemIoFailure)
        )
}

/// The rows of an index's `database`, by object.
pub fn rows(database: &[u8]) -> anyhow::Result<Vec<Row>> {
    rows_within(database, log::LIMIT)
}

/// [`rows`], refusing them once they take more than `limit` bytes.
pub fn rows_within(database: &[u8], limit: u64) -> anyhow::Result<Vec<Row>> {
    let (_dir, connection) = open_copy(database)?;
    read_rows(&connection, limit)
}

fn read_rows(connection: &Connection, limit: u64) -> anyhow::Result<Vec<Row>> {
    let mut select =
        connection.prepare("SELECT namespace, actor, due_ms, name, epoch FROM cluster_alarms")?;
    let rows = select.query_map((), |row| {
        Ok(Row {
            id: (row.get(0)?, row.get(1)?),
            due_ms: row.get(2)?,
            name: row.get(3)?,
            epoch: row.get(4)?,
        })
    })?;
    let mut taken = 0;
    let mut read = Vec::new();
    for row in rows {
        let row = row?;
        let ((namespace, actor), name) = (&row.id, row.name.as_deref().unwrap_or_default());
        taken += (size_of::<Row>() + namespace.len() + actor.len() + name.len()) as u64;
        anyhow::ensure!(taken <= limit, "its rows are over the limit");
        read.push(row);
    }
    // Not by SQLite, which would write every row to the disk before the first
    // is counted.
    read.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(read)
}
