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
use crate::supervisor::workerd_instance::OWNERSHIP_LEASE;
use crate::workerd::config::WorkerInput;

/// How often to read a database's migration history again after it lost its
/// connection.
const HISTORY_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// What D1 answers when the Instance could not reach the database's owner.
const CONNECTION_LOST: &str = "Network connection lost";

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
    // The old Instance is gone, so whatever it still held lapses by then.
    let leases_lapse = Instant::now() + OWNERSHIP_LEASE;
    for db in plan {
        apply_database(socket, db, deadline, leases_lapse)
            .await
            .with_context(|| format!("D1 migrations for database {:?}", db.identity))?;
    }
    Ok(())
}

async fn apply_database(
    socket: &Path,
    db: &Database,
    deadline: Instant,
    leases_lapse: Instant,
) -> anyhow::Result<()> {
    // Keep organismd's column definitions and filename keys unchanged (ADR 0020).
    let table = &db.table;
    let reply = read_history(socket, &db.identity, deadline, leases_lapse, json!([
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

/// Runs the history `batch`, again while it loses its connection, until
/// `leases_lapse`. workerd exits cleanly even when it ran out of time to
/// release a database or to leave the cluster, and until the next Instance
/// notices, or the lease lapses, it sends the database's queries to the one
/// that is gone (ADR 0020). Only this batch may be repeated: it creates a
/// table if missing, and reads. A migration file whose answer was lost may
/// have run.
async fn read_history(
    socket: &Path,
    database: &str,
    deadline: Instant,
    leases_lapse: Instant,
    batch: Value,
) -> anyhow::Result<Bytes> {
    let mut retrying = false;
    loop {
        let started = Instant::now();
        let error = match query(socket, database, deadline, batch.clone()).await {
            Err(error) if error.to_string().contains(CONNECTION_LOST) => error,
            answered => return answered,
        };
        let next = Instant::now() + HISTORY_RETRY_INTERVAL;
        if started >= leases_lapse || next >= deadline {
            return Err(error);
        }
        if !retrying {
            eprintln!(
                "organismd: D1 database {database:?} is not reachable yet after the hand-off; reading its migration history again for up to {}s",
                leases_lapse
                    .min(deadline)
                    .saturating_duration_since(started)
                    .as_secs()
            );
            retrying = true;
        }
        tokio::time::sleep_until(next).await;
    }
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

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::UnixListener;

    use super::*;

    const LOST: &str = r#"{"error":"Network connection lost."}"#;
    const HISTORY: &str = r#"[{"success":true},{"success":true,"results":[]}]"#;
    const APPLIED: &str = r#"[{"success":true},{"success":true}]"#;

    /// Applies one migration file against an Operator socket that gives
    /// each request the next of `replies`, and answers with the outcome and
    /// how many requests it got.
    async fn applied(replies: &[&'static str], timeout: Duration) -> (anyhow::Result<()>, usize) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("operator.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let plan = [Database {
            identity: "shop-db".into(),
            table: "d1_migrations".into(),
            script: "shop".into(),
            files: vec![File {
                number: 1,
                module: Arc::new(
                    serde_json::from_value(json!({
                        "name": "migrations/0001_items.sql",
                        "content": "CREATE TABLE items (n INTEGER)",
                    }))
                    .unwrap(),
                ),
            }],
        }];
        let mut asked = 0;
        let serve = async {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let reply = replies.get(asked).expect("an unexpected request");
                asked += 1;
                let _ = stream.read(&mut [0; 4096]).await.unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        };
        let outcome = tokio::select! {
            outcome = apply(&socket, &plan, timeout) => outcome,
            () = serve => unreachable!(),
        };
        (outcome, asked)
    }

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn a_history_read_that_loses_its_connection_is_repeated() {
        let (outcome, asked) = applied(&[LOST, LOST, HISTORY, APPLIED], LONG).await;
        outcome.unwrap();
        assert_eq!(asked, 4);
    }

    #[tokio::test]
    async fn a_migration_that_loses_its_connection_is_not_repeated() {
        let (outcome, asked) = applied(&[HISTORY, LOST], LONG).await;
        let error = format!("{:#}", outcome.unwrap_err());
        assert!(error.contains("apply 0001_items.sql"), "{error}");
        assert_eq!(asked, 2);
    }

    #[tokio::test]
    async fn a_history_read_refused_for_another_reason_is_not_repeated() {
        let refused = r#"{"error":"database disk image is malformed"}"#;
        let (outcome, asked) = applied(&[refused], LONG).await;
        assert!(outcome.is_err());
        assert_eq!(asked, 1);
    }

    #[tokio::test]
    async fn a_history_read_is_not_repeated_past_the_migration_deadline() {
        let (outcome, asked) = applied(&[LOST, LOST], Duration::from_millis(1500)).await;
        let error = format!("{:#}", outcome.unwrap_err());
        assert!(error.contains("Network connection lost"), "{error}");
        assert_eq!(asked, 2);
    }
}
