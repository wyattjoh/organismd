//! `organismctl d1 <app> import`: loads a dump beside an App's live tables in
//! small transactions, then puts it in their place with one.

mod findings;
mod history;
mod stop;

use std::cell::Cell;
use std::collections::HashSet;
use std::fmt::Display;
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use bytes::Bytes;
use clap::Args;
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value};
use tempfile::TempDir;

use super::super::apps::app_path;
use super::super::connection::{Connection, Failure};
use super::dump::{self, Dump, Param, Row, SHADOWS, Stage, Statement, is_reserved, quote};
use crate::metrics::printable;
use crate::token;
use findings::{Known, Verdict, findings};
use history::{Recorded, Tracking, is_migrations};
use stop::{Signals, Stopped};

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
/// What it says once something else has changed what this import read.
const SCHEMA_CHANGED: &str =
    "the schema of the database has changed since the import began, run it again";
const ROWS_CHANGED: &str =
    "the rows of the database have changed since the import began, run it again";
const IMPORTS_CHANGED: &str =
    "the temporary tables of other imports have changed since the import began, run it again";
/// What it says of a batch that is sent again, but was applied.
const LOADED: &str = "D1 loaded rows that it said it had failed on, so the import stops";

/// The objects of a database that are neither SQLite's nor workerd's own, nor
/// belong to an import's temporary tables.
const OWN_OBJECTS: &str = "lower(substr(tbl_name, 1, 7)) <> 'sqlite_'
     AND lower(substr(tbl_name, 1, 4)) <> '_cf_'
     AND lower(substr(tbl_name || '_', 1, 17)) <> '_organism_import_'";
/// The tables whose names answer for a pragma that [`Target::live`] asks.
const ASKED: [&str; 3] = [
    "pragma_table_list",
    "pragma_table_info",
    "pragma_foreign_key_list",
];

/// The most bytes of rows in one request, unless it is a single row. workerd
/// takes 32 MiB, and counts a text twice if it isn't all Latin-1, and a blob
/// that is sent as numbers three times. So a row of 8 MiB, D1's limit, fits.
const BATCH_BYTES: usize = 4 * 1024 * 1024;
const PROGRESS_EVERY: Duration = Duration::from_secs(2);
/// What no import can keep.
const LOST: &str = "whatever the App writes before the import ends is lost";
/// How long a request waits for a Roll to end or an Instance to start, which is
/// longer than organismd's default timeout for a Roll.
const BUSY_TIMEOUT: Duration = Duration::from_secs(180);
/// How long a failed import tries to remove its temporary tables. An Instance
/// that organismd restarts waits up to 24 seconds for the database.
const DISCARD_TIMEOUT: Duration = Duration::from_secs(60);
/// The same for one that an operator stopped.
const STOPPED_TIMEOUT: Duration = Duration::from_secs(10);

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
/// two, and its error through [`printable`] as well. A Ctrl-C may also end what
/// reads the output, which must not keep the import from its cleanup.
fn say(line: impl Display) {
    let _ = writeln!(io::stdout(), "{}", printable(&line.to_string()));
}

fn progress(line: impl Display) {
    let _ = writeln!(io::stderr(), "organismd: {}", printable(&line.to_string()));
}

/// Prints the error of an import that fails, and answers with the exit code.
pub async fn run(
    connection: &Connection,
    app: &str,
    database: &str,
    path: &Path,
    options: &Options,
) -> i32 {
    let Err(error) = import(connection, app, database, path, options).await else {
        return 0;
    };
    let message = printable(&format!("{error:#}"));
    let _ = writeln!(io::stderr(), "error: {message}");
    (error.downcast_ref::<Stopped>()).map_or(1, |stopped| stopped.code)
}

/// What an import needs to know before it writes anything.
struct Prepared {
    dump: Dump,
    live: Live,
    tracking: Tracking,
    /// The names that the tracking table is to hold, unless it holds them.
    names: Option<Param>,
}

