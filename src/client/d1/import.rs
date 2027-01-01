//! `organismctl d1 <app> import`: loads a dump beside an App's live tables in
//! small transactions, then puts it in their place with one.

mod findings;
mod history;

use std::collections::HashSet;
use std::fmt::Display;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use bytes::Bytes;
use clap::Args;
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::super::apps::app_path;
use super::super::connection::{Connection, Failure};
use super::dump::{Dump, Param, Row, Stage, Statement, is_reserved, quote};
use crate::layout::printable;
use crate::token;
use findings::{Known, Verdict, findings};
use history::Tracking;

/// The table that holds the id of the import that owns the database. Every
/// temporary table's name starts with its name and `_`.
const MARKER: &str = "_organism_import";
/// What D1's error says of a delete that cascades through too many rows.
const TOO_DEEP: &str = "triggers nested too deep";
/// What D1's error says once another import has taken the marker.
const TAKEN_OVER: &str = "another import has taken over";
/// What D1's error says once a deploy has migrated the database.
const MIGRATED: &str = "a deploy has changed the migration history of the App since the import \
     began; the migrations it applied stay, so run the import again";

/// About the most bytes of rows in one request. workerd takes 32 MiB, and may
/// count a text twice.
const BATCH_BYTES: usize = 4 * 1024 * 1024;
const PROGRESS_EVERY: Duration = Duration::from_secs(2);
/// What no import can keep.
const LOST: &str = "whatever the App writes before the import ends is lost";
/// How long a request waits for a Roll to end or an Instance to start, which is
/// longer than organismd's default timeout for a Roll.
const BUSY_TIMEOUT: Duration = Duration::from_secs(180);

/// What an operator lets an import do.
#[derive(Args)]
pub struct Options {
    /// Replace the rows that the database holds.
    #[arg(long)]
    replace: bool,
    /// Drop the tables that the dump lacks, with their rows.
    #[arg(long)]
    drop_missing: bool,
    /// Take a dump without a migration history, and keep the App's as it
    /// is: the dump's schema must include every migration applied here.
    #[arg(long)]
    assume_migrated: bool,
    /// Import a dump that seems too large for the App's memory Ceiling. This
    /// passes no other check.
    #[arg(long)]
    force: bool,
    /// Write nothing to the database, and print what an import with the same
    /// flags would find. Fails if that import would be refused.
    #[arg(long)]
    check: bool,
}

/// Names and errors come from the dump, the App and D1, and may hold what a
/// terminal acts on: so all that an import prints goes through one of these
/// two, and its error through [`printable`] as well.
fn say(line: impl Display) {
    println!("{}", printable(&line.to_string()));
}

fn progress(line: impl Display) {
    eprintln!("organismd: {}", printable(&line.to_string()));
}

pub async fn run(
    connection: &Connection,
    app: &str,
    database: &str,
    path: &Path,
    options: &Options,
) -> anyhow::Result<()> {
    let imported = import(connection, app, database, path, options).await;
    imported.map_err(|error| anyhow!(printable(&format!("{error:#}"))))
}

