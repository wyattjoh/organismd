use std::borrow::Cow;
use std::path::Path;

use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, params};

pub(crate) const CLASS: &str = "__Queue";
pub(crate) const SOURCE_NAMESPACE: &str = "cells:v1:queue:__Queue";
pub(crate) const TARGET_NAMESPACE: &str = "organism:queues";

// Pinned workerd server/queues/queues.js, including its delivery indexes.
const TARGET_SCHEMA: &str = "
CREATE TABLE _cf_KV (key TEXT PRIMARY KEY, value BLOB) WITHOUT ROWID;
CREATE TABLE messages (
  seq INTEGER PRIMARY KEY,
  id TEXT NOT NULL,
  format INTEGER NOT NULL,
  body BLOB NOT NULL,
  size INTEGER NOT NULL,
  timestamp REAL NOT NULL,
  visible_at REAL NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  dead INTEGER NOT NULL DEFAULT 0,
  lease INTEGER,
  leased_until REAL
);
CREATE INDEX visible ON messages (visible_at, seq) WHERE lease IS NULL AND dead = 0;
CREATE INDEX buried ON messages (visible_at) WHERE lease IS NULL AND dead = 1;
CREATE INDEX leased ON messages (lease) WHERE lease IS NOT NULL;
CREATE INDEX retried ON messages (visible_at) WHERE lease IS NULL AND dead = 0 AND attempts > 0;
CREATE INDEX age ON messages (timestamp);";

pub(crate) fn target(path: &Path, source: &Path, name: &str) -> Result<Option<i64>> {
    convert(path, source, name).map_err(|error| {
        if error.is::<rusqlite::Error>() {
            anyhow::anyhow!("cannot convert celld Queue SQLite schema to workerd")
        } else {
            error
        }
    })
}

fn convert(path: &Path, source: &Path, name: &str) -> Result<Option<i64>> {
    ensure!(
        !name.is_empty()
            && name.len() <= 255
            && !matches!(name, "." | "..")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.:$".contains(&b)),
        "invalid celld Queue name"
    );
    let old = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    old.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")?;
    validate(&old)?;
    let mut new = Connection::open(path)?;
    new.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")?;
    let tx = new.transaction()?;
    tx.execute_batch(TARGET_SCHEMA)?;
    tx.execute(
        "INSERT INTO _cf_KV VALUES ('queue', ?1)",
        [queue_name_value(name)],
    )?;
    let mut earliest = None::<i64>;
    {
        let mut select = old.prepare(
            "SELECT seq,id,content_type,body,size,enqueued_at,visible_at FROM __queue_messages ORDER BY seq",
        )?;
        let mut rows = select.query([])?;
        let mut insert = tx.prepare("INSERT INTO messages (seq,id,format,body,size,timestamp,visible_at) VALUES (?1,?2,?3,?4,?5,?6,?7)")?;
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let id: String = row.get(1)?;
            let kind: String = row.get(2)?;
            let value = row.get_ref(3)?;
            let body = value
                .as_blob()
                .map_err(|_| anyhow::anyhow!("invalid celld Queue body type"))?;
            let size: i64 = row.get(4)?;
            let timestamp: i64 = row.get(5)?;
            let visible_at: i64 = row.get(6)?;
            ensure!(
                seq > 0
                    && !id.is_empty()
                    && size == body.len() as i64
                    && size <= 128_000
                    && timestamp > 0
                    && (timestamp..=crate::database::MAX_ALARM_MS).contains(&visible_at),
                "invalid celld Queue message data"
            );
            earliest = Some(earliest.map_or(visible_at, |at| at.min(visible_at)));
            // Text and JSON wire bytes match. Stock workerd's raw bytes
            // format delivers ArrayBuffer, whereas celld delivers Uint8Array.
            // Use serializedBody for that known type, not for opaque __sc_encode.
            let (format, body) = match kind.as_str() {
                "text" if std::str::from_utf8(body).is_ok() => (1, Cow::Borrowed(body)),
                "json"
                    if serde_json::from_slice::<serde::de::IgnoredAny>(body).is_ok()
                        && std::str::from_utf8(body).is_ok() =>
                {
                    (2, Cow::Borrowed(body))
                }
                "bytes" => (0, Cow::Owned(byte_view_value(body))),
                _ => anyhow::bail!("unsupported celld Queue message encoding"),
            };
            // Keep the payload size used for backlog metrics, not the V8 framing length.
            insert.execute(params![
                seq,
                id,
                format,
                body.as_ref(),
                size,
                timestamp,
                visible_at
            ])?;
        }
    }
    // Wake a nonempty shard at its first visibility time, not at a legacy
    // broker's wakeup. The stock Queue pump schedules later work itself.
    if let Some(at_ms) = earliest {
        crate::database::seed_alarm(&tx, at_ms)?;
    }
    tx.commit()?;
    Ok(earliest)
}