/// Checks the dump and the App. Answers nothing if that was all to do.
async fn prepare(
    target: &Target<'_>,
    dir: &Arc<TempDir>,
    path: &Path,
    options: &Options,
) -> anyhow::Result<Option<Prepared>> {
    let declared = target.tracking_tables().await?;
    let tracking = target.tracking(&declared).await?;
    progress(format!("checking {}", path.display()));
    let (path, dir, table) = (path.to_owned(), Arc::clone(dir), tracking.table.clone());
    let (dump, recorded) = aside(move || -> anyhow::Result<(Dump, Recorded)> {
        let dump = Dump::open(&path, dir, &declared)?;
        let recorded = history::recorded(&dump, &table)?;
        Ok((dump, recorded))
    })
    .await??;
    let live = target.live(&tracking.declared).await?;
    let rows = target.counts(&live.tables).await?;
    let rows: Option<Vec<_>> = rows.into_iter().collect();
    let known = Known {
        app: target.app,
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
        return report(&known, verdicts).map(|()| None);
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
    Ok(Some(Prepared {
        dump,
        live,
        tracking,
        names,
    }))
}

/// Runs work that blocks on a thread of its own. Nothing waits for the thread
/// once the import is stopped, as the runtime would for one of its own.
async fn aside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> anyhow::Result<T> {
    let (sender, done) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        // As much as the main thread usually has.
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let _ = sender.send(work());
        })?;
    done.await.context("checking the dump failed")
}

async fn import(
    connection: &Connection,
    app: &str,
    database: &str,
    path: &Path,
    options: &Options,
) -> anyhow::Result<()> {
    let stopped = Cell::new(None);
    let mut signals = Signals::new(&stopped)?;
    let target = Target {
        connection,
        app,
        database,
        query: super::route(app, database, "query"),
        stopped: &stopped,
    };
    let dir = dump::private_dir()?;
    let prepared = tokio::select! {
        biased;
        () = signals.next() => {
            // The thread that checks the dump may still hold it.
            let _ = std::fs::remove_dir_all(dir.path());
            return Err(target.ended(
                "the import was stopped before it wrote anything; the live data is unchanged".into(),
            ));
        }
        prepared = prepare(&target, &dir, path, options) => prepared?,
    };
    let Some(Prepared {
        dump,
        live,
        tracking,
        names,
    }) = prepared
    else {
        return Ok(());
    };

    progress(LOST);

    let run = token::hex(&token::random::<8>()?);
    let stage = dump.stage(&format!("{MARKER}_{run}_"))?;
    let claim = |links: &[Link]| claim(&live, &tracking, options.replace, links, &run);
    // An earlier import may still ask whether its swap took effect.
    let displaces = live.temporary.iter().any(|table| is_marker(table));
    let loaded = tokio::select! {
        biased;
        () = signals.next() => {
            progress("stopping, and removing what was loaded");
            Err(Fault::Stopped)
        }
        loaded = load(&target, &dump, &stage, &live.links, claim, &run) => loaded,
    };
    if let Err(fault) = loaded {
        return Err(give_up(&target, &mut signals, displaces, &run, fault).await);
    }
    progress("putting the imported tables in place");
    let swap = |links: &[Link]| {
        let mut history = tracking.unchanged();
        history.extend(names.iter().flat_map(|names| tracking.replace(names)));
        swap(&dump, &stage, &live, links, &run, history)
    };
    let placed = put_in_place(&target, &dump, &tracking.declared, &live.links, &run, swap);
    let told = || {
        progress("waiting to learn whether the import took effect; stop it again to exit at once")
    };
    let unclear =
        "it is not clear whether the import took effect: check the data before importing again";
    match signals.outlast(placed, told).await {
        Some(Ok(())) => {}
        Some(Err(Fault::Unknown(error))) => {
            return Err(target.ended(format!("{error:#}; {unclear}")));
        }
        Some(Err(fault)) => {
            return Err(give_up(&target, &mut signals, displaces, &run, fault).await);
        }
        None => {
            return Err(target.ended(format!(
                "the import was stopped without D1's answer; {unclear}. Its temporary tables may be left, which the next import removes"
            )));
        }
    }

    let counted = tokio::select! {
        biased;
        () = signals.next() => {
            return Err(target.ended(
                "the import has taken effect, but was stopped before it compared the row counts".into(),
            ));
        }
        counted = target.compare(&dump) => counted,
    };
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

/// Sends the swap, and if its answer doesn't say so, asks D1 whether it took
/// effect. [`Fault::Unknown`] is then all that leaves it open; after any other
/// the live data is as it was.
async fn put_in_place<'s>(
    target: &Target<'_>,
    dump: &Dump,
    declared: &[String],
    links: &[Link],
    run: &str,
    swap: impl Fn(&[Link]) -> Vec<Statement<'s>>,
) -> Result<(), Fault> {
    let fault = match target.query_dropping(links, swap).await {
        Ok(_) => return Ok(()),
        Err(fault @ (Fault::Unknown(_) | Fault::Internal(_))) => fault,
        Err(fault) => return Err(fault),
    };
    progress(format!("{fault}; asking D1 whether the import took effect"));
    // Only a swap leaves no marker: this run's, even if an earlier answer to this
    // was lost, or that of another import which began meanwhile, since one that
    // fails leaves its own. Once this run is abandoned, a swap still on its way
    // fails.
    match repeat(BUSY_TIMEOUT, async || abandon(target, run).await).await {
        Ok(()) => Err(Fault::Refused(anyhow!(
            "{fault}; D1 says that the import did not take effect"
        ))),
        Err(Fault::Ended) => {
            let holds = async || target.holds(dump, declared).await;
            repeat(BUSY_TIMEOUT, holds)
                .await
                .map_err(|left| Fault::Unknown(anyhow!("{fault}; {left}")))?;
            progress("D1 says that the import took effect");
            Ok(())
        }
        Err(Fault::TakenOver) => Err(Fault::Unknown(anyhow!(
            "{fault}; another import has begun since, so D1 can't tell"
        ))),
        Err(left) => Err(Fault::Unknown(anyhow!("{fault}; {left}"))),
    }
}

