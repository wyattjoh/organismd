//! `organismctl d1 <app> import`: loads a dump beside an App's live tables in
//! small transactions, then puts it in their place with one.

mod history;

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use bytes::Bytes;
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::super::apps::app_path;
use super::super::connection::{Connection, Failure};
use super::dump::{Dump, Param, Row, Stage, Statement, is_reserved, quote};
use crate::token;
use history::{Recorded, Tracking, lacking};

/// The table that holds the id of the import that owns the database. Every
/// temporary table's name starts with its name and `_`.
const MARKER: &str = "_organism_import";
/// What D1's error says once another import has taken the marker.
const TAKEN_OVER: &str = "another import has taken over";
/// What D1's error says once a deploy has migrated the database.
const MIGRATED: &str = "a deploy has changed the migration history of the App since the import \
     began; the migrations it applied stay, so run the import again";

/// About the most bytes of rows in one request. workerd takes 32 MiB, and may
/// count a text twice.
const BATCH_BYTES: usize = 4 * 1024 * 1024;
const PROGRESS_EVERY: Duration = Duration::from_secs(2);
/// How long a request waits for a Roll to end or an Instance to start, which is
/// longer than organismd's default timeout for a Roll.
const BUSY_TIMEOUT: Duration = Duration::from_secs(180);

pub async fn run(
    connection: &Connection,
    app: &str,
    database: &str,
    path: &Path,
    assume_migrated: bool,
) -> anyhow::Result<()> {
    let target = Target {
        connection,
        app,
        database,
        query: super::route(app, database, "query"),
    };
    let tracking = target.tracking(&target.tracking_tables().await?).await?;
    eprintln!("organismd: checking {}", path.display());
    let dump = Dump::open(path, &[&tracking.table])?;
    for table in dump.tables() {
        ensure!(
            !is_temporary(&table.name),
            "the dump holds table {:?}, a name that imports use for themselves",
            table.name
        );
    }
    let recorded = history::recorded(&dump, &tracking.table)?;
    let live = target.live(&tracking.table).await?;
    let filled = target.filled(&live.tables).await?;
    let found = findings(&dump, &live, &filled, &recorded, &tracking, assume_migrated);
    let (refusals, warnings): (Vec<_>, Vec<_>) = found.iter().partition(|found| found.refuses());
    if !refusals.is_empty() {
        let refusals: Vec<_> = refusals.iter().map(ToString::to_string).collect();
        bail!(refusals.join("; "));
    }
    for warning in warnings {
        eprintln!("organismd: {warning}");
    }
    let names = &recorded.names;
    let names = (!names.is_empty() && *names != tracking.names)
        .then(|| serde_json::to_string(names).map(Param::Text))
        .transpose()?;

    eprintln!("organismd: whatever the App writes before the import ends is lost");

    let run = token::hex(&token::random::<8>()?);
    let stage = dump.stage(&format!("{MARKER}_{run}_"))?;
    if let Err(fault) = load(&target, &dump, &stage, &live, &run).await {
        let discarded = discard(&target, &tracking.table, &run).await;
        bail!("{fault}; {}", unchanged(discarded));
    }
    eprintln!("organismd: putting the imported tables in place");
    let mut history = tracking.unchanged();
    history.extend(names.iter().flat_map(|names| tracking.replace(names)));
    let swap = swap(&dump, &stage, &live, &run, history);
    if let Err(fault) = target.query(&swap).await {
        let unclear =
            "it is not clear whether the import took effect: check the data before importing again";
        if let Fault::Unknown(_) = fault {
            bail!("{fault}; {unclear}");
        }
        let discarded = discard(&target, &tracking.table, &run).await;
        // The swap removes the marker, so without it the swap may have taken
        // effect after all, unless another import had it before.
        match (&fault, &discarded) {
            (Fault::TakenOver, _) | (_, Ok(())) => {}
            (Fault::Refused(_), Err(left)) if !matches!(left, Fault::TakenOver) => {}
            _ => bail!("{fault}; {unclear}"),
        }
        bail!("{fault}; {}", unchanged(discarded));
    }

    let counted = target.compare(&dump).await;
    counted.context("the import has taken effect, but checking it failed")?;
    println!(
        "imported {} rows into {} tables of {database}",
        total(&dump),
        dump.tables().len()
    );
    Ok(())
}

