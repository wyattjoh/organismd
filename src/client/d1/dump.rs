//! A Cloudflare D1 export, loaded into a private SQLite database, checked, and
//! handed on as the statements that recreate it in an App's D1.

mod order;
mod rows;
mod source;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::ptr;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail, ensure};
use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
use rusqlite::limits::Limit;
use rusqlite::{Connection, OptionalExtension as _, ffi};

use order::Step;
pub use rows::{Param, Row, Statement};
use source::Source;

/// D1's limits: a statement is shorter than this,
const MAX_STATEMENT_BYTES: usize = 100_000;
/// binds no more parameters than this,
const MAX_PARAMETERS: usize = 100;
/// a table has no more columns than this,
const MAX_COLUMNS: usize = 100;
/// and a row, as a value, takes no more bytes than this.
const MAX_ROW_BYTES: i64 = 8 * 1024 * 1024;
/// The largest blob whose hex D1 still takes as one value.
const MAX_HEX_BLOB_BYTES: usize = MAX_ROW_BYTES as usize / 2;
/// The most that a table's column names may take in each INSERT, which leaves
/// room for 100 values of any kind.
const MAX_COLUMN_NAMES_BYTES: usize = 40_000;

/// A loaded and validated export. Its private files go when it is dropped.
pub struct Dump {
    // Declared before the directory, so that SQLite closes its files first.
    connection: Connection,
    tables: Vec<Table>,
    sources: Vec<Source>,
    steps: Vec<Step>,
    views: Vec<Object>,
    triggers: Vec<Object>,
    indexes: Vec<Object>,
    _dir: tempfile::TempDir,
}

#[derive(Debug)]
pub struct Table {
    pub name: String,
    pub rows: u64,
    pub columns: Vec<Column>,
    /// The table's AUTOINCREMENT counter in sqlite_sequence.
    pub autoincrement: Option<i64>,
    sql: String,
}

#[derive(Debug, PartialEq)]
pub struct Column {
    pub name: String,
    /// Computed by the database, so never inserted.
    pub generated: bool,
}

/// A view, trigger or index.
#[derive(Clone, Debug, PartialEq)]
pub struct Object {
    pub name: String,
    /// The table it belongs to; a view's is its own name.
    pub table: String,
    pub sql: String,
}

/// The dump's tables under temporary names.
pub struct Stage<'a> {
    dump: &'a Dump,
    /// One for each of [`Dump::tables`], in that order.
    pub tables: Vec<StagedTable>,
    /// Unique indexes that the temporary tables' foreign keys need before any
    /// row goes in, where the dump makes a parent key unique by CREATE INDEX.
    /// To be dropped once the tables have their own names and indexes.
    pub key_indexes: Vec<StagedIndex>,
    /// What each table's INSERT statements start with.
    inserts: Vec<String>,
}

#[derive(Debug)]
pub struct StagedTable {
    /// The table's temporary name.
    pub name: String,
    /// Its CREATE TABLE, whose foreign keys name the other temporary tables.
    pub sql: String,
}

#[derive(Debug)]
pub struct StagedIndex {
    pub name: String,
    pub sql: String,
}