/// Cleans up after an import that left the live data as it was, and answers
/// with its error.
async fn give_up(
    target: &Target<'_>,
    signals: &mut Signals<'_>,
    displaces: bool,
    run: &str,
    fault: Fault,
) -> anyhow::Error {
    let within = match target.stopped.get() {
        Some(_) => STOPPED_TIMEOUT,
        None => DISCARD_TIMEOUT,
    };
    let mut stays = "";
    let left = match fault {
        // Whatever there is belongs to the other import.
        Fault::TakenOver | Fault::Ended => None,
        _ => tokio::select! {
            biased;
            () = signals.next() => Some("stopped before D1 answered".into()),
            discarded = discard(target, displaces, run, within) => match discarded {
                Ok(()) if displaces => {
                    stays = "; it leaves the table \"_organism_import\", which the next import removes";
                    None
                }
                Ok(()) | Err(Fault::TakenOver) => None,
                // The claim may be on its way still, unless D1 refused it.
                Err(Fault::Ended) => matches!(fault, Fault::Unknown(_) | Fault::Stopped)
                    .then(|| "D1 has none yet".into()),
                Err(left) => Some(left.to_string()),
            },
        },
    };
    let unchanged = "this import left the live data unchanged";
    target.ended(match left {
        None => format!("{fault}; {unchanged}{stays}"),
        Some(left) => format!(
            "{fault}; {unchanged}, but its temporary tables may be left, which the next import removes: {left}"
        ),
    })
}

