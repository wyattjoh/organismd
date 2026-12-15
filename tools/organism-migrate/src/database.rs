use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::Path;

use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use sha2::{Digest as _, Sha256};

pub(crate) struct Fingerprint {
    pub rows: BTreeMap<String, u64>,
    pub sha256: String,
    pub sqlite_sha256: String,
}

pub(crate) fn inspect(path: &Path) -> Result<Fingerprint> {
    // SQLite errors can contain database content (e.g. a malformed schema).
    inspect_private(path).map_err(|error| {
        if error.is::<rusqlite::Error>() {
            anyhow::anyhow!("cannot read or validate restored SQLite database")
        } else {
            error
        }
    })
}

fn inspect_private(path: &Path) -> Result<Fingerprint> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // Sorting the canonical rows must not spill plaintext into a shared temp directory.
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
    ensure!(
        integrity_check(path)? == "ok",
        "restored SQLite database failed integrity check"
    );

    let mut schema = db.prepare(
        "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name COLLATE BINARY",
    )?;
    let mut entries = schema.query([])?;
    let mut dump = Sha256::new();
    dump.update(b"organism-celld-sqlite-dump-v1\0");
    for query in ["PRAGMA user_version", "PRAGMA application_id"] {
        dump.update(
            db.query_row(query, [], |row| row.get::<_, i64>(0))?
                .to_be_bytes(),
        );
    }
    let mut counts = BTreeMap::new();
    while let Some(entry) = entries.next()? {
        let kind: String = entry.get(0)?;
        let name: String = entry.get(1)?;
        dump.update(b"S");
        for column in 0..4 {
            value(&mut dump, entry.get_ref(column)?);
        }
        if kind == "table" {
            counts.insert(name.clone(), dump_table(&db, &name, &mut dump)?);
        }
    }
    if counts.get("_cf_FACETS").is_some_and(|count| *count != 0) {
        anyhow::bail!("facets are not supported (embedded facet images)");
    }
    ensure!(
        counts.contains_key("_cf_KV"),
        "missing celld storage schema; legacy schema is not supported"
    );
    let legacy: u64 = db.query_row(
        "SELECT count(*) FROM _cf_KV WHERE typeof(v) = 'text'",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        legacy == 0,
        "found {legacy} legacy TEXT values in _cf_KV; export refused"
    );
    let unsupported: u64 = db.query_row(
        "SELECT count(*) FROM _cf_KV WHERE typeof(v) NOT IN ('text', 'blob')",
        [],
        |row| row.get(0),
    )?;
    ensure!(unsupported == 0, "unsupported storage encoding in _cf_KV");

    let mut file = File::open(path)?;
    let mut file_digest = Sha256::new();
    io::copy(&mut file, &mut DigestWriter(&mut file_digest))?;
    Ok(Fingerprint {
        rows: counts,
        sha256: format!("{:x}", dump.finalize()),
        sqlite_sha256: format!("{:x}", file_digest.finalize()),
    })
}

/// SQLite 3.45's FTS5 xIntegrity checks its index by running the
/// 'integrity-check' command, an INSERT, so it fails on a read-only
/// connection. Check through a writable one inside a transaction that is
/// rolled back, so the private image is never changed.
fn integrity_check(path: &Path) -> rusqlite::Result<String> {
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")?;
    let tx = db.transaction()?;
    let integrity = tx.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
    tx.rollback()?;
    Ok(integrity)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Object,
    Kv,
    D1,
    Queue,
    Workflow,
    Cron,
}

pub(crate) const MAX_ALARM_MS: i64 = i64::MAX / 1_000_000;

/// Pinned workerd util/sqlite-metadata: key 1 stores signed Unix nanoseconds.
pub(crate) fn seed_alarm(db: &Connection, at_ms: i64) -> Result<()> {
    ensure!(
        (1..=MAX_ALARM_MS).contains(&at_ms),
        "alarm time out of workerd range"
    );
    db.execute_batch("CREATE TABLE _cf_METADATA (key INTEGER PRIMARY KEY, value BLOB);")?;
    db.execute(
        "INSERT INTO _cf_METADATA VALUES(1, ?1)",
        [at_ms * 1_000_000],
    )?;
    Ok(())
}