fn validate(db: &Connection) -> Result<()> {
    // Only the pinned broker's tables are convertible. Source secondary
    // indexes, triggers, counters and the AUTOINCREMENT high-water mark are
    // not part of workerd's representation.
    let supported: bool = db.query_row(
        "SELECT NOT EXISTS (
           SELECT 1 FROM pragma_table_list WHERE schema='main' AND name <> 'sqlite_schema'
             AND (type <> 'table' OR name NOT IN
               ('_cf_KV','_litestream_seq','_litestream_lock','sqlite_sequence',
                '__queue_messages','__queue_meta','__queue_stats','__queue_transfer_receipts')))
           AND (SELECT count(*) FROM pragma_table_list WHERE schema='main' AND name IN
               ('__queue_messages','__queue_meta','__queue_stats','__queue_transfer_receipts')) = 4
           AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name IS NOT '__queue_messages')",
        [],
        |r| r.get(0),
    )?;
    ensure!(supported, "unsupported celld Queue schema");
    for (table, columns) in [
        (
            "__queue_messages",
            "seq,id,body,content_type,size,enqueued_at,visible_at,attempts,lease_id,lease_generation,leased_until,purge_on_settle,dlq_target,dlq_transfer_id,transfer_kind,dead_letter_source",
        ),
        ("__queue_meta", "name,value"),
        (
            "__queue_stats",
            "id,stored_count,backlog_count,backlog_bytes,oldest_message_timestamp",
        ),
        (
            "__queue_transfer_receipts",
            "transfer_id,message_id,dead_letter_source,expires_at",
        ),
    ] {
        let actual: String = db.query_row(
            "SELECT group_concat(name, ',') FROM (SELECT name FROM pragma_table_xinfo(?1,'main') ORDER BY cid)",
            [table], |r| r.get(0),
        )?;
        ensure!(actual == columns, "unsupported celld Queue columns");
    }
    let mut unsupported = Vec::new();
    for (sql, state) in [
        (
            "SELECT EXISTS(SELECT 1 FROM __queue_meta)",
            "paused or custom configuration",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM __queue_messages WHERE lease_id IS NOT NULL OR leased_until IS NOT NULL OR purge_on_settle IS NOT 0)",
            "leased or purging messages",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM __queue_messages WHERE attempts IS NOT 0 OR lease_generation IS NOT 0)",
            "retried messages",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM __queue_transfer_receipts) OR EXISTS(SELECT 1 FROM __queue_messages WHERE dlq_target IS NOT NULL OR dlq_transfer_id IS NOT NULL OR transfer_kind IS NOT NULL OR dead_letter_source IS NOT NULL)",
            "dead-letter or redrive state",
        ),
    ] {
        if db.query_row(sql, [], |r| r.get::<_, bool>(0))? {
            unsupported.push(state);
        }
    }
    ensure!(
        unsupported.is_empty(),
        "unsupported celld Queue state: {}",
        unsupported.join(", ")
    );
    let consistent: bool = db.query_row(
        "SELECT (SELECT count(*) FROM __queue_stats) = 1 AND EXISTS (
           SELECT 1 FROM __queue_stats WHERE id = 1
             AND stored_count IS (SELECT count(*) FROM __queue_messages)
             AND backlog_count IS stored_count
             AND backlog_bytes IS (SELECT coalesce(sum(size),0) FROM __queue_messages)
             AND oldest_message_timestamp IS (SELECT min(enqueued_at) FROM __queue_messages)
         ) AND NOT EXISTS (SELECT 1 FROM __queue_messages GROUP BY id HAVING count(*) > 1)",
        [],
        |r| r.get(0),
    )?;
    ensure!(
        consistent,
        "inconsistent celld Queue counters or message IDs"
    );
    Ok(())
}

fn queue_name_value(name: &str) -> Vec<u8> {
    // workerd's pinned ActorStorage uses V8 wire version 15. This is only
    // its ASCII one-byte string form: header, string tag, varint length, bytes.
    let mut bytes = vec![0xff, 15, b'"'];
    write_varint(&mut bytes, name.len());
    bytes.extend(name.as_bytes());
    bytes
}

fn byte_view_value(body: &[u8]) -> Vec<u8> {
    // V8 v15: a fixed ArrayBuffer followed by a Uint8Array view of the
    // entire buffer (offset 0, same byte length, no resizable/tracking flags).
    let mut bytes = Vec::with_capacity(body.len() + 12);
    bytes.extend([0xff, 15, b'B']);
    write_varint(&mut bytes, body.len());
    bytes.extend(body);
    bytes.extend([b'V', b'B', 0]);
    write_varint(&mut bytes, body.len());
    bytes.push(0);
    bytes
}

fn write_varint(bytes: &mut Vec<u8>, mut value: usize) {
    while value >= 128 {
        bytes.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}