/// What an operator should know of an import before it writes anything.
enum Finding {
    /// Live tables that hold rows.
    Filled(Vec<String>),
    /// Migrations that the App applied and the dump's history lacks.
    Missing(Vec<String>),
    /// The App's migrations, when the dump has no history at all.
    NoHistory(Vec<String>),
    /// The App's tracking table, which the dump holds in no known form.
    Unrecognized(String),
    /// Migrations that only the dump's history has.
    Unknown(Vec<String>),
    /// Live tables that the dump doesn't hold.
    Dropped(Vec<String>),
}

impl Finding {
    /// Whether the import may not go on, rather than only warn.
    fn refuses(&self) -> bool {
        matches!(
            self,
            Self::Filled(_) | Self::Missing(_) | Self::NoHistory(_)
        )
    }
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Filled(tables) => write!(
                f,
                "the database holds rows already, in {}; an import takes only an empty one",
                named(tables)
            ),
            Self::Missing(names) => write!(
                f,
                "the dump lacks migrations that the App has applied: {}; migrate the Cloudflare database and export it again",
                names.join(", ")
            ),
            Self::NoHistory(names) => write!(
                f,
                "the dump holds no known migration history, and the App has applied {}; if the dump's schema includes these, import it with --assume-migrated",
                names.join(", ")
            ),
            Self::Unrecognized(table) => write!(
                f,
                "the dump's table {table:?} is no known migration history, and is not imported, since the App tracks its migrations under that name"
            ),
            Self::Unknown(names) => write!(
                f,
                "the dump has migrations that the App has not applied, which later deploys skip: {}",
                names.join(", ")
            ),
            Self::Dropped(tables) => write!(
                f,
                "the dump lacks {}, which the import drops",
                named(tables)
            ),
        }
    }
}

/// All there is to say of what was read.
fn findings(
    dump: &Dump,
    live: &Live,
    filled: &[String],
    recorded: &Recorded,
    tracking: &Tracking,
    assume_migrated: bool,
) -> Vec<Finding> {
    let dropped = live.tables.iter().filter(|live| {
        let mut tables = dump.tables().iter();
        !tables.any(|table| table.name.eq_ignore_ascii_case(live))
    });
    let (missing, no_history) = match recorded.names.is_empty() {
        true if assume_migrated => (Vec::new(), Vec::new()),
        true => (Vec::new(), tracking.names.clone()),
        false => (lacking(&recorded.names, &tracking.names), Vec::new()),
    };
    let unrecognized = recorded.unrecognized.then(|| tracking.table.clone());
    let unknown = lacking(&tracking.names, &recorded.names);
    let some = |names: Vec<String>, finding: fn(Vec<String>) -> Finding| {
        (!names.is_empty()).then(|| finding(names))
    };
    [
        some(filled.to_vec(), Finding::Filled),
        some(missing, Finding::Missing),
        some(no_history, Finding::NoHistory),
        unrecognized.map(Finding::Unrecognized),
        some(unknown, Finding::Unknown),
        some(dropped.cloned().collect(), Finding::Dropped),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// What is left after an import that didn't take effect.
fn unchanged(discarded: Result<(), Fault>) -> String {
    let unchanged = "this import left the live data unchanged";
    match discarded {
        Ok(()) | Err(Fault::TakenOver) => unchanged.into(),
        Err(fault) => format!(
            "{unchanged}, but its temporary tables may be left, which the next import removes: {fault}"
        ),
    }
}

fn total(dump: &Dump) -> u64 {
    dump.tables().iter().map(|table| table.rows).sum()
}

fn named(tables: &[impl AsRef<str>]) -> String {
    let names: Vec<_> = (tables.iter())
        .map(|table| format!("{:?}", table.as_ref()))
        .collect();
    let tables = if names.len() == 1 { "table" } else { "tables" };
    format!("{tables} {}", names.join(", "))
}

fn is_temporary(table: &str) -> bool {
    let table = table.to_ascii_lowercase();
    (table.strip_prefix(MARKER)).is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
}

/// Takes the database over from any earlier import, then fills the temporary
/// tables. A lost answer ends it: rows are never sent twice.
async fn load(
    target: &Target<'_>,
    dump: &Dump,
    stage: &Stage<'_>,
    live: &Live,
    run: &str,
) -> Result<(), Fault> {
    target.query(&claim(live, run)).await?;
    target.query(&create(stage, run)).await?;

    let total = total(dump);
    let mut rows = stage.rows();
    let mut waiting: Vec<Row> = Vec::new();
    let mut bytes = 0;
    let mut pace = Pace::default();
    let mut loaded = 0;
    let mut reported = Instant::now();
    eprintln!("organismd: loading {total} rows");
    loop {
        while waiting.len() < pace.rows && bytes < BATCH_BYTES {
            let Some(row) = rows.next() else { break };
            let row = row.map_err(Fault::Refused)?;
            bytes += row.size();
            waiting.push(row);
        }
        let count = waiting.len().min(pace.rows);
        if count == 0 {
            break;
        }
        let mut batch = vec![owned(run)];
        batch.extend(stage.statements(&waiting[..count]));
        match target.query(&batch).await {
            Ok(reply) => {
                pace.loaded(count, reply.took);
                bytes -= waiting.drain(..count).map(|row| row.size()).sum::<usize>();
                loaded += count as u64;
            }
            Err(Fault::Internal(error)) if count > 1 => {
                pace.failed(count);
                eprintln!("organismd: D1 failed on {count} rows at once ({error}); trying fewer");
            }
            Err(fault) => return Err(fault),
        }
        if loaded == total || reported.elapsed() >= PROGRESS_EVERY {
            eprintln!("organismd: loaded {loaded} of {total} rows");
            reported = Instant::now();
        }
    }
    Ok(())
}

/// How many rows go in one request: more while D1 stays quick, so that the
/// App's own queries never wait long, and fewer once it fails.
struct Pace {
    rows: usize,
    /// As many as it may grow to, which a failure lowers.
    most: usize,
    /// Batches loaded since `most` last changed.
    calm: u32,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            rows: Self::START,
            most: 20_000,
            calm: 0,
        }
    }
}