/// Makes a request that may be applied more than once until its answer is
/// clear, or for as long as `within`.
async fn repeat(
    within: Duration,
    request: impl AsyncFn() -> Result<(), Fault>,
) -> Result<(), Fault> {
    let started = Instant::now();
    let mut last = None;
    loop {
        let left = within.saturating_sub(started.elapsed());
        let fault = match tokio::time::timeout(left, request()).await {
            Ok(Err(fault @ (Fault::Unsent(_) | Fault::Internal(_) | Fault::Unknown(_)))) => fault,
            Ok(answer) => return answer,
            Err(_) => {
                let silent = || Fault::Unknown(anyhow!("D1 gave no answer in time"));
                return Err(last.unwrap_or_else(silent));
            }
        };
        if last.is_none() {
            progress(format!(
                "{fault}; asking again for up to {} seconds",
                within.as_secs()
            ));
        }
        last = Some(fault);
        tokio::time::sleep(Duration::from_secs(1)).await;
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

/// The marker's own name, which SQLite takes in any case.
fn is_marker(table: &str) -> bool {
    table.eq_ignore_ascii_case(MARKER)
}

/// Takes the database over from any earlier import, then fills the temporary
/// tables. A lost answer ends it, and no row is ever loaded twice.
async fn load<'s>(
    target: &Target<'_>,
    dump: &Dump,
    stage: &Stage<'_>,
    links: &[Link],
    claim: impl Fn(&[Link]) -> Vec<Statement<'s>>,
    run: &str,
) -> Result<(), Fault> {
    target.query_dropping(links, claim).await?;
    target.query(&create(stage, run)).await?;

    let total = total(dump);
    let mut rows = stage.rows();
    let mut waiting: Vec<Row> = Vec::new();
    let mut bytes = 0;
    let mut pace = Pace::default();
    let mut loaded = 0;
    let mut number = 0;
    let mut reported = Instant::now();
    progress(format!("loading {total} rows"));
    loop {
        while waiting.len() < pace.rows && bytes < BATCH_BYTES {
            let Some(row) = rows.next() else { break };
            let row = row.map_err(Fault::Refused)?;
            bytes += row.size();
            waiting.push(row);
        }
        if waiting.is_empty() {
            break;
        }
        // A large row goes alone, or the request may be over workerd's limit.
        let mut size = 0;
        let fits = (waiting.iter().take(pace.rows)).take_while(|row| {
            size += row.size();
            size <= BATCH_BYTES
        });
        let count = fits.count().max(1);
        let mut batch = next_batch(run, number);
        batch.extend(stage.statements(&waiting[..count]));
        match target.query(&batch).await {
            Ok(reply) => {
                pace.loaded(count, reply.took);
                number += 1;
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

/// Fails its whole transaction with `message` if `condition` holds. D1 has no
/// RAISE outside a trigger, and this error repeats the path that it was given.
fn fail_if<'a>(
    message: &str,
    condition: impl Display,
    params: impl IntoIterator<Item = &'a Param>,
) -> Statement<'a> {
    Statement {
        sql: format!(
            "SELECT json_extract('{{}}', {}) WHERE {condition}",
            text(message)
        ),
        params: params.into_iter().collect(),
    }
}

/// Fails its whole transaction unless `run` still owns the database.
fn owned(run: &str) -> Statement<'static> {
    let run = text(run);
    let lost = format!("NOT EXISTS (SELECT 1 FROM {MARKER} WHERE run = {run})");
    fail_if(TAKEN_OVER, lost, [])
}

/// What starts the batch of rows of this number, whose transaction fails if
/// one of the same number was applied.
fn next_batch(run: &str, number: u64) -> Vec<Statement<'static>> {
    let applied = format!("(SELECT batch FROM {MARKER}) <> {number}");
    vec![
        owned(run),
        fail_if(LOADED, applied, []),
        sql(format!("UPDATE {MARKER} SET batch = {number} + 1")),
    ]
}

/// Lists the database's own objects, with their SQL.
fn schema() -> String {
    format!(
        "SELECT json_group_array(json_array(type, name, sql) ORDER BY type, name) AS schema
         FROM sqlite_schema WHERE {OWN_OBJECTS}"
    )
}

/// Lists the same for a comparison of a dump with what an import made of it, in
/// which SQLite has written the tables' SQL anew: so this has their columns. The
/// App's tracking tables are left out.
fn contents(declared: &[String]) -> String {
    let declared: Vec<_> = declared.iter().map(|table| text(table)).collect();
    format!(
        "SELECT json_group_array(json_array(type, name, iif(type = 'table', (
             SELECT json_group_array(c.name || ' ' || c.type || iif(c.pk, '!', '') ORDER BY c.cid) || ''
             FROM pragma_table_xinfo(s.name, 'main') AS c), sql)) ORDER BY type, name) AS contents
         FROM sqlite_schema AS s
         WHERE sql IS NOT NULL AND {OWN_OBJECTS} AND tbl_name COLLATE NOCASE NOT IN ({})",
        declared.join(", ")
    )
}