impl Dump {
    /// Loads and validates the export at `path`. Its SQL is not trusted: it can
    /// reach nothing outside a temporary database. The tables `left_out`, with
    /// their indexes and triggers, are no part of what the dump recreates, but
    /// [`Dump::read`] still reads them.
    pub fn open(path: &Path, left_out: &[&str]) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        Self::load(bytes, left_out).with_context(|| format!("import {}", path.display()))
    }

    fn load(sql: Vec<u8>, left_out: &[&str]) -> anyhow::Result<Self> {
        // NUL-terminated, or SQLite copies all that is left for each statement.
        let sql = CString::new(sql).map_err(|error| {
            let at = error.nul_position();
            anyhow::anyhow!(
                "line {}: the dump holds a NUL character, which SQLite can't read in SQL",
                line_at(&error.into_vec(), at)
            )
        })?;
        let dir = tempfile::Builder::new()
            .prefix("organismctl-import-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let connection = Connection::open(private_file(dir.path(), "dump.sqlite")?)?;
        connection.execute_batch(
            "PRAGMA journal_mode = MEMORY;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -65536;
             PRAGMA foreign_keys = OFF;",
        )?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        let attached = connection.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0);
        execute_untrusted(&connection, &sql)?;
        drop(sql);
        connection.set_limit(Limit::SQLITE_LIMIT_ATTACHED, attached);

        check_integrity(&connection)?;
        let skips = |table: &str| {
            let mut left_out = left_out.iter();
            is_reserved(table) || left_out.any(|name| name.eq_ignore_ascii_case(table))
        };
        let (mut tables, sources) = source::read(&connection, &skips)?;
        check_foreign_keys(&connection, &tables)?;
        for (table, source) in tables.iter_mut().zip(&sources) {
            table.rows = check_rows(&connection, table, source)?;
        }
        let [views, triggers, indexes] =
            ["view", "trigger", "index"].map(|kind| objects(&connection, kind, &skips));
        let (views, triggers, indexes) = (views?, triggers?, indexes?);

        let work = private_file(dir.path(), "work.sqlite")?;
        let work = work.to_str().context("the temporary directory's path")?;
        connection.execute("ATTACH ?1 AS work", [work])?;
        connection
            .execute_batch("PRAGMA work.journal_mode = MEMORY; PRAGMA work.synchronous = OFF;")?;
        connection.set_prepared_statement_cache_capacity(tables.len() + 16);
        let steps = order::plan(&connection, &tables, &sources)?;
        let dump = Self {
            connection,
            tables,
            sources,
            steps,
            views,
            triggers,
            indexes,
            _dir: dir,
        };
        // Whatever refuses a temporary name does so before anything is sent.
        dump.stage("organism_import_check_")?;
        Ok(dump)
    }

    /// The tables, in the order that the dump creates them.
    pub fn tables(&self) -> &[Table] {
        &self.tables
    }

    /// The views, in the order that the dump creates them; so are the others.
    pub fn views(&self) -> &[Object] {
        &self.views
    }

    pub fn triggers(&self) -> &[Object] {
        &self.triggers
    }

    /// The indexes that have SQL of their own.
    pub fn indexes(&self) -> &[Object] {
        &self.indexes
    }

    /// Calls `each` with every row of a table, generated columns included.
    pub fn read(
        &self,
        table: &str,
        mut each: impl FnMut(&rusqlite::Row<'_>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let sql = format!("SELECT * FROM main.{}", quote(table));
        let mut statement = self.connection.prepare(&sql)?;
        let mut rows = statement.query(())?;
        while let Some(row) = rows.next()? {
            each(row)?;
        }
        Ok(())
    }

    /// The columns of a table, left out or not, as `<name> <declared type>`,
    /// with `!` after those of the primary key. None if it doesn't exist.
    pub fn layout(&self, table: &str) -> anyhow::Result<Vec<String>> {
        let layout = self
            .connection
            .prepare(
                "SELECT name || ' ' || type || iif(pk, '!', '')
                 FROM pragma_table_xinfo(?1, 'main') ORDER BY cid",
            )?
            .query_map([table], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(layout)
    }

    /// Names the dump's tables `<prefix><n>`.
    pub fn stage(&self, prefix: &str) -> anyhow::Result<Stage<'_>> {
        // SQLite renames the tables, in a database that holds only them.
        let model = Connection::open_in_memory()?;
        model.execute_batch("PRAGMA foreign_keys = OFF; BEGIN;")?;
        for table in &self.tables {
            model
                .execute_batch(&table.sql)
                .with_context(|| format!("create table {:?}", table.name))?;
        }
        let names: Vec<_> = (0..self.tables.len())
            .map(|number| format!("{prefix}{number}"))
            .collect();
        for (table, name) in self.tables.iter().zip(&names) {
            let (from, to) = (quote(&table.name), quote(name));
            model
                .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
                .with_context(|| format!("rename table {:?} to {name}", table.name))?;
        }

        let mut tables = Vec::with_capacity(names.len());
        for (table, name) in self.tables.iter().zip(&names) {
            let sql: String = model.query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                [name],
                |row| row.get(0),
            )?;
            check_length(&sql, "table", &table.name)?;
            tables.push(StagedTable {
                name: name.clone(),
                sql,
            });
        }

        let mut key_indexes = Vec::new();
        for (parent, columns) in source::keys_by_index(&self.sources) {
            let name = format!("{prefix}key{}", key_indexes.len());
            let sql = format!(
                "CREATE UNIQUE INDEX {} ON {} ({})",
                quote(&name),
                quote(&names[parent]),
                quoted_list(columns)
            );
            model.execute_batch(&sql)?;
            key_indexes.push(StagedIndex { name, sql });
        }
        // Fails for a foreign key whose parent columns are not unique.
        model
            .prepare("PRAGMA foreign_key_check")?
            .query(())?
            .next()?;

        let inserts = self.tables.iter().zip(&names).map(|(table, name)| {
            let columns = table.inserted().map(|column| column.name.as_str());
            format!(
                "INSERT INTO {} ({}) VALUES ",
                quote(name),
                quoted_list(columns)
            )
        });
        Ok(Stage {
            dump: self,
            inserts: inserts.collect(),
            tables,
            key_indexes,
        })
    }
}

impl Table {
    /// The columns that an INSERT gives values for.
    fn inserted(&self) -> impl Iterator<Item = &Column> {
        self.columns.iter().filter(|column| !column.generated)
    }
}

pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quoted_list<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<_> = names.into_iter().map(quote).collect();
    names.join(",")
}

/// Whether a name belongs to SQLite or workerd, which no import may write.
pub fn is_reserved(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("sqlite_") || name.starts_with("_cf_")
}

fn private_file(dir: &Path, name: &str) -> anyhow::Result<std::path::PathBuf> {
    let path = dir.join(name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    Ok(path)
}

fn line_at(text: &[u8], position: usize) -> usize {
    1 + text[..position]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
}

/// What the authorizer saw of the statement being prepared.
#[derive(Default)]
struct Watch {
    refused: Option<String>,
    in_transaction: bool,
}

/// Decides on one action of the dump. All of it runs in one transaction here,
/// so its own BEGIN and COMMIT do nothing.
fn authorize(context: AuthContext<'_>, watch: &mut Watch) -> Authorization {
    let refused = match context.action {
        AuthAction::Attach { .. } => "ATTACH".into(),
        AuthAction::Detach { .. } => "DETACH".into(),
        AuthAction::CreateVtable { module_name, .. }
        | AuthAction::DropVtable { module_name, .. } => {
            format!("a virtual table ({module_name})")
        }
        AuthAction::Function { function_name }
            if function_name.eq_ignore_ascii_case("load_extension") =>
        {
            "load_extension()".into()
        }
        AuthAction::Pragma { pragma_name, .. } => {
            let used = ["defer_foreign_keys", "foreign_keys"];
            if used
                .iter()
                .any(|name| name.eq_ignore_ascii_case(pragma_name))
            {
                return Authorization::Ignore;
            }
            format!("PRAGMA {pragma_name}")
        }
        AuthAction::Transaction {
            operation: TransactionOperation::Rollback,
        } => "ROLLBACK".into(),
        AuthAction::Transaction { operation } => {
            watch.in_transaction = operation == TransactionOperation::Begin;
            return Authorization::Ignore;
        }
        AuthAction::Savepoint { .. } => "SAVEPOINT".into(),
        AuthAction::CreateTempTable { .. }
        | AuthAction::CreateTempIndex { .. }
        | AuthAction::CreateTempTrigger { .. }
        | AuthAction::CreateTempView { .. } => "TEMP objects".into(),
        AuthAction::Unknown { code, .. } => format!("an unknown action ({code})"),
        _ => return Authorization::Allow,
    };
    watch.refused.get_or_insert(refused);
    Authorization::Deny
}

fn execute_untrusted(connection: &Connection, sql: &CStr) -> anyhow::Result<()> {
    // An export clears sqlite_sequence even when no table of it uses
    // AUTOINCREMENT any more; SQLite keeps the table from the first use on.
    connection.execute_batch(
        "CREATE TABLE made (id INTEGER PRIMARY KEY AUTOINCREMENT); DROP TABLE made; BEGIN;",
    )?;
    let watch = Arc::new(Mutex::new(Watch::default()));
    let watched = Arc::clone(&watch);
    connection.authorizer(Some(move |context: AuthContext<'_>| {
        authorize(context, &mut watched.lock().unwrap())
    }));
    let result = execute_each(connection, sql);
    connection.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);

    let watch = watch.lock().unwrap();
    if let Err((position, message)) = result {
        let line = line_at(sql.to_bytes(), position);
        match &watch.refused {
            Some(refused) => bail!("line {line}: the dump uses {refused}, which an import refuses"),
            None => bail!("line {line}: {message}"),
        }
    }
    ensure!(
        !watch.in_transaction,
        "the dump ends before the COMMIT of its transaction, so it is not complete"
    );
    connection.execute_batch("COMMIT")?;
    Ok(())
}

/// Runs each statement of `sql`, or says where one failed and why.
/// [`Connection::execute_batch`] gives SQLite the text by its length, and SQLite
/// then copies all that is left of it for every statement.
fn execute_each(connection: &Connection, sql: &CStr) -> Result<(), (usize, String)> {
    let text = sql.to_bytes();
    let mut position = 0;
    while position < text.len() {
        let mut statement = ptr::null_mut();
        let mut tail = ptr::null();
        // SAFETY: the handle is open for as long as `connection` is borrowed,
        // `sql` ends with a NUL, and `tail` points into it. The statement is
        // finalized here, and the message copied before SQLite is used again.
        let (message, next) = unsafe {
            let db = connection.handle();
            let start = sql.as_ptr().add(position);
            let mut code = ffi::sqlite3_prepare_v2(db, start, -1, &mut statement, &mut tail);
            // SQLite would take each parameter for NULL.
            let parameters = ffi::sqlite3_bind_parameter_count(statement) > 0;
            if code == ffi::SQLITE_OK && !statement.is_null() {
                while !parameters && ffi::sqlite3_step(statement) == ffi::SQLITE_ROW {}
                code = ffi::sqlite3_finalize(statement);
            }
            let message = if parameters {
                Some("a parameter stands in place of a value".into())
            } else {
                (code != ffi::SQLITE_OK).then(|| {
                    let message = CStr::from_ptr(ffi::sqlite3_errmsg(db));
                    message.to_string_lossy().into_owned()
                })
            };
            (message, tail.offset_from(sql.as_ptr()))
        };
        if let Some(message) = message {
            let blank = text[position..].iter();
            let blank = blank.take_while(|byte| byte.is_ascii_whitespace()).count();
            return Err((position + blank, message));
        }
        position = next as usize;
    }
    Ok(())
}

