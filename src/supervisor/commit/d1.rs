//! The ordered, per-database migration plan for a native Commit (ADR 0020).

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, ensure};
use bytes::Bytes;
use hyper::Method;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use super::Error;
use crate::artifact::{Module, d1::declared};
use crate::workerd::config::WorkerInput;

pub(super) struct Database {
    identity: String,
    table: String,
    script: String,
    files: Vec<File>,
}

/// One migration, shared with its Artifact and every other database that
/// applies it, so a plan's size doesn't grow with its databases.
struct File {
    number: u64,
    module: Arc<Module>,
}

impl File {
    /// The file's own name, which its database records.
    fn name(&self) -> &str {
        let path = &self.module.name;
        path.rsplit_once('/').map_or(path, |(_, name)| name)
    }
}

impl PartialEq for File {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.module, &other.module)
            || (self.name() == other.name() && self.module.content == other.module.content)
    }
}

/// One statement's result in a D1 reply. The reply is the Instance's, so only
/// what the migrations need is read from it, never a whole `Value`.
#[derive(Deserialize)]
struct Statement {
    success: bool,
}

/// The result of listing the tracking table.
#[derive(Deserialize)]
struct History<'a> {
    #[serde(borrow)]
    results: Vec<Applied<'a>>,
}

#[derive(Deserialize)]
struct Applied<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
}

pub(super) fn plan(workers: &[WorkerInput<'_>]) -> Result<Vec<Database>, Error> {
    let mut plan: Vec<Database> = Vec::new();
    let mut positions = HashMap::new();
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
                    Some(File {
                        number,
                        module: file.clone(),
                    })
                })
                .collect();
            if files.is_empty() {
                continue;
            }
            files.sort_unstable_by(|left, right| {
                (left.number, left.name()).cmp(&(right.number, right.name()))
            });
            let first = *positions.entry(db.identity).or_insert(plan.len());
            if let Some(other) = plan.get(first) {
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
    let reply = query(socket, &db.identity, deadline, json!([
        {"sql": format!("CREATE TABLE IF NOT EXISTS \"{table}\" (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP);")},
        {"sql": format!("SELECT name FROM \"{table}\"")},
    ])).await.context("read migration history")?;
    let (_, history): (IgnoredAny, History) =
        serde_json::from_slice(&reply).context("read applied names")?;
    let applied: BTreeSet<&str> = history.results.iter().map(|row| &*row.name).collect();
    for file in (db.files.iter()).filter(|file| !applied.contains(file.name())) {
        let (name, sql) = (file.name(), &file.module.content);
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
) -> anyhow::Result<Bytes> {
    ensure!(
        Instant::now() < deadline,
        "migration timed out before sending the query"
    );
    let reply = timeout_at(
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
    let statements: Vec<Statement> =
        serde_json::from_slice(&reply).context("D1 did not acknowledge the query batch")?;
    ensure!(
        !statements.is_empty() && statements.iter().all(|statement| statement.success),
        "D1 did not acknowledge the query batch"
    );
    Ok(reply)
}