pub(crate) struct Converted {
    pub name: Option<String>,
    pub alarm_ms: Option<i64>,
}

/// Rewrite only celld's internal tables; leave application SQL, rowids, and
/// opaque structured-clone bytes unchanged.
pub(crate) fn convert(path: &Path, scope: &str, kind: Kind) -> Result<Converted> {
    (|| {
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=OFF; PRAGMA journal_mode=DELETE;")?;
        let tx = db.transaction()?;
        let app_schema = |db: &Connection| -> rusqlite::Result<Vec<(String, Option<String>)>> {
            db.prepare("SELECT name, sql FROM sqlite_schema WHERE lower(substr(tbl_name,1,4)) <> '_cf_'
                AND (NOT ?1 OR tbl_name NOT IN ('_litestream_seq','_litestream_lock')) ORDER BY name COLLATE BINARY")?
                .query_map([matches!(kind, Kind::D1 | Kind::Workflow)], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        };
        let schema = app_schema(&tx)?;
        let (name, alarm) = inspect_internal(&tx, scope, kind)?;
        let alarm_ms = if alarm && kind == Kind::Object {
            Some(tx.query_row("SELECT at_ms FROM _cf_ALARM", [], |row| row.get(0))?)
        } else {
            None
        };
        tx.execute_batch(
            "ALTER TABLE _cf_KV RENAME TO _cf_celld_KV;
             CREATE TABLE _cf_KV (key TEXT PRIMARY KEY, value BLOB) WITHOUT ROWID;
             INSERT INTO _cf_KV SELECT k,v FROM _cf_celld_KV;
             DROP TABLE _cf_celld_KV;
             DROP TABLE _cf_METADATA;
             DROP TABLE _cf_ALARM;
             DROP TABLE _cf_FACETS;
             DROP TABLE IF EXISTS _cf_WAKE;",
        )?;
        if let Some(at_ms) = alarm_ms {
            ensure!(name.as_deref() != Some(""), "empty actor name cannot be carried by the workerd alarm index");
            seed_alarm(&tx, at_ms)?;
        }
        if matches!(kind, Kind::D1 | Kind::Workflow) {
            // The celld SQL authorizer reserves these LTX operational tables.
            tx.execute_batch("DROP TABLE IF EXISTS _litestream_seq; DROP TABLE IF EXISTS _litestream_lock;")?;
        }
        ensure!(app_schema(&tx)? == schema, "conversion would change application SQL schema");
        let integrity: String = tx.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
        ensure!(integrity == "ok", "converted SQLite database failed integrity check");
        tx.commit()?;
        Ok(Converted { name, alarm_ms })
    })().map_err(|error: anyhow::Error| {
        if error.is::<rusqlite::Error>() {
            anyhow::anyhow!("cannot convert celld SQLite schema to workerd")
        } else {
            error
        }
    })
}

/// Validate the reserved Cron state without converting it or seeding its tick.
pub(crate) fn validate_cron(path: &Path, scope: &str) -> Result<()> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
    let (name, _) = inspect_internal(&db, scope, Kind::Cron)?;
    ensure!(
        name.is_none(),
        "reserved celld Cron cell cannot have an actor name"
    );
    Ok(())
}

fn inspect_internal(db: &Connection, scope: &str, kind: Kind) -> Result<(Option<String>, bool)> {
    use rusqlite::OptionalExtension as _;

    let unknown: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
         WHERE (lower(substr(name,1,4))='_cf_' OR lower(substr(tbl_name,1,4))='_cf_')
         AND NOT (type='table' AND name IN ('_cf_KV','_cf_ALARM','_cf_METADATA','_cf_FACETS','_cf_WAKE'))
         AND NOT (type='index' AND sql IS NULL AND tbl_name IN ('_cf_KV','_cf_ALARM','_cf_METADATA','_cf_FACETS','_cf_WAKE'))
         AND NOT (type='trigger' AND tbl_name='_cf_ALARM' AND name IN ('_cf_WAKE_insert','_cf_WAKE_update','_cf_WAKE_delete')))",
        [], |row| row.get(0),
    )?;
    ensure!(!unknown, "unsupported celld internal schema");
    for (table, columns) in [
        ("_cf_KV", "scope,k,v"),
        ("_cf_METADATA", "scope,actor_name"),
        ("_cf_ALARM", "scope,at_ms,retry,counted_retry,generation"),
        ("_cf_FACETS", "scope,path,image"),
        ("_cf_WAKE", "scope,epoch,sequence,at_ms"),
    ] {
        let actual: Option<String> = db.query_row(
            "SELECT group_concat(name, ',') FROM (SELECT name FROM pragma_table_xinfo(?1, 'main') ORDER BY cid)",
            [table], |row| row.get(0),
        )?;
        ensure!(
            actual.as_deref() == Some(columns) || (table == "_cf_WAKE" && actual.is_none()),
            "unsupported celld internal columns"
        );
    }
    let facets: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM _cf_FACETS)", [], |row| {
        row.get(0)
    })?;
    ensure!(!facets, "facets are not supported");
    let alarm: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM _cf_ALARM)", [], |row| {
        row.get(0)
    })?;
    if matches!(kind, Kind::Kv | Kind::D1 | Kind::Queue | Kind::Cron) {
        let kv: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM _cf_KV)", [], |row| row.get(0))?;
        ensure!(!kv, "unexpected bundled actor internal KV state");
    }
    if kind == Kind::D1 {
        ensure!(!alarm, "pending celld alarms are not supported for D1");
    }
    if alarm {
        // Celld retries replace the due time. Their original alarm and
        // retry state cannot be represented by workerd's cold index.
        // The generation itself is a signed SQLite random() token.
        let unexpected: bool = db.query_row(
            "SELECT (SELECT count(*) FROM _cf_ALARM) <> 1
                OR EXISTS(SELECT 1 FROM _cf_ALARM WHERE scope COLLATE BINARY IS NOT ?1 OR typeof(at_ms) <> 'integer'
                OR (?2 AND (typeof(retry) <> 'integer' OR retry IS NOT 0
                   OR typeof(counted_retry) <> 'integer' OR counted_retry IS NOT 0
                   OR typeof(generation) <> 'integer'))
                OR (?3 AND (at_ms <= 0 OR typeof(retry) <> 'integer' OR retry < 0
                   OR typeof(counted_retry) <> 'integer' OR counted_retry < 0
                   OR counted_retry > retry OR typeof(generation) <> 'integer')))",
            rusqlite::params![scope, !matches!(kind, Kind::Kv | Kind::Cron), kind == Kind::Cron], |row| row.get(0),
        )?;
        ensure!(!unexpected, "unexpected or retried celld alarm state");
    }

    let wake: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='_cf_WAKE')",
        [],
        |row| row.get(0),
    )?;
    if wake {
        let active: bool = db.query_row(
            "SELECT (SELECT count(*) FROM _cf_WAKE) > 1
             OR (?2 AND NOT EXISTS(SELECT 1 FROM _cf_WAKE))
             OR EXISTS(SELECT 1 FROM _cf_WAKE WHERE scope COLLATE BINARY IS NOT ?1
               OR at_ms IS NOT (SELECT at_ms FROM _cf_ALARM)
               OR typeof(epoch) <> 'text' OR length(epoch) <> 16
               OR epoch GLOB '*[^0-9a-f]*' OR epoch = '0000000000000000'
               OR typeof(sequence) <> 'integer' OR sequence < 0)",
            rusqlite::params![scope, alarm],
            |row| row.get(0),
        )?;
        ensure!(
            !active,
            "active or unexpected celld wake records are not supported"
        );
    }
    let foreign_scope: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM _cf_KV WHERE typeof(scope) <> 'text' OR scope <> ?1 OR typeof(k) <> 'text' OR typeof(v) <> 'blob')
         OR (SELECT count(*) FROM _cf_METADATA) > 1
         OR EXISTS(SELECT 1 FROM _cf_METADATA WHERE typeof(scope) <> 'text' OR scope COLLATE BINARY <> ?1 OR typeof(actor_name) <> 'text')",
        [scope], |row| row.get(0),
    )?;
    ensure!(
        !foreign_scope,
        "unexpected scope or encoding in celld internal rows"
    );
    let name = db
        .query_row(
            "SELECT actor_name FROM _cf_METADATA WHERE scope=?1",
            [scope],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok((name, alarm))
}