impl Pace {
    const START: usize = 100;
    const QUICK: Duration = Duration::from_millis(250);
    const SLOW: Duration = Duration::from_millis(600);
    /// How many batches go by before it tries more rows than it last could.
    const PATIENCE: u32 = 200;

    fn loaded(&mut self, count: usize, took: Duration) {
        self.calm += 1;
        if self.calm >= Self::PATIENCE {
            self.most += (self.most / 4).max(1);
            self.calm = 0;
        }
        if took > Self::SLOW {
            // A slow network alone is no reason to go below the start.
            self.rows = (count / 2).max(Self::START.min(self.rows));
        } else if took < Self::QUICK && count == self.rows {
            self.rows = (count * 2).min(self.most);
        }
    }

    fn failed(&mut self, count: usize) {
        self.rows = (count / 2).max(1);
        self.most = self.rows;
        self.calm = 0;
    }
}

fn sql(sql: impl Into<String>) -> Statement<'static> {
    Statement {
        sql: sql.into(),
        params: Vec::new(),
    }
}

fn text(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Fails its whole transaction unless `run` still owns the database. D1 has no
/// RAISE outside a trigger, and this error repeats the path that it was given.
fn owned(run: &str) -> Statement<'static> {
    sql(format!(
        "SELECT json_extract('{{}}', {}) WHERE NOT EXISTS (SELECT 1 FROM {MARKER} WHERE run = {})",
        text(TAKEN_OVER),
        text(run)
    ))
}

fn defer_foreign_keys() -> Statement<'static> {
    sql("PRAGMA defer_foreign_keys = on")
}

fn drop_tables<'a>(tables: &[String]) -> impl Iterator<Item = Statement<'a>> {
    (tables.iter()).map(|table| sql(format!("DROP TABLE {}", quote(table))))
}

fn claim(live: &Live, run: &str) -> Vec<Statement<'static>> {
    let mut batch = vec![defer_foreign_keys()];
    batch.extend(drop_tables(&live.temporary));
    batch.push(sql(format!("CREATE TABLE {MARKER} (run TEXT NOT NULL)")));
    batch.push(sql(format!("INSERT INTO {MARKER} VALUES ({})", text(run))));
    batch
}

