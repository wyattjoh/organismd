//! How to read a table's rows one by one, and which rows they reference.

use std::collections::BTreeSet;

use anyhow::Context;
use rusqlite::{Connection, params};

use super::{Column, Table, autoincrement, quote};

/// A table as its rows are read: each has an integer id, its rowid or, in a
/// table WITHOUT ROWID, one that `work.ids<n>` gives to its primary key.
pub(super) struct Source {
    /// The id, as an expression over [`Source::from`].
    id: Id,
    /// The columns that a row's record holds.
    pub(super) stored: Vec<String>,
    pub(super) foreign_keys: Vec<ForeignKey>,
}

enum Id {
    Rowid(&'static str),
    /// The primary key's columns, each with its collation.
    Key(Vec<(String, String)>),
}

pub(super) struct ForeignKey {
    pub(super) parent: usize,
    /// The child's column and the parent's.
    pub(super) columns: Vec<(String, String)>,
    /// Whether a row goes with its parent.
    pub(super) cascades: bool,
    /// Whether a CREATE INDEX makes the parent's columns unique. A constraint
    /// may do so too, or seem to and compare by another collation.
    has_index: bool,
}

/// Reads the schema of every table that an import takes, which is each one that
/// `skips` doesn't name.
pub(super) fn read(
    connection: &Connection,
    skips: &impl Fn(&str) -> bool,
    problems: &mut Vec<String>,
) -> anyhow::Result<(Vec<Table>, Vec<Source>)> {
    let found: Vec<(String, String)> = connection
        .prepare("SELECT name, sql FROM main.sqlite_schema WHERE type = 'table' ORDER BY rowid")?
        .query_map((), |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut tables = Vec::new();
    let mut sources = Vec::new();
    for (name, sql) in found {
        if skips(&name) {
            continue;
        }
        let (columns, stored) = columns(connection, &name)?;
        sources.push(Source {
            id: id(connection, &name, &columns)?,
            stored,
            foreign_keys: Vec::new(),
        });
        tables.push(Table {
            rows: 0,
            columns,
            autoincrement: autoincrement(connection, &name)?,
            name,
            sql,
        });
    }
    for (table, source) in tables.iter().zip(&mut sources) {
        source.foreign_keys = foreign_keys(connection, table, &tables, skips, problems)?;
    }
    Ok((tables, sources))
}

fn columns(connection: &Connection, table: &str) -> anyhow::Result<(Vec<Column>, Vec<String>)> {
    const VIRTUAL: i64 = 2;
    let found: Vec<(String, i64)> = connection
        .prepare("SELECT name, hidden FROM pragma_table_xinfo(?1, 'main')")?
        .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let stored = found.iter().filter(|(_, hidden)| *hidden != VIRTUAL);
    let stored = stored.map(|(name, _)| name.clone()).collect();
    let columns = found.into_iter().map(|(name, hidden)| Column {
        name,
        generated: hidden != 0,
    });
    Ok((columns.collect(), stored))
}

fn id(connection: &Connection, table: &str, columns: &[Column]) -> anyhow::Result<Id> {
    let without_rowid: bool = connection.query_row(
        "SELECT wr FROM pragma_table_list(?1) WHERE schema = 'main'",
        [table],
        |row| row.get(0),
    )?;
    if without_rowid {
        let key = connection
            .prepare(
                "SELECT i.name, i.coll
                 FROM pragma_index_list(?1, 'main') AS l, pragma_index_xinfo(l.name, 'main') AS i
                 WHERE l.origin = 'pk' AND i.key ORDER BY i.seqno",
            )?
            .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        return Ok(Id::Key(key));
    }
    let is_column = |name: &&str| {
        let mut columns = columns.iter();
        columns.any(|column| column.name.eq_ignore_ascii_case(name))
    };
    let free = ["rowid", "_rowid_", "oid"]
        .into_iter()
        .find(|name| !is_column(name));
    let free = free.with_context(|| {
        format!("table {table:?} has columns named rowid, _rowid_ and oid, which hide its row ids")
    })?;
    Ok(Id::Rowid(free))
}

fn primary_key(connection: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare("SELECT name FROM pragma_table_xinfo(?1, 'main') WHERE pk ORDER BY pk")?
        .query_map([table], |row| row.get(0))?
        .collect()
}

fn lowercase<'a>(names: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    let names = names.into_iter();
    names.map(|name| name.to_ascii_lowercase()).collect()
}

/// Whether a CREATE UNIQUE INDEX covers just these columns.
fn has_unique_index(
    connection: &Connection,
    table: &str,
    columns: &BTreeSet<String>,
) -> rusqlite::Result<bool> {
    let indexes: Vec<String> = connection
        .prepare(
            "SELECT name FROM pragma_index_list(?1, 'main')
             WHERE origin = 'c' AND \"unique\" AND NOT partial",
        )?
        .query_map([table], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for index in indexes {
        // An expression has no name, and serves no foreign key.
        let names: Vec<Option<String>> = connection
            .prepare("SELECT name FROM pragma_index_info(?1, 'main')")?
            .query_map([index], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if names.iter().all(Option::is_some) && lowercase(names.iter().flatten()) == *columns {
            return Ok(true);
        }
    }
    Ok(false)
}

fn foreign_keys(
    connection: &Connection,
    table: &Table,
    tables: &[Table],
    skips: &impl Fn(&str) -> bool,
    problems: &mut Vec<String>,
) -> anyhow::Result<Vec<ForeignKey>> {
    let found: Vec<(i64, String, String, Option<String>, bool)> = connection
        .prepare(
            "SELECT id, \"table\", \"from\", \"to\", on_delete = 'CASCADE'
             FROM pragma_foreign_key_list(?1, 'main') ORDER BY id, seq",
        )?
        .query_map(params![table.name], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut keys = Vec::new();
    // Several keys may reference the same parent.
    let mut note = |problem: String| {
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    };
    for columns in found.chunk_by(|a, b| a.0 == b.0) {
        let parent = &columns[0].1;
        if skips(parent) {
            note(format!(
                "table {:?} references {parent:?}, which an import leaves out",
                table.name
            ));
            continue;
        }
        let position = (tables.iter()).position(|table| table.name.eq_ignore_ascii_case(parent));
        let Some(position) = position else {
            // D1 takes no row of such a table, not even one without a key.
            let rows = format!("SELECT 1 FROM main.{}", quote(&table.name));
            if connection.prepare(&rows)?.exists(())? {
                note(format!(
                    "table {:?} has rows and references {parent:?}, which the dump does not hold",
                    table.name
                ));
            }
            continue;
        };
        let to = match columns[0].3 {
            Some(_) => columns
                .iter()
                .filter_map(|column| column.3.clone())
                .collect(),
            None => primary_key(connection, parent)?,
        };
        keys.push(ForeignKey {
            parent: position,
            cascades: columns[0].4,
            has_index: has_unique_index(connection, parent, &lowercase(&to))?,
            columns: columns
                .iter()
                .map(|column| column.2.clone())
                .zip(to)
                .collect(),
        });
    }
    Ok(keys)
}

/// The parent keys that a CREATE INDEX makes unique, each once.
pub(super) fn keys_by_index(sources: &[Source]) -> Vec<(usize, Vec<&str>)> {
    let mut seen = BTreeSet::new();
    (sources.iter().flat_map(|source| &source.foreign_keys))
        .filter(|key| key.has_index)
        .filter(|key| seen.insert((key.parent, lowercase(key.columns.iter().map(|(_, to)| to)))))
        .map(|key| {
            (
                key.parent,
                key.columns.iter().map(|(_, to)| to.as_str()).collect(),
            )
        })
        .collect()
}

impl Source {
    /// Numbers the rows of a table WITHOUT ROWID.
    pub(super) fn number(
        &self,
        connection: &Connection,
        table: usize,
        name: &str,
    ) -> rusqlite::Result<()> {
        let Id::Key(key) = &self.id else {
            return Ok(());
        };
        let own: Vec<_> = (0..key.len()).map(|column| format!("k{column}")).collect();
        let own = own.join(", ");
        let names = super::quoted_list(key.iter().map(|(name, _)| name.as_str()));
        connection.execute_batch(&format!(
            "CREATE TABLE work.ids{table} (id INTEGER PRIMARY KEY, {own}, UNIQUE ({own}));
             INSERT INTO work.ids{table} ({own}) SELECT {names} FROM main.{};",
            quote(name)
        ))
    }

    /// The id of a row under `alias`.
    pub(super) fn id(&self, alias: &str) -> String {
        match &self.id {
            Id::Rowid(name) => format!("{alias}.{name}"),
            Id::Key(_) => format!("{alias}_ids.id"),
        }
    }

    /// The table under `alias`, to be searched by [`Source::id`].
    pub(super) fn from(&self, table: usize, name: &str, alias: &str) -> String {
        let name = quote(name);
        match &self.id {
            Id::Rowid(_) => format!("main.{name} AS {alias}"),
            Id::Key(key) => {
                let same: Vec<_> = (key.iter().enumerate())
                    .map(|(number, (column, collation))| {
                        let (column, collation) = (quote(column), quote(collation));
                        format!("{alias}.{column} COLLATE {collation} = {alias}_ids.k{number}")
                    })
                    .collect();
                format!(
                    "work.ids{table} AS {alias}_ids CROSS JOIN main.{name} AS {alias} ON {}",
                    same.join(" AND ")
                )
            }
        }
    }

    /// Joins the table under `alias`, to be searched by the condition `on`.
    pub(super) fn join(&self, table: usize, name: &str, alias: &str, on: &str) -> String {
        let join = format!("CROSS JOIN main.{} AS {alias} ON {on}", quote(name));
        match &self.id {
            Id::Rowid(_) => join,
            Id::Key(key) => {
                let same: Vec<_> = (key.iter().enumerate())
                    .map(|(number, (column, _))| {
                        format!("{alias}_ids.k{number} = +{alias}.{}", quote(column))
                    })
                    .collect();
                format!(
                    "{join} CROSS JOIN work.ids{table} AS {alias}_ids ON {}",
                    same.join(" AND ")
                )
            }
        }
    }
}