async fn import(
    connection: &Connection,
    app: &str,
    database: &str,
    path: &Path,
    options: &Options,
) -> anyhow::Result<()> {
    let target = Target {
        connection,
        app,
        database,
        query: super::route(app, database, "query"),
    };
    let tracking = target.tracking(&target.tracking_tables().await?).await?;
    progress(format!("checking {}", path.display()));
    let dump = Dump::open(path, &[&tracking.table])?;
    let recorded = history::recorded(&dump, &tracking.table)?;
    let live = target.live(&tracking.table).await?;
    let rows = target.counts(&live.tables).await?;
    let rows: Option<Vec<_>> = rows.into_iter().collect();
    let known = Known {
        app,
        dump: &dump,
        live: &live,
        rows: &rows.context("D1 did not count the rows of every table")?,
        recorded: &recorded,
        tracking: &tracking,
        ceiling_mb: target.ceiling_mb().await?,
    };
    let verdicts = findings(&known)?
        .iter()
        .map(|finding| finding.verdict(options))
        .collect();
    if options.check {
        return report(&known, verdicts);
    }
    let mut refusals = Vec::new();
    for verdict in verdicts {
        match verdict {
            Verdict::Refuse(why) => refusals.push(why),
            Verdict::Warn(of) => progress(of),
        }
    }
    ensure!(refusals.is_empty(), refusals.join("; "));
    let names = &recorded.names;
    let names = (!names.is_empty() && *names != tracking.names)
        .then(|| serde_json::to_string(names).map(Param::Text))
        .transpose()?;

    progress(LOST);

    let run = token::hex(&token::random::<8>()?);
    let stage = dump.stage(&format!("{MARKER}_{run}_"))?;
    if let Err(fault) = load(&target, &dump, &stage, &live, &run).await {
        let discarded = discard(&target, &tracking.table, &run).await;
        bail!("{fault}; {}", unchanged(discarded));
    }
    progress("putting the imported tables in place");
    let swap = |links: &[Link]| {
        let mut history = tracking.unchanged();
        history.extend(names.iter().flat_map(|names| tracking.replace(names)));
        swap(&dump, &stage, &live, links, &run, history)
    };
    if let Err(fault) = target.query_dropping(&live.links, swap).await {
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
    say(format!(
        "imported {} rows into {} tables of {database}",
        total(&dump),
        dump.tables().len()
    ));
    Ok(())
}

/// Prints what an import would find, and fails if it would be refused.
fn report(known: &Known<'_>, verdicts: Vec<Verdict>) -> anyhow::Result<()> {
    known.table().lines().for_each(say);
    say("");
    let mut goes = true;
    for verdict in verdicts {
        match verdict {
            Verdict::Refuse(why) => {
                goes = false;
                say(format!("refused: {why}"));
            }
            Verdict::Warn(of) => say(format!("warning: {of}")),
        }
    }
    say(format!("warning: {LOST}"));
    say("");
    if !goes {
        let refused = "an import with these flags would be refused";
        say(refused);
        bail!(refused);
    }
    say("an import with these flags would go ahead");
    Ok(())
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
    (target.query_dropping(&live.links, |links| claim(live, links, run))).await?;
    target.query(&create(stage, run)).await?;

    let total = total(dump);
    let mut rows = stage.rows();
    let mut waiting: Vec<Row> = Vec::new();
    let mut bytes = 0;
    let mut pace = Pace::default();
    let mut loaded = 0;
    let mut reported = Instant::now();
    progress(format!("loading {total} rows"));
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
                progress(format!(
                    "D1 failed on {count} rows at once ({error}); trying fewer"
                ));
            }
            Err(fault) => return Err(fault),
        }
        if loaded == total || reported.elapsed() >= PROGRESS_EVERY {
            progress(format!("loaded {loaded} of {total} rows"));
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

/// Drops the tables, once the rows of `links` have let go of their parents, but
/// for those that a constraint keeps from it.
fn drop_tables<'a>(tables: &[String], links: &[Link]) -> Vec<Statement<'a>> {
    let links = links.iter().filter(|(table, _)| tables.contains(table));
    let cut = links.map(|(table, column)| {
        let (table, column) = (quote(table), quote(column));
        format!("UPDATE OR IGNORE {table} SET {column} = NULL WHERE {column} IS NOT NULL")
    });
    let drop = (tables.iter()).map(|table| format!("DROP TABLE {}", quote(table)));
    cut.chain(drop).map(sql).collect()
}

fn claim(live: &Live, links: &[Link], run: &str) -> Vec<Statement<'static>> {
    let mut batch = vec![defer_foreign_keys()];
    batch.extend(drop_tables(&live.temporary, links));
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
    links: &[Link],
    run: &str,
    history: Vec<Statement<'a>>,
) -> Vec<Statement<'a>> {
    let mut batch = vec![defer_foreign_keys(), owned(run)];
    batch.extend(history);
    let drop = |kind: &str, name: &String| sql(format!("DROP {kind} {}", quote(name)));
    batch.extend(live.views.iter().map(|view| drop("VIEW", view)));
    // A view takes its own triggers with it.
    batch.extend((live.triggers.iter()).map(|trigger| drop("TRIGGER IF EXISTS", trigger)));
    batch.extend(drop_tables(&live.tables, links));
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
    let batch = |links: &[Link]| {
        let mut batch = vec![defer_foreign_keys(), owned(run)];
        batch.extend(drop_tables(&live.temporary, links));
        batch
    };
    let dropped = target.query_dropping(&live.links, batch).await;
    dropped.map(|_| ())
}