fn create(stage: &Stage<'_>, run: &str) -> Vec<Statement<'static>> {
    let tables = stage.tables.iter().map(|table| &table.sql);
    let indexes = stage.key_indexes.iter().map(|index| &index.sql);
    let mut batch = vec![owned(run)];
    batch.extend(tables.chain(indexes).map(sql));
    batch
}

/// The one transaction that changes live data, `history` being its part for
/// the tracking table. It moves no row: a copy of many fails in workerd's
/// cluster mode.
fn swap<'a>(
    dump: &Dump,
    stage: &Stage<'_>,
    live: &Live,
    run: &str,
    history: Vec<Statement<'a>>,
) -> Vec<Statement<'a>> {
    let mut batch = vec![defer_foreign_keys(), owned(run)];
    batch.extend(history);
    let drop = |kind: &str, name: &String| sql(format!("DROP {kind} {}", quote(name)));
    batch.extend(live.views.iter().map(|view| drop("VIEW", view)));
    // A view takes its own triggers with it.
    batch.extend((live.triggers.iter()).map(|trigger| drop("TRIGGER IF EXISTS", trigger)));
    batch.extend(drop_tables(&live.tables));
    batch.extend((stage.key_indexes.iter()).map(|index| drop("INDEX", &index.name)));
    batch.extend(stage.tables.iter().zip(dump.tables()).map(|(from, to)| {
        let (from, to) = (quote(&from.name), quote(&to.name));
        sql(format!("ALTER TABLE {from} RENAME TO {to}"))
    }));
    let objects = [dump.indexes(), dump.views(), dump.triggers()];
    batch.extend(objects.into_iter().flatten().map(|object| sql(&object.sql)));
    for table in dump.tables() {
        let Some(counter) = table.autoincrement else {
            continue;
        };
        // A table that never held a row has no counter to update.
        let name = text(&table.name);
        batch.push(sql(format!(
            "UPDATE sqlite_sequence SET seq = {counter} WHERE name = {name}"
        )));
        batch.push(sql(format!(
            "INSERT INTO sqlite_sequence (name, seq) SELECT {name}, {counter}
             WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = {name})"
        )));
    }
    batch.push(sql(format!("DROP TABLE {MARKER}")));
    batch
}

/// Removes the temporary tables of an import that failed, if it still owns the
/// database.
async fn discard(target: &Target<'_>, tracking_table: &str, run: &str) -> Result<(), Fault> {
    let live = target.live(tracking_table).await?;
    let mut batch = vec![defer_foreign_keys(), owned(run)];
    batch.extend(drop_tables(&live.temporary));
    target.query(&batch).await.map(|_| ())
}

/// What the database holds before the import, its migration history and the
/// tables of SQLite and workerd aside.
struct Live {
    /// Imports' own tables, the marker among them; like `tables`, each before
    /// those it references.
    temporary: Vec<String>,
    tables: Vec<String>,
    views: Vec<String>,
    triggers: Vec<String>,
}

/// Puts each table before those that it references, as far as loops allow.
fn children_first(tables: Vec<String>, references: &[(String, String)]) -> Vec<String> {
    fn visit(
        table: String,
        references: &[(String, String)],
        left: &mut HashSet<String>,
        ordered: &mut Vec<String>,
    ) {
        if !left.remove(&table) {
            return;
        }
        for (child, parent) in references {
            if parent.eq_ignore_ascii_case(&table) {
                visit(child.clone(), references, left, ordered);
            }
        }
        ordered.push(table);
    }

    let mut left: HashSet<_> = tables.iter().cloned().collect();
    let mut ordered = Vec::with_capacity(tables.len());
    for table in tables {
        visit(table, references, &mut left, &mut ordered);
    }
    ordered
}

/// Why a query gave no results.
enum Fault {
    /// None of it was applied.
    Refused(anyhow::Error),
    /// D1 itself failed and applied none of it, but may take a smaller one.
    Internal(String),
    /// None of it was applied, since another import owns the database.
    TakenOver,
    /// It may have been applied.
    Unknown(anyhow::Error),
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Refused(error) | Self::Unknown(error) => write!(f, "{error:#}"),
            Self::Internal(error) => f.write_str(error),
            Self::TakenOver => f.write_str(TAKEN_OVER),
        }
    }
}

