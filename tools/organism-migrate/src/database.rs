use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::Path;

use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

#[derive(Serialize)]
pub(crate) struct Fingerprint {
    pub rows: BTreeMap<String, u64>,
    pub sha256: String,
    pub sqlite_sha256: String,
}

pub(crate) fn inspect(path: &Path, is_kv: bool) -> Result<Fingerprint> {
    // SQLite errors can contain database content (e.g. a malformed schema).
    inspect_private(path, is_kv).map_err(|error| {
        if error.is::<rusqlite::Error>() {
            anyhow::anyhow!("cannot read or validate restored SQLite database")
        } else {
            error
        }
    })
}

fn inspect_private(path: &Path, is_kv: bool) -> Result<Fingerprint> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // Sorting the canonical rows must not spill plaintext into a shared temp directory.
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
    let integrity = db.query_row("PRAGMA integrity_check(1)", [], |row| {
        row.get::<_, String>(0)
    })?;
    ensure!(
        integrity == "ok",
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

    if is_kv && counts.contains_key("__kv") {
        // A missing S3 blob must not make a dangling SQLite reference look inline.
        let has_reference_column: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo('__kv','main') WHERE name='blob_id')",
            [],
            |row| row.get(0),
        )?;
        if has_reference_column {
            let has_reference: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM __kv WHERE blob_id IS NOT NULL)",
                [],
                |row| row.get(0),
            )?;
            ensure!(
                !has_reference,
                "blob-backed KV capture is not implemented; export refused rather than omitting data"
            );
        }
    }

    let mut file = File::open(path)?;
    let mut file_digest = Sha256::new();
    io::copy(&mut file, &mut DigestWriter(&mut file_digest))?;
    Ok(Fingerprint {
        rows: counts,
        sha256: format!("{:x}", dump.finalize()),
        sqlite_sha256: format!("{:x}", file_digest.finalize()),
    })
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