fn defer_foreign_keys() -> Statement<'static> {
    sql("PRAGMA defer_foreign_keys = on")
}

/// Drops the tables, once the rows of `links` have let go of their parents, but
/// for those that a constraint keeps from it. Where a row can't be without a
/// parent, it becomes its own if it can.
fn drop_tables<'a>(tables: &[String], links: &[Link]) -> Vec<Statement<'a>> {
    let links = links.iter().filter(|link| tables.contains(&link.table));
    let cut = links.flat_map(|link| {
        let (table, column) = (quote(&link.table), quote(&link.column));
        let set = format!("UPDATE OR IGNORE {table} SET {column} =");
        let own = link.own_key.as_ref().map(|key| {
            let key = quote(key);
            format!("{set} {key} WHERE {column} IS NOT NULL AND {column} IS NOT {key}")
        });
        let clear = format!("{set} NULL WHERE {column} IS NOT NULL");
        [clear].into_iter().chain(own)
    });
    let drop = (tables.iter()).map(|table| format!("DROP TABLE {}", quote(table)));
    cut.chain(drop).map(sql).collect()
}

/// Removes what earlier imports left and sets the marker, unless the database is
/// no longer what the operator was told of.
fn claim<'a>(
    live: &'a Live,
    tracking: &'a Tracking,
    replace: bool,
    links: &[Link],
    run: &str,
) -> Vec<Statement<'a>> {
    let mut batch = vec![defer_foreign_keys()];
    batch.extend(tracking.unchanged());
    // Without --replace all of them were empty.
    let empty = (live.tables.iter()).filter(|table| !replace && !is_migrations(table));
    batch.extend(empty.map(|table| {
        let filled = format!("EXISTS (SELECT 1 FROM {})", quote(table));
        fail_if(ROWS_CHANGED, filled, [])
    }));
    let staged = format!("({STAGED}) IS NOT ?");
    batch.push(fail_if(IMPORTS_CHANGED, staged, [&live.staged]));
    batch.extend(drop_tables(&live.temporary, links));
    batch.push(sql(format!(
        "CREATE TABLE {MARKER} (run TEXT NOT NULL, batch INTEGER NOT NULL)"
    )));
    batch.push(sql(format!(
        "INSERT INTO {MARKER} VALUES ({}, 0)",
        text(run)
    )));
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

/// What the marker holds once [`abandon`] has given up `run`.
fn abandoned(run: &str) -> String {
    format!("{run} abandoned")
}

/// Gives up a run for good: whatever it sent that D1 has yet to apply fails.
/// The marker stays, so this can be asked again, and [`Fault::Ended`] still
/// tells that something else removed it.
async fn abandon(target: &Target<'_>, run: &str) -> Result<(), Fault> {
    let abandoned = abandoned(run);
    let mark = format!(
        "UPDATE {MARKER} SET run = {} WHERE run = {}",
        text(&abandoned),
        text(run)
    );
    let marked = target.query(&[sql(mark), owned(&abandoned)]).await;
    marked.map(|_| ())
}