impl From<Fault> for anyhow::Error {
    fn from(fault: Fault) -> Self {
        anyhow!("{fault}")
    }
}

/// One statement's results.
#[derive(Deserialize)]
struct Results {
    #[serde(default)]
    results: Vec<Map<String, Value>>,
}

impl Results {
    /// A column that holds text.
    fn texts(&self, column: &str) -> Vec<String> {
        let values = self.results.iter().filter_map(|row| row.get(column));
        values
            .filter_map(|value| Some(value.as_str()?.to_owned()))
            .collect()
    }
}

struct Reply {
    results: Vec<Results>,
    took: Duration,
}

#[derive(Deserialize)]
struct Workers {
    workers: Vec<Worker>,
}

#[derive(Deserialize)]
struct Worker {
    config: Map<String, Value>,
}

/// Whether organismd refused a request before the App's Instance heard of it,
/// because of something that ends by itself.
fn is_busy(status: StatusCode, body: &str) -> bool {
    match status {
        StatusCode::CONFLICT => body.contains("exclusive operation in progress"),
        StatusCode::SERVICE_UNAVAILABLE => body.contains("has no running workerd Instance"),
        _ => false,
    }
}

/// What a refusal says of the SQL that was sent.
fn fault(status: StatusCode, body: &[u8]) -> Fault {
    #[derive(Deserialize)]
    struct Refusal {
        error: String,
    }

    let error = super::super::answered(status, body);
    if is_busy(status, &String::from_utf8_lossy(body)) {
        return Fault::Refused(error);
    }
    if !status.is_client_error() || status == StatusCode::CONFLICT {
        return Fault::Unknown(error);
    }
    let Ok(Refusal { error: message }) = serde_json::from_slice(body) else {
        return Fault::Refused(error);
    };
    let says = |text: &str| message.contains(text);
    if says(TAKEN_OVER) || says(&format!("no such table: {MARKER}:")) {
        Fault::TakenOver
    } else if says(MIGRATED) {
        Fault::Refused(anyhow!(MIGRATED))
    } else if says("Network connection lost") || says("its SQL may have run") {
        Fault::Unknown(error)
    } else if says("internal error; reference") {
        Fault::Internal(message)
    } else {
        Fault::Refused(anyhow!(message))
    }
}

/// An App's D1 database.
struct Target<'a> {
    connection: &'a Connection,
    app: &'a str,
    database: &'a str,
    /// The path of its query route.
    query: String,
}

