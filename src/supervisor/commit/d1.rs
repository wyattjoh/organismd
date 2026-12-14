//! The ordered, per-database migration plan for a native Commit (ADR 0020).

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, anyhow, ensure};
use hyper::Method;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use super::Error;
use crate::artifact::d1::declared;
use crate::workerd::config::WorkerInput;

pub(super) struct Database {
    identity: String,
    table: String,
    script: String,
    files: Vec<(u64, String, String)>,
}

pub(super) fn plan(workers: &[WorkerInput<'_>]) -> Result<Vec<Database>, Error> {
    let mut plan: Vec<Database> = Vec::new();
    for worker in workers {
        for db in declared(&worker.artifact.config).map_err(Error::Invalid)? {
            let mut files: Vec<_> = worker
                .artifact
                .d1_migrations
                .iter()
                .filter_map(|file| {
                    let (dir, name) = file.name.rsplit_once('/')?;
                    if dir != db.dir {
                        return None;
                    }
                    let digits = name.trim_start_matches(|c: char| c.is_ascii_digit());
                    let number = name[..name.len() - digits.len()]
                        .parse::<u64>()
                        .expect("validated migration filename");
                    Some((number, name.to_owned(), file.content.clone()))
                })
                .collect();
            if files.is_empty() {
                continue;
            }
            files.sort_unstable_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
            if let Some(other) = plan.iter().find(|other| other.identity == db.identity) {
                if other.table != db.table || other.files != files {
                    return Err(Error::Invalid(format!(
                        "Workers {} and {} disagree on D1 migrations for database {:?}",
                        other.script, worker.script, db.identity
                    )));
                }
                continue;
            }
            plan.push(Database {
                identity: db.identity.to_owned(),
                table: db.table.to_owned(),
                script: worker.script.to_owned(),
                files,
            });
        }
    }
    Ok(plan)
}

pub(super) async fn apply(
    socket: &Path,
    plan: &[Database],
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("D1 migration timeout overflow")?;
    for db in plan {
        apply_database(socket, db, deadline)
            .await
            .with_context(|| format!("D1 migrations for database {:?}", db.identity))?;
    }
    Ok(())
}

async fn apply_database(socket: &Path, db: &Database, deadline: Instant) -> anyhow::Result<()> {
    // Keep organismd's column definitions and filename keys unchanged (ADR 0020).
    let table = &db.table;
    let results = query(socket, &db.identity, deadline, json!([
        {"sql": format!("CREATE TABLE IF NOT EXISTS \"{table}\" (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP);")},
        {"sql": format!("SELECT name FROM \"{table}\"")},
    ])).await.context("read migration history")?;
    let applied = results[1]["results"]
        .as_array()
        .context("missing applied names")?
        .iter()
        .map(|row| row["name"].as_str().context("invalid applied name"))
        .collect::<anyhow::Result<BTreeSet<_>>>()?;
    for (_, name, sql) in db
        .files
        .iter()
        .filter(|(_, name, _)| !applied.contains(name.as_str()))
    {
        // One workerd D1 transaction: both the file and its tracking row
        // are applied, or neither. Never interpolate the filename as SQL.
        query(
            socket,
            &db.identity,
            deadline,
            json!([
                {"sql": sql},
                {"sql": format!("INSERT INTO \"{table}\" (name) VALUES (?)"), "params": [name]},
            ]),
        )
        .await
        .with_context(|| format!("apply {name}"))?;
        eprintln!(
            "organism: applied D1 migration {name} to database {}",
            db.identity
        );
    }
    Ok(())
}

async fn query(
    socket: &Path,
    database: &str,
    deadline: Instant,
    batch: Value,
) -> anyhow::Result<Value> {
    ensure!(
        Instant::now() < deadline,
        "migration timed out before sending the query"
    );
    let response = timeout_at(
        deadline,
        crate::supervisor::d1::request(
            socket,
            database,
            Method::POST,
            "query",
            Some(serde_json::to_vec(&batch)?.into()),
        ),
    )
    .await
    .context("migration timed out; its SQL may have run")?
    .map_err(|error| anyhow!("{}", error.into_error().message()))?;
    // workerd omits empty and comment-only statements from its results. A
    // migration consisting only of comments still records its tracking row.
    ensure!(
        response.as_array().is_some_and(
            |rows| !rows.is_empty() && rows.iter().all(|result| result["success"] == true)
        ),
        "D1 did not acknowledge the query batch"
    );
    Ok(response)
}