/// Removes the temporary tables of an import that didn't take effect, if it
/// still owns the database. One that `displaces` another's marker leaves its own:
/// the other may yet ask, and would take none for its own success.
async fn discard(
    target: &Target<'_>,
    displaces: bool,
    run: &str,
    within: Duration,
) -> Result<(), Fault> {
    let started = Instant::now();
    repeat(within, async || abandon(target, run).await).await?;
    let abandoned = abandoned(run);
    let drop = async || {
        let mut live = target.live(&[]).await?;
        live.temporary
            .retain(|table| !(displaces && is_marker(table)));
        let batch = |links: &[Link]| {
            let mut batch = vec![defer_foreign_keys(), owned(&abandoned)];
            batch.extend(drop_tables(&live.temporary, links));
            batch
        };
        let dropped = target.query_dropping(&live.links, batch).await;
        dropped.map(|_| ())
    };
    match repeat(within.saturating_sub(started.elapsed()), drop).await {
        // An earlier request did it, whose answer was lost.
        Err(Fault::Ended) => Ok(()),
        dropped => dropped,
    }
}

/// A column that references a table, whose rows go with the other's.
struct Link {
    table: String,
    column: String,
    /// The key that it references, if that is one of the same table.
    own_key: Option<String>,
}

/// What the database holds before the import, its migration history and the
/// tables of SQLite and workerd aside.
struct Live {
    /// Imports' own tables, the marker among them; like `tables`, each before
    /// those it references.
    temporary: Vec<String>,
    /// What [`STAGED`] answered.
    staged: Param,
    tables: Vec<String>,
    views: Vec<String>,
    triggers: Vec<String>,
    /// Those through which a delete would cascade when a table is dropped.
    links: Vec<Link>,
    /// The indexes and triggers of the App's tracking tables, which stay.
    kept_indexes: Vec<String>,
    kept_triggers: Vec<String>,
    /// Why an import can't trust what SQLite says of this database, if so.
    shadow: Option<String>,
}

/// Lists the imports' own tables.
const STAGED: &str = "SELECT json_group_array(name ORDER BY name) AS staged FROM sqlite_schema
     WHERE type = 'table' AND lower(substr(name || '_', 1, 17)) = '_organism_import_'";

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
    /// It reached no Instance, for a reason that may pass.
    Unsent(anyhow::Error),
    /// None of it was applied.
    Refused(anyhow::Error),
    /// D1 itself failed and applied none of it, but may take a smaller one.
    Internal(String),
    /// None of it was applied, since another import owns the database.
    TakenOver,
    /// None of it was applied, since no import owns the database.
    Ended,
    /// An operator stopped the import first.
    Stopped,
    /// It may have been applied.
    Unknown(anyhow::Error),
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Unsent(error) | Self::Refused(error) | Self::Unknown(error) => {
                write!(f, "{error:#}")
            }
            Self::Internal(error) => f.write_str(error),
            Self::TakenOver => f.write_str(TAKEN_OVER),
            Self::Ended => write!(f, "{TAKEN_OVER} and ended"),
            Self::Stopped => f.write_str("the import was stopped"),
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
        return Fault::Unsent(error);
    }
    if !status.is_client_error() || status == StatusCode::CONFLICT {
        return Fault::Unknown(error);
    }
    // organismd always says why, so this is another's answer.
    let Ok(Refusal { error: message }) = serde_json::from_slice(body) else {
        return Fault::Unknown(error);
    };
    let says = |text: &str| message.contains(text);
    let refusals = [
        MIGRATED,
        SCHEMA_CHANGED,
        ROWS_CHANGED,
        IMPORTS_CHANGED,
        LOADED,
    ];
    let from_d1 = status == StatusCode::BAD_REQUEST && message.starts_with("D1 database ");
    if says(TAKEN_OVER) {
        Fault::TakenOver
    } else if says(&format!("no such table: {MARKER}:")) {
        Fault::Ended
    } else if let Some(refusal) = refusals.into_iter().find(|refusal| says(refusal)) {
        Fault::Refused(anyhow!(refusal))
    } else if says("Network connection lost") || says("its SQL may have run") {
        Fault::Unknown(error)
    } else if says("internal error; reference") {
        Fault::Internal(message)
    } else if from_d1 && !says("SQLITE_") {
        // Only SQLite's own errors are known to roll the transaction back.
        Fault::Unknown(anyhow!(message))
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
    /// The exit code for the signal that stopped the import, if one has.
    stopped: &'a Cell<Option<i32>>,
}