fn check_integrity(connection: &Connection) -> anyhow::Result<()> {
    let found: Vec<String> = connection
        .prepare("PRAGMA main.integrity_check(5)")?
        .query_map((), |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    ensure!(
        found == ["ok"],
        "the dump's data is not sound: {}",
        found.join("; ")
    );
    Ok(())
}

fn check_foreign_keys(connection: &Connection, tables: &[Table]) -> anyhow::Result<()> {
    let mut broken: HashMap<(String, String), u64> = HashMap::new();
    let mut statement = connection.prepare("PRAGMA main.foreign_key_check")?;
    let mut rows = statement.query(()).context("check foreign keys")?;
    while let Some(row) = rows.next().context("check foreign keys")? {
        *broken.entry((row.get(0)?, row.get(2)?)).or_default() += 1;
    }
    let mut broken: Vec<_> = broken
        .into_iter()
        .filter(|((child, _), _)| tables.iter().any(|table| table.name == *child))
        .map(|((child, parent), rows)| {
            format!("{rows} of table {child:?} reference rows that {parent:?} does not have")
        })
        .collect();
    broken.sort();
    ensure!(
        broken.is_empty(),
        "foreign keys are broken, in rows: {}",
        broken.join("; ")
    );
    Ok(())
}

/// Checks a table against D1's limits and counts its rows.
fn check_rows(connection: &Connection, table: &Table, source: &Source) -> anyhow::Result<u64> {
    let name = &table.name;
    let columns = table.columns.len();
    ensure!(
        columns <= MAX_COLUMNS,
        "table {name:?} has {columns} columns; D1 takes at most {MAX_COLUMNS}"
    );
    let names = quoted_list(table.columns.iter().map(|column| column.name.as_str()));
    ensure!(
        names.len() <= MAX_COLUMN_NAMES_BYTES,
        "table {name:?}: its column names are too long for a D1 statement"
    );
    // A value takes its own bytes and, at most, 9 more in SQLite's record.
    let sizes: Vec<_> = (source.stored.iter())
        .map(|column| format!("ifnull(octet_length({}), 0) + 9", quote(column)))
        .collect();
    let (rows, largest): (i64, i64) = connection.query_row(
        &format!(
            "SELECT count(*), ifnull(max({}), 0) FROM main.{}",
            sizes.join(" + "),
            quote(name)
        ),
        (),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    ensure!(
        largest <= MAX_ROW_BYTES,
        "table {name:?} has a row of {largest} bytes; D1 takes at most {MAX_ROW_BYTES}"
    );
    Ok(rows.try_into()?)
}

fn check_length(sql: &str, kind: &str, name: &str) -> anyhow::Result<()> {
    ensure!(
        sql.len() < MAX_STATEMENT_BYTES,
        "{kind} {name:?} takes {} bytes of SQL; D1 takes less than {MAX_STATEMENT_BYTES}",
        sql.len()
    );
    Ok(())
}

fn objects(
    connection: &Connection,
    kind: &str,
    skips: &impl Fn(&str) -> bool,
) -> anyhow::Result<Vec<Object>> {
    let objects: Vec<Object> = connection
        .prepare(
            "SELECT name, tbl_name, sql FROM main.sqlite_schema
             WHERE type = ?1 AND sql IS NOT NULL ORDER BY rowid",
        )?
        .query_map([kind], |row| {
            Ok(Object {
                name: row.get(0)?,
                table: row.get(1)?,
                sql: row.get(2)?,
            })
        })?
        .filter(|object| !matches!(object, Ok(object) if skips(&object.table)))
        .collect::<rusqlite::Result<_>>()?;
    for object in &objects {
        check_length(&object.sql, kind, &object.name)?;
    }
    Ok(objects)
}

fn autoincrement(connection: &Connection, table: &str) -> rusqlite::Result<Option<i64>> {
    connection
        .query_row(
            "SELECT max(CAST(seq AS INTEGER)) FROM main.sqlite_sequence WHERE name = ?1",
            [table],
            |row| row.get(0),
        )
        .optional()
        .map(Option::flatten)
}
