use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};
use serde::Deserialize;
use tokio::{io::AsyncWriteExt as _, process::Command, time::timeout};

const CLASS: &str = "__Workflow";
const CODEC: &str = include_str!("workflow.cjs");

pub(crate) fn is_class(class: &str) -> bool {
    class == CLASS || hosting_script(class).is_some()
}

pub(crate) fn hosting_script(class: &str) -> Option<&str> {
    class.strip_prefix("__Workflow.")
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Decoded {
    Terminal(Terminal),
    Live { refused: String },
    Invalid { invalid: String },
}

#[derive(Deserialize)]
pub(crate) struct Terminal {
    pub workflow: String,
    pub id: String,
    expires: i64,
    rows: Vec<(String, String)>,
}

struct Source {
    name: Option<String>,
    alarm: Option<(i64, i64, i64)>,
    rows: Vec<(String, String)>,
}

fn read_source(path: &Path, scope: &str) -> Result<Source> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
    let unexpected: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE substr(tbl_name,1,4) <> '_cf_'
                        AND tbl_name NOT IN ('_litestream_seq','_litestream_lock'))
           OR EXISTS(SELECT 1 FROM _cf_KV WHERE scope IS NOT ?1 OR typeof(k) <> 'text' OR typeof(v) <> 'blob')
           OR EXISTS(SELECT 1 FROM _cf_METADATA WHERE scope IS NOT ?1 OR typeof(actor_name) <> 'text')
           OR EXISTS(SELECT 1 FROM _cf_ALARM WHERE scope IS NOT ?1)",
        [scope], |r| r.get(0),
    )?;
    ensure!(!unexpected, "unexpected Workflow SQLite state");
    let name = db
        .query_row("SELECT actor_name FROM _cf_METADATA", [], |r| r.get(0))
        .optional()?;
    let alarm = db
        .query_row(
            "SELECT at_ms, retry, counted_retry FROM _cf_ALARM",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let mut stmt = db.prepare("SELECT k, v FROM _cf_KV ORDER BY k COLLATE BINARY")?;
    let mut query = stmt.query([])?;
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut size = 0;
    while let Some(row) = query.next()? {
        let key: String = row.get(0)?;
        ensure!(
            rows.last().is_none_or(|(previous, _)| previous != &key),
            "duplicate Workflow ledger key"
        );
        let value = row.get_ref(1)?.as_blob()?;
        size += key.len() + value.len();
        ensure!(
            size <= 64 * 1024 * 1024,
            "Workflow ledger exceeds the 64 MiB codec limit"
        );
        rows.push((key, STANDARD.encode(value)));
    }
    Ok(Source { name, alarm, rows })
}

pub(crate) async fn inspect(path: &Path, scope: &str) -> Result<Option<Terminal>> {
    let Source { name, alarm, rows } = read_source(path, scope).map_err(|err| {
        if err.is::<rusqlite::Error>() {
            anyhow::anyhow!("cannot read Workflow SQLite schema")
        } else {
            err
        }
    })?;
    if rows.is_empty() {
        ensure!(alarm.is_none(), "empty Workflow ledger has a pending alarm");
        return Ok(None);
    }
    ensure!(
        rows.iter().any(|(key, _)| key == "__wf.meta"),
        "Workflow ledger is missing metadata"
    );
    let input = serde_json::to_vec(&rows)?;
    drop(rows);
    let mut child = Command::new("node")
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH")
                .context("PATH must include Node.js 24 for Workflow conversion")?,
        )
        .args([
            "--max-old-space-size=1024",
            "--input-type=commonjs",
            "--eval",
            CODEC,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("start Node.js 24 for Workflow V8 conversion")?;
    let mut stdin = child.stdin.take().context("open Workflow codec input")?;
    let (_, result) = timeout(Duration::from_secs(15), async {
        tokio::try_join!(
            async move { stdin.write_all(&input).await },
            child.wait_with_output()
        )
    })
    .await
    .context("Workflow V8 conversion timed out")?
    .context("communicate with Workflow V8 codec")?;
    ensure!(result.status.success(), "Workflow V8 codec failed");
    match serde_json::from_slice::<Decoded>(&result.stdout)
        .map_err(|_| anyhow::anyhow!("invalid Workflow codec response"))?
    {
        Decoded::Terminal(terminal) => {
            ensure!(
                name.as_deref() == Some(&format!("{}/{}", terminal.workflow, terminal.id)),
                "Workflow metadata does not match its legacy actor name"
            );
            ensure!(
                alarm == Some((terminal.expires, 0, 0)),
                "unexpected Workflow retention alarm"
            );
            Ok(Some(terminal))
        }
        Decoded::Live { refused } => {
            anyhow::bail!("non-terminal Workflow ({refused}); drain it before exporting")
        }
        Decoded::Invalid { invalid } => anyhow::bail!("unsupported Workflow {invalid}"),
    }
}

/// The common conversion has checked legacy SQLite schema and installed
/// workerd's KV table. Replace only its contents; no legacy alarm is copied.
pub(crate) fn target(path: &Path, terminal: Terminal) -> Result<()> {
    (|| {
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")?;
        let tx = db.transaction()?;
        tx.execute("DELETE FROM _cf_KV", [])?;
        {
            let mut insert = tx.prepare("INSERT INTO _cf_KV (key, value) VALUES (?1, ?2)")?;
            for (key, value) in terminal.rows {
                insert.execute(params![
                    key,
                    STANDARD
                        .decode(value)
                        .context("invalid Workflow codec row")?
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    })()
    .map_err(|error: anyhow::Error| {
        if error.is::<rusqlite::Error>() {
            anyhow::anyhow!("cannot write converted Workflow SQLite state")
        } else {
            error
        }
    })
}