impl Target<'_> {
    /// The error of an import that ended, which a signal may have caused.
    fn ended(&self, message: String) -> anyhow::Error {
        match self.stopped.get() {
            Some(code) => Stopped { code, message }.into(),
            None => anyhow!(message),
        }
    }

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
        let stopped = self.stopped.get();
        let mut told = false;
        loop {
            let sent = Instant::now();
            let request = (self.connection).request(Method::POST, &self.query, Some(body.clone()));
            let (status, answer) = request.await.map_err(|failure| match failure {
                Failure::NotSent(error) => Fault::Unsent(error),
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
            let waited = self.stopped.get().is_some() || started.elapsed() >= BUSY_TIMEOUT;
            if !busy || waited {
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
            if self.stopped.get() != stopped {
                return Err(fault(status, &answer));
            }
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
                let reply = self.query(&batch(links)).await;
                reply.map_err(|fault| match fault {
                    Fault::Refused(error) if error.to_string().contains(TOO_DEEP) => {
                        Fault::Refused(anyhow!(
                            "rows that the import removes reference each other in chains too long for D1 to delete, through ON DELETE CASCADE columns that can't be cleared: delete those rows first, the last of each chain before the others ({error})"
                        ))
                    }
                    fault => fault,
                })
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
        let queries = [history::existing(tables), schema()];
        let found = self.query(&queries.map(sql)).await?;
        let texts = |at: usize, column| {
            (found.results.get(at)).map_or_else(Vec::new, |found| found.texts(column))
        };
        let schema = texts(1, "schema").pop();
        let schema = schema.context("D1 did not list the schema of the database")?;
        let found = texts(0, "name");
        let tracking = |table: &String| Tracking::new(table.clone(), tables, schema);
        let table = match (&found[..], tables) {
            ([table], _) => table,
            ([], [table]) => return Ok(tracking(table)),
            (found, _) => {
                let unclear = format!(
                    "the App's Workers name different migrations tables for database {:?}, and {} of them exist, so it is not clear which one counts: {}; give each Worker the same migrations_table",
                    self.database,
                    if found.is_empty() { "none" } else { "several" },
                    named(tables)
                );
                return Ok(tracking(&tables[0]).unclear(unclear));
            }
        };
        let listed = self.query(&[sql(history::list(table))]).await?;
        let listed = listed.results.first().map(|listed| listed.texts("names"));
        let listed = listed.and_then(|mut names| names.pop());
        listed
            .and_then(|listed| tracking(table).listed(listed).ok())
            .with_context(|| format!("D1 did not list the migrations in {table:?}"))
    }

    /// Reads what the database holds beside the App's `tracking` tables.
    async fn live(&self, tracking: &[String]) -> Result<Live, Fault> {
        let shadows = self.query(&[sql(SHADOWS)]).await?;
        let shadows = shadows.results.first();
        let shadows = shadows.map_or_else(Vec::new, |found| found.texts("name"));
        let asked = |name: &&String| ASKED.iter().any(|asked| asked.eq_ignore_ascii_case(name));
        let asked = shadows.iter().find(asked);
        let shadow = asked.or(shadows.first()).map(|name| {
            format!(
                "the database holds {name:?}, a name that SQLite uses for itself, so an import can't rely on what it reads there: rename it or drop it first"
            )
        });
        if let (Some(_), Some(shadow)) = (asked, &shadow) {
            return Err(Fault::Refused(anyhow!(shadow.clone())));
        }
        // A virtual table takes its shadow tables with it.
        let queries = [
            "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type IN ('table', 'virtual')",
            "SELECT name FROM sqlite_schema WHERE type = 'view'",
            "SELECT name, tbl_name FROM sqlite_schema WHERE type = 'trigger'",
            "SELECT name, tbl_name FROM sqlite_schema WHERE type = 'index'",
            STAGED,
            // No link if it is part of the primary key.
            "SELECT s.name AS child, f.\"table\" AS parent, ifnull(f.\"to\", '') AS key, iif(
                 f.on_delete = 'CASCADE' AND EXISTS (
                     SELECT 1 FROM pragma_table_info(s.name) AS c WHERE c.name = f.\"from\" AND NOT c.pk),
                 f.\"from\", '') AS link, iif(
                 lower(f.\"table\") = lower(s.name) AND NOT EXISTS (
                     SELECT 1 FROM pragma_foreign_key_list(s.name) AS o WHERE o.id = f.id AND o.seq > 0),
                 coalesce(f.\"to\", (SELECT c.name FROM pragma_table_info(s.name) AS c WHERE c.pk), ''),
                 '') AS own
             FROM sqlite_schema AS s, pragma_foreign_key_list(s.name) AS f WHERE s.type = 'table'",
        ];
        let reply = self.query(&queries.map(sql)).await?;
        let [tables, views, triggers, indexes, staged, references] = &reply.results[..] else {
            let error = anyhow!("D1 answered {} of 6 statements", reply.results.len());
            return Err(Fault::Refused(error));
        };
        let staged = staged.texts("staged").pop();
        let staged = staged
            .context("D1 did not list the temporary tables")
            .map_err(Fault::Refused)?;
        let kept = |table: &String| tracking.iter().any(|kept| kept.eq_ignore_ascii_case(table));
        let taken = |table: &String| !is_reserved(table) && !kept(table);
        let tables = tables.texts("name").into_iter().filter(taken);
        let (temporary, tables) = tables.partition(|table| is_temporary(table));
        let (keys, links) = (references.texts("key"), references.texts("link"));
        let own_keys = references.texts("own");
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
        let links = (references.iter().zip(links).zip(own_keys))
            .filter(|(((child, parent), link), _)| {
                let outlives = place(parent).is_some_and(|at| Some(at) <= place(child));
                outlives && !link.is_empty() && !is_key(child, link)
            })
            .map(|(((child, _), column), own_key)| Link {
                table: child.clone(),
                column,
                own_key: Some(own_key).filter(|key| !key.is_empty()),
            })
            .collect();
        Ok(Live {
            links,
            temporary,
            staged: Param::Text(staged),
            tables,
            shadow,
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

    /// Refuses a database that doesn't hold what the import of `dump` makes.
    async fn holds(&self, dump: &Dump, declared: &[String]) -> Result<(), Fault> {
        let contents = contents(declared);
        let expected = dump.text(&contents).map_err(Fault::Refused)?;
        let found = self.query(&[sql(contents)]).await?;
        let found = found.results.first().map(|found| found.texts("contents"));
        if found != Some(vec![expected]) || !self.different(dump).await?.is_empty() {
            return Err(Fault::Refused(anyhow!(
                "the database doesn't hold what the dump does, so another import or the App may have changed it since"
            )));
        }
        Ok(())
    }

    /// The tables that hold another number of rows than the dump's.
    async fn different(&self, dump: &Dump) -> Result<Vec<String>, Fault> {
        let names = dump.tables().iter().map(|table| &table.name);
        let counts = self.counts(names).await?;
        let different = (dump.tables().iter().zip(counts))
            .filter(|(table, count)| *count != Some(table.rows))
            .map(|(table, count)| {
                let count = count.map_or("an unknown number of".into(), |n| n.to_string());
                format!("{:?} holds {count} rows, not {}", table.name, table.rows)
            })
            .collect();
        Ok(different)
    }

    /// Checks that every table holds as many rows as the dump's.
    async fn compare(&self, dump: &Dump) -> anyhow::Result<()> {
        let different = self.different(dump).await?;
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
        assert!(matches!(error, Fault::Ended));
        let error = at(bad, &d1("something new"));
        assert!(matches!(error, Fault::Unknown(_)));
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