fn dump_table(db: &Connection, name: &str, digest: &mut Sha256) -> Result<u64> {
    let table = format!("main.{}", quote(name));
    let visible = db.prepare(&format!("SELECT * FROM {table} LIMIT 0"))?;
    let mut columns = visible
        .column_names()
        .iter()
        .map(|name| format!("t.{}", quote(name)))
        .collect::<Vec<_>>();
    let without_rowid: bool = db.query_row(
        "SELECT wr FROM pragma_table_list WHERE schema='main' AND name=?1 COLLATE BINARY",
        [name],
        |row| row.get(0),
    )?;
    if !without_rowid {
        let mut info = db.prepare("SELECT name FROM pragma_table_xinfo(?1,'main')")?;
        let names = info
            .query_map([name], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // SQLite exposes the row identity through any of these unshadowed
        // aliases, even if a user column has taken the name `rowid`.
        if let Some(alias) = ["rowid", "_rowid_", "oid"]
            .into_iter()
            .find(|alias| !names.iter().any(|name| name.eq_ignore_ascii_case(alias)))
        {
            columns.insert(0, format!("t.{alias}"));
        }
    }
    let width = columns.len();
    let order = columns
        .iter()
        .map(|col| format!("typeof({col}), {col} COLLATE BINARY"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut stmt = db.prepare(&format!(
        "SELECT {} FROM {table} AS t ORDER BY {order}",
        columns.join(", ")
    ))?;
    digest.update(b"T");
    digest.update((width as u64).to_be_bytes());
    let mut rows = stmt.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        digest.update(b"R");
        for col in 0..width {
            value(digest, row.get_ref(col)?);
        }
        count += 1;
    }
    digest.update(b"E");
    Ok(count)
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn value(digest: &mut Sha256, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => digest.update(b"N"),
        ValueRef::Integer(n) => {
            digest.update(b"I");
            digest.update(n.to_be_bytes());
        }
        ValueRef::Real(n) => {
            digest.update(b"F");
            digest.update((if n == 0.0 { 0.0 } else { n }).to_be_bytes());
        }
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            digest.update(if matches!(value, ValueRef::Text(_)) {
                b"S"
            } else {
                b"B"
            });
            digest.update((bytes.len() as u64).to_be_bytes());
            digest.update(bytes);
        }
    }
}

struct DigestWriter<'a>(&'a mut Sha256);

impl io::Write for DigestWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A celld cell whose App uses FTS5 (twitter-bookmarks' item_search), in
    // the WAL mode celld leaves restored images in.
    #[test]
    fn inspects_a_wal_image_with_an_fts5_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE _cf_KV (scope TEXT, k TEXT, v TEXT, PRIMARY KEY(scope,k));
             CREATE VIRTUAL TABLE item_search USING fts5(content, tokenize='unicode61');
             INSERT INTO item_search(content) VALUES ('fixture bookmark');
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
        drop(db);
        let before = format!("{:x}", Sha256::digest(std::fs::read(&path).unwrap()));
        let fingerprint = inspect(&path).unwrap();
        assert_eq!(fingerprint.rows["item_search"], 1);
        assert_eq!(
            fingerprint.sqlite_sha256, before,
            "inspect must not change the image"
        );
    }
}