/// A table, and a column of its that references another.
type Link = (String, String);

/// What the database holds before the import, its migration history and the
/// tables of SQLite and workerd aside.
struct Live {
    /// Imports' own tables, the marker among them; like `tables`, each before
    /// those it references.
    temporary: Vec<String>,
    tables: Vec<String>,
    views: Vec<String>,
    triggers: Vec<String>,
    /// The tables, and the columns in them, whose rows a delete would cascade to
    /// when a table that they reference is dropped.
    links: Vec<Link>,
    /// The indexes and triggers of the tracking table, which stay.
    kept_indexes: Vec<String>,
    kept_triggers: Vec<String>,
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
                progress(format!(
                    "{}; waiting up to {} seconds",
                    super::super::answered(status, &answer),
                    BUSY_TIMEOUT.as_secs()
                ));
                told = true;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Runs a batch that drops tables. Dropping one deletes its rows, and D1
    /// refuses a delete that cascades through more than 10 of them. Only then is
    /// the batch sent again, made to cut `links` first: a write can fail where a
    /// drop doesn't.
    async fn query_dropping<'s>(
        &self,
        links: &[Link],
        batch: impl Fn(&[Link]) -> Vec<Statement<'s>>,
    ) -> Result<Reply, Fault> {
        match self.query(&batch(&[])).await {
            Err(Fault::Refused(error)) if error.to_string().contains(TOO_DEEP) => {
                self.query(&batch(links)).await
            }
            answer => answer,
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
        // They would answer in place of what the import asks SQLite for.
        let shadows = "SELECT name FROM sqlite_schema WHERE type IN ('table', 'view')
             AND (lower(substr(name, 1, 7)) = 'pragma_' OR lower(name) = 'json_each')";
        let shadows = self.query(&[sql(shadows)]).await?;
        let shadows = shadows.results.first();
        if let Some(name) = shadows.and_then(|found| found.texts("name").pop()) {
            return Err(Fault::Refused(anyhow!(
                "the database holds {name:?}, a name that SQLite uses for itself, so an import can't read its schema: rename it or drop it first"
            )));
        }
        // A virtual table takes its shadow tables with it.
        let queries = [
            "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type IN ('table', 'virtual')",
            "SELECT name FROM sqlite_schema WHERE type = 'view'",
            "SELECT name, tbl_name FROM sqlite_schema WHERE type = 'trigger'",
            "SELECT name, tbl_name FROM sqlite_schema WHERE type = 'index'",
            // No link if it can't be set to NULL.
            "SELECT s.name AS child, f.\"table\" AS parent, ifnull(f.\"to\", '') AS key, iif(
                 f.on_delete = 'CASCADE' AND EXISTS (
                     SELECT 1 FROM pragma_table_info(s.name) AS c WHERE c.name = f.\"from\" AND NOT c.pk),
                 f.\"from\", '') AS link
             FROM sqlite_schema AS s, pragma_foreign_key_list(s.name) AS f WHERE s.type = 'table'",
        ];
        let reply = self.query(&queries.map(sql)).await?;
        let [tables, views, triggers, indexes, references] = &reply.results[..] else {
            let error = anyhow!("D1 answered {} of 5 statements", reply.results.len());
            return Err(Fault::Refused(error));
        };
        let taken =
            |table: &String| !is_reserved(table) && !tracking_table.eq_ignore_ascii_case(table);
        let tables = tables.texts("name").into_iter().filter(taken);
        let (temporary, tables) = tables.partition(|table| is_temporary(table));
        let (keys, links) = (references.texts("key"), references.texts("link"));
        let references: Vec<_> = (references.texts("child").into_iter())
            .zip(references.texts("parent"))
            .collect();
        // The names on tables that `of` takes.
        let names = |objects: &Results, of: &dyn Fn(&String) -> bool| -> Vec<String> {
            (objects.texts("name").into_iter())
                .zip(objects.texts("tbl_name"))
                .filter(|(_, table)| of(table))
                .map(|(name, _)| name)
                .collect()
        };
        let kept = |table: &String| tracking_table.eq_ignore_ascii_case(table);
        let temporary = children_first(temporary, &references);
        let tables = children_first(tables, &references);
        // Only loops leave a child to be dropped with its parent or after it.
        let place = |name: &String| {
            let mut ordered = temporary.iter().chain(&tables);
            ordered.position(|table| table.eq_ignore_ascii_case(name))
        };
        // A change of a column that is referenced itself would cascade too.
        let is_key = |table: &str, column: &str| {
            let mut referenced = references.iter().zip(&keys);
            referenced.any(|((_, parent), key)| {
                parent.eq_ignore_ascii_case(table) && key.eq_ignore_ascii_case(column)
            })
        };
        let links = (references.iter().zip(links))
            .filter(|((child, parent), link)| {
                let outlives = place(parent).is_some_and(|at| Some(at) <= place(child));
                outlives && !link.is_empty() && !is_key(child, link)
            })
            .map(|((child, _), link)| (child.clone(), link))
            .collect();
        Ok(Live {
            links,
            temporary,
            tables,
            views: views.texts("name"),
            triggers: names(triggers, &taken),
            kept_indexes: names(indexes, &kept),
            kept_triggers: names(triggers, &kept),
        })
    }

    /// How many rows each of `tables` holds, where D1 says.
    async fn counts(
        &self,
        tables: impl IntoIterator<Item = &String>,
    ) -> Result<Vec<Option<u64>>, Fault> {
        let queries: Vec<_> = (tables.into_iter())
            .map(|table| sql(format!("SELECT count(*) AS n FROM {}", quote(table))))
            .collect();
        let reply = self.query(&queries).await?;
        let counted = reply.results.iter().map(|counted| counted.results.first());
        let mut counted = counted.map(|row| row?.get("n")?.as_u64());
        Ok((queries.iter()).map(|_| counted.next().flatten()).collect())
    }

    /// The Ceiling of the App's Instance, in MB, if it has one.
    async fn ceiling_mb(&self) -> anyhow::Result<Option<u64>> {
        #[derive(Deserialize)]
        struct App {
            instances: Vec<Instance>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Instance {
            running: bool,
            memory_mb: Option<u64>,
        }

        let path = app_path(self.app);
        let answer = self.connection.request(Method::GET, &path, None).await?;
        let App { instances } =
            serde_json::from_slice(&super::super::success(answer)?).context("decode the App")?;
        // A Roll lists the one that it starts last.
        let running = instances.into_iter().find(|instance| instance.running);
        let running = running
            .with_context(|| format!("App {} has no running Instance; try again", self.app))?;
        Ok(running.memory_mb)
    }

    /// Checks that every table holds as many rows as the dump's.
    async fn compare(&self, dump: &Dump) -> anyhow::Result<()> {
        let names = dump.tables().iter().map(|table| &table.name);
        let counts = self.counts(names).await?;
        let different: Vec<_> = (dump.tables().iter().zip(counts))
            .filter(|(table, count)| *count != Some(table.rows))
            .map(|(table, count)| {
                let count = count.map_or("an unknown number of".into(), |n| n.to_string());
                format!("{:?} holds {count} rows, not {}", table.name, table.rows)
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
