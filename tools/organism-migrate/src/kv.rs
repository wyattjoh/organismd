//! The pinned celld `js/services/kv.js` and workerd `server/kv/kv.js` schemas.
use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result, ensure};
use object_store::path::Path as Key;
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};

pub const CLASS: &str = "__KvNamespace";
pub const SOURCE_NAMESPACE: &str = "cells:v1:kv:__KvNamespace";
pub const TARGET_NAMESPACE: &str = "organism:kv";
pub const INLINE: usize = 64 * 1024;
pub const MAX_VALUE: usize = 25 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Blob {
    pub key: String,
    pub file: String,
    pub sha256: String,
    pub size: usize,
}

pub struct Entry {
    pub name: String,
    pub inline: Option<Vec<u8>>,
    pub blob: Option<(Key, String)>,
    pub size: usize,
    pub metadata: Option<String>,
    pub expiration: Option<i64>,
}

pub fn entries(path: &Path, app: &str, cell: &str, owner_epoch: u64) -> Result<Vec<Entry>> {
    read_entries(path, app, cell, owner_epoch).map_err(|error| {
        if error.is::<rusqlite::Error>() {
            anyhow::anyhow!("unsupported SQLite encoding in celld KV")
        } else {
            error
        }
    })
}

fn read_entries(path: &Path, app: &str, cell: &str, owner_epoch: u64) -> Result<Vec<Entry>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
    let unexpected: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE substr(tbl_name,1,4) <> '_cf_'
         AND NOT (type='table' AND name IN ('__kv','__kv_meta','_litestream_seq','_litestream_lock'))
         AND NOT (type='index' AND ((name='__kv_expires' AND tbl_name='__kv')
           OR (sql IS NULL AND tbl_name IN ('__kv','__kv_meta')))))",
        [],
        |row| row.get(0),
    )?;
    ensure!(!unexpected, "unexpected legacy KV schema objects");
    let columns = |table| -> rusqlite::Result<BTreeSet<String>> {
        db.prepare("SELECT name FROM pragma_table_xinfo(?1,'main')")?
            .query_map([table], |row| row.get(0))?
            .collect()
    };
    // celld-ltx maintains these tables; they contain no binding data.
    ensure!(
        columns("_litestream_seq")?
            .iter()
            .map(String::as_str)
            .eq(["id", "seq"])
            && columns("_litestream_lock")?
                .iter()
                .map(String::as_str)
                .eq(["id"]),
        "unsupported celld LTX schema in KV cell"
    );
    let fields = columns("__kv")?;
    let has_blob = fields.contains("blob_id");
    let has_size = fields.contains("size");
    let mut supported = BTreeSet::from(["name", "value", "tag", "metadata", "expires_at"]);
    if has_blob {
        supported.insert("blob_id");
    }
    if has_size {
        supported.insert("size");
    }
    ensure!(
        fields.iter().map(String::as_str).eq(supported),
        "unsupported legacy KV columns"
    );
    let meta = columns("__kv_meta")?;
    if !meta.is_empty() {
        ensure!(
            meta.iter().map(String::as_str).eq(["name", "value"]),
            "unsupported legacy KV metadata columns"
        );
        let bad: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM __kv_meta WHERE name IS NOT 'blob-sweep-due' OR value IS NOT 1)",
            [], |row| row.get(0),
        )?;
        ensure!(!bad, "unknown legacy KV housekeeping data");
    }
    let mut statement = db.prepare(&format!(
        "SELECT name, value, {}, {}, tag, metadata, expires_at FROM __kv ORDER BY name COLLATE BINARY",
        if has_blob { "blob_id" } else { "NULL" },
        if has_size { "size" } else { "length(value)" },
    ))?;
    let mut rows = statement.query([])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let inline: Option<Vec<u8>> = row.get(1)?;
        let reference: Option<String> = row.get(2)?;
        let size: usize = row.get(3)?;
        let tag: String = row.get(4)?;
        let metadata: Option<String> = row.get(5)?;
        let expiration: Option<i64> = row.get(6)?;
        ensure!(
            !name.is_empty() && name.len() <= 512 && name != "." && name != "..",
            "unsupported KV key"
        );
        ensure!(
            matches!(tag.as_str(), "text" | "bytes") && size <= MAX_VALUE,
            "unsupported KV value tag or size"
        );
        if let Some(metadata) = &metadata {
            ensure!(
                metadata.len() <= 1024
                    && serde_json::from_str::<serde_json::Value>(metadata).is_ok(),
                "invalid KV metadata"
            );
        }
        ensure!(
            expiration.is_none_or(|ms| (0..=9_007_199_254_740_991).contains(&ms)),
            "unrepresentable KV expiration"
        );
        let blob = match (&inline, reference) {
            (Some(bytes), None) if bytes.len() == size => None,
            (None, Some(reference)) if size > INLINE => {
                Some(source_blob(app, cell, owner_epoch, &reference)?)
            }
            _ => anyhow::bail!("invalid inline or external KV value"),
        };
        entries.push(Entry {
            name,
            inline,
            blob,
            size,
            metadata,
            expiration,
        });
    }
    Ok(entries)
}

fn source_blob(app: &str, cell: &str, owner_epoch: u64, reference: &str) -> Result<(Key, String)> {
    let (path, digest) = if let Some(v2) = reference.strip_prefix("v2:e") {
        let (epoch, digest) = v2
            .split_once(':')
            .context("invalid celld KV blob reference")?;
        let epoch = epoch
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0 && *n <= owner_epoch && n.to_string() == epoch)
            .context("invalid celld KV blob epoch")?;
        (
            format!("{app}/kv/blobs-v2/{cell}/e{epoch}/{digest}"),
            digest,
        )
    } else {
        (format!("{app}/kv/blobs/{cell}/{reference}"), reference)
    };
    ensure!(
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid celld KV blob digest"
    );
    Ok((Key::parse(path)?, digest.to_owned()))
}

pub fn target(path: &Path, entries: Vec<(Entry, Option<String>)>) -> Result<()> {
    write_target(path, entries).map_err(|_| anyhow::anyhow!("cannot write workerd KV schema"))
}

fn write_target(path: &Path, entries: Vec<(Entry, Option<String>)>) -> rusqlite::Result<()> {
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    db.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA journal_mode=DELETE;")?;
    let tx = db.transaction()?;
    tx.execute_batch(
        "CREATE TABLE entries (key TEXT PRIMARY KEY, value BLOB, blob TEXT, expiration INTEGER, metadata TEXT);
         CREATE INDEX entries_expiration ON entries(expiration);
         CREATE TABLE garbage (blob TEXT PRIMARY KEY, due INTEGER NOT NULL, key TEXT);
         CREATE TABLE clock (v INTEGER NOT NULL);
         INSERT INTO clock VALUES (0);
         CREATE TABLE schema (v INTEGER NOT NULL);
         INSERT INTO schema VALUES (1);",
    )?;
    for (entry, blob) in entries {
        let inline = if blob.is_none() { entry.inline } else { None };
        tx.execute(
            "INSERT INTO entries VALUES (?1, ?2, ?3, ?4, ?5)",
            params![entry.name, inline, blob, entry.expiration, entry.metadata],
        )?;
    }
    tx.commit()
}
