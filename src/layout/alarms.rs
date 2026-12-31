//! The alarm index of either layout: in layout 1 an entry for each alarm
//! under `alarms/`, in layout 2 a database that workerd keeps as an object
//! of its own at `system/alarms/`. In both, each object's own database holds
//! its alarm, and the index only says when to wake which object.

use rusqlite::Connection;

use super::log;

/// workerd's own statements, copied by hand (`alarm_system.rs`, 1.20261229.1).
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

/// The rows of an index's `database`, by object.
pub fn rows(database: &[u8]) -> anyhow::Result<Vec<Row>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("alarms.sqlite");
    std::fs::write(&path, database)?;
    let connection = Connection::open(&path)?;
    let mut select = connection.prepare(
        "SELECT namespace, actor, due_ms, name, epoch FROM cluster_alarms ORDER BY namespace, actor",
    )?;
    let rows = select.query_map((), |row| {
        Ok(Row {
            id: (row.get(0)?, row.get(1)?),
            due_ms: row.get(2)?,
            name: row.get(3)?,
            epoch: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