impl Target<'_> {
    /// Runs the statements as one transaction. Only a request that organismd
    /// passed on to no Instance is sent again.
    async fn query(&self, statements: &[Statement<'_>]) -> Result<Reply, Fault> {
        // D1 takes no empty list.
        if statements.is_empty() {
            return Ok(Reply {
                results: Vec::new(),
                took: Duration::ZERO,
            });
        }
        let body = serde_json::to_vec(statements).map_err(|error| Fault::Refused(error.into()))?;
        let body = Bytes::from(body);
        let started = Instant::now();
        let mut told = false;
        loop {
            let sent = Instant::now();
            let request = (self.connection).request(Method::POST, &self.query, Some(body.clone()));
            let (status, answer) = request.await.map_err(|failure| match failure {
                Failure::NotSent(error) => Fault::Refused(error),
                Failure::Unanswered(error) => Fault::Unknown(error),
            })?;
            if status.is_success() {
                let results = serde_json::from_slice(&answer)
                    .context("decode D1's results")
                    .map_err(Fault::Unknown)?;
                return Ok(Reply {
                    results,
                    took: sent.elapsed(),
                });
            }
            let busy = is_busy(status, &String::from_utf8_lossy(&answer));
            if !busy || started.elapsed() >= BUSY_TIMEOUT {
                return Err(fault(status, &answer));
            }
            if !told {
                eprintln!(
                    "organismd: {}; waiting up to {} seconds",
                    super::super::answered(status, &answer),
                    BUSY_TIMEOUT.as_secs()
                );
                told = true;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// The table that records the migrations organismd applies to the database.
    /// Workers that bind it may name different ones, and only the one with the
    /// migration files counts, which the API doesn't show: so this is each name.
    async fn tracking_tables(&self) -> anyhow::Result<Vec<String>> {
        let path = format!("{}/workers", app_path(self.app));
        let answer = self.connection.request(Method::GET, &path, None).await?;
        let Workers { workers } = serde_json::from_slice(&super::super::success(answer)?)
            .context("decode the App's Workers")?;
        let mut tables = Vec::new();
        for worker in &workers {
            let declared = crate::artifact::d1::declared(&worker.config);
            let declared = declared.map_err(|error| anyhow!("read the App's Workers: {error}"))?;
            let bound = (declared.iter()).filter(|bound| bound.identity == self.database);
            tables.extend(bound.map(|bound| bound.table.to_owned()));
        }
        ensure!(
            !tables.is_empty(),
            "App {} binds no D1 database {:?}; `organismctl app config {}` shows those it does",
            self.app,
            self.database,
            self.app
        );
        tables.sort_unstable_by_key(|table| table.to_ascii_lowercase());
        tables.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        Ok(tables)
    }

    /// The one of `tables` that is the App's, and the migrations it records.
    async fn tracking(&self, tables: &[String]) -> anyhow::Result<Tracking> {
        let found = self.query(&[sql(history::existing(tables))]).await?;
        let found = (found.results.first()).map_or_else(Vec::new, |found| found.texts("name"));
        let table = match (&found[..], tables) {
            ([table], _) => table,
            ([], [table]) => return Ok(Tracking::missing(table.clone())),
            (found, _) => bail!(
                "the App's Workers name different migrations tables for database {:?}, and {} of them exist, so it is not clear which one counts: {}; give each Worker the same migrations_table",
                self.database,
                if found.is_empty() { "none" } else { "several" },
                named(tables)
            ),
        };
        let missing = (tables.iter()).filter(|name| !name.eq_ignore_ascii_case(table));
        let missing = missing.cloned().collect();
        let listed = self.query(&[sql(history::list(table))]).await?;
        let listed = listed.results.first().map(|listed| listed.texts("names"));
        let listed = listed.and_then(|mut names| names.pop());
        listed
            .and_then(|listed| Tracking::listed(table.clone(), listed, missing).ok())
            .with_context(|| format!("D1 did not list the migrations in {table:?}"))
    }

    async fn live(&self, tracking_table: &str) -> Result<Live, Fault> {
        // A virtual table takes its shadow tables with it.
        let queries = [
            "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type IN ('table', 'virtual')",
            "SELECT name FROM sqlite_schema WHERE type = 'view'",
            "SELECT name, tbl_name FROM sqlite_schema WHERE type = 'trigger'",
            "SELECT s.name AS child, f.\"table\" AS parent
             FROM sqlite_schema AS s, pragma_foreign_key_list(s.name) AS f WHERE s.type = 'table'",
        ];
        let reply = self.query(&queries.map(sql)).await?;
        let [tables, views, triggers, references] = &reply.results[..] else {
            let error = anyhow!("D1 answered {} of 4 statements", reply.results.len());
            return Err(Fault::Refused(error));
        };
        let taken =
            |table: &String| !is_reserved(table) && !tracking_table.eq_ignore_ascii_case(table);
        let tables = tables.texts("name").into_iter().filter(taken);
        let (temporary, tables) = tables.partition(|table| is_temporary(table));
        let references: Vec<_> = (references.texts("child").into_iter())
            .zip(references.texts("parent"))
            .collect();
        let triggers = (triggers.texts("name").into_iter()).zip(triggers.texts("tbl_name"));
        Ok(Live {
            temporary: children_first(temporary, &references),
            tables: children_first(tables, &references),
            views: views.texts("name"),
            triggers: triggers
                .filter(|(_, table)| taken(table))
                .map(|(name, _)| name)
                .collect(),
        })
    }

    /// Those of `tables` that hold rows.
    async fn filled(&self, tables: &[String]) -> anyhow::Result<Vec<String>> {
        let queries: Vec<_> = (tables.iter())
            .map(|table| sql(format!("SELECT 1 FROM {} LIMIT 1", quote(table))))
            .collect();
        let reply = self.query(&queries).await?;
        let found = tables.iter().zip(&reply.results);
        Ok(found
            .filter(|(_, rows)| !rows.results.is_empty())
            .map(|(table, _)| table.clone())
            .collect())
    }

    /// Checks that every table holds as many rows as the dump's.
    async fn compare(&self, dump: &Dump) -> anyhow::Result<()> {
        let queries: Vec<_> = (dump.tables().iter())
            .map(|table| sql(format!("SELECT count(*) AS n FROM {}", quote(&table.name))))
            .collect();
        let reply = self.query(&queries).await?;
        let mut counts =
            (reply.results.iter()).map(|counted| counted.results.first()?.get("n")?.as_u64());
        let different: Vec<_> = (dump.tables().iter())
            .filter_map(|table| {
                let count = counts.next().flatten();
                (count != Some(table.rows)).then(|| {
                    let count = count.map_or("an unknown number of".into(), |n| n.to_string());
                    format!("{:?} holds {count} rows, not {}", table.name, table.rows)
                })
            })
            .collect();
        ensure!(
            different.is_empty(),
            "the row counts differ from the dump's, unless the App has written since: {}",
            different.join("; ")
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Duration = Duration::from_millis(10);

    #[test]
    fn batches_grow_while_quick_and_stay_below_a_size_that_failed() {
        let mut pace = Pace::default();
        pace.loaded(pace.rows, QUICK);
        assert!(pace.rows > Pace::START);
        let failed = pace.rows;
        pace.failed(failed);
        for _ in 0..10 {
            assert!(pace.rows < failed);
            pace.loaded(pace.rows, QUICK);
        }
        for _ in 0..2000 {
            pace.loaded(pace.rows, QUICK);
        }
        assert!(pace.rows > failed, "it tries again in time");
        for _ in 0..50 {
            pace.failed(pace.rows);
        }
        assert_eq!(pace.rows, 1);
    }

    #[test]
    fn a_slow_answer_shrinks_batches_but_not_to_nothing() {
        let mut pace = Pace::default();
        for _ in 0..5 {
            pace.loaded(pace.rows, QUICK);
        }
        let quick = pace.rows;
        pace.loaded(quick, Duration::from_secs(2));
        assert!(pace.rows < quick);
        for _ in 0..20 {
            pace.loaded(pace.rows, Duration::from_secs(2));
        }
        assert_eq!(pace.rows, Pace::START);
    }

    #[test]
    fn a_refusal_says_whether_the_sql_may_have_run() {
        let d1 = |message: &str| {
            let message = format!("D1 database \"db\": {message}");
            serde_json::json!({ "error": message }).to_string()
        };
        let at = |status, body: &str| fault(status, body.as_bytes());
        let bad = StatusCode::BAD_REQUEST;
        let error = at(bad, &d1("no such column: x: SQLITE_ERROR"));
        assert!(matches!(error, Fault::Refused(_)));
        let error = at(bad, &d1("internal error; reference = abc"));
        assert!(matches!(error, Fault::Internal(_)));
        let error = at(bad, &d1("no such table: _organism_import: SQLITE_ERROR"));
        assert!(matches!(error, Fault::TakenOver));
        let error = at(bad, &d1("Network connection lost."));
        assert!(matches!(error, Fault::Unknown(_)));
        let error = at(
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"error":"the D1 Operator request timed out; its SQL may have run"}"#,
        );
        assert!(matches!(error, Fault::Unknown(_)));
        let error = at(StatusCode::INTERNAL_SERVER_ERROR, "");
        assert!(matches!(error, Fault::Unknown(_)));
        let error = at(StatusCode::FORBIDDEN, r#"{"error":"no"}"#);
        assert!(matches!(error, Fault::Refused(_)));
    }

    #[test]
    fn tables_are_dropped_before_those_they_reference() {
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let pair = |child: &str, parent: &str| (child.to_string(), parent.to_string());
        let references = [
            pair("b", "A"),
            pair("c", "b"),
            pair("a", "a"),
            pair("x", "y"),
            pair("y", "x"),
            pair("elsewhere", "a"),
        ];
        let ordered = children_first(names(&["a", "b", "c", "x", "y"]), &references);
        assert_eq!(ordered, ["c", "b", "a", "y", "x"]);
    }
}
