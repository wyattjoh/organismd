//! The migrations that a dump and the App's database have applied, and how the
//! import puts the one's in the other's place.

use std::collections::HashSet;

use anyhow::Context;

use super::super::dump::{Dump, Param, Statement, quote};
use super::{MIGRATED, sql, text};
use crate::artifact::d1::{create_table, recorded_name};

const ALCHEMY_TABLE: &str = "__alchemy_migrations";
const WRANGLER_TABLE: &str = "d1_migrations";
/// The tables that hold a history, whatever their names: Alchemy's,
const ALCHEMY: [&str; 5] = [
    "id INTEGER!",
    "hash TEXT",
    "created_at NUMERIC",
    "name TEXT",
    "applied_at TEXT",
];
/// and those of Wrangler and organismd, which declare the last column's type
/// differently.
const WRANGLER: [[&str; 3]; 2] = [
    ["id INTEGER!", "name TEXT", "applied_at TIMESTAMP"],
    ["id INTEGER!", "name TEXT", "applied_at DATETIME"],
];

/// Whether a table other than the App's own holds migrations, by its name.
pub(super) fn is_migrations(table: &str) -> bool {
    let mut tables = [ALCHEMY_TABLE, WRANGLER_TABLE].into_iter();
    tables.any(|name| name.eq_ignore_ascii_case(table))
}

fn is_history(layout: &[String]) -> bool {
    let is = |known: &[&str]| {
        let mut pairs = layout.iter().zip(known);
        layout.len() == known.len() && pairs.all(|(a, b)| a.eq_ignore_ascii_case(b))
    };
    is(&ALCHEMY) || WRANGLER.iter().any(|known| is(known))
}

/// What the dump says of its migrations.
pub(super) struct Recorded {
    /// The files' own names, in the order of the history that counts; empty if
    /// the dump has none.
    pub names: Vec<String>,
    /// Whether the dump has the App's tracking table in no known form.
    pub unrecognized: bool,
}

/// Reads the dump's history from the first table that holds one.
pub(super) fn recorded(dump: &Dump, tracking_table: &str) -> anyhow::Result<Recorded> {
    let own = dump.layout(tracking_table)?;
    let mut recorded = Recorded {
        names: Vec::new(),
        unrecognized: !own.is_empty() && !is_history(&own),
    };
    for table in [ALCHEMY_TABLE, tracking_table, WRANGLER_TABLE] {
        if !is_history(&dump.layout(table)?) {
            continue;
        }
        let mut seen = HashSet::new();
        // In the order of the ids, which are the rows' own.
        dump.read(table, |row| {
            let name: Option<String> = row.get("name")?;
            let name = name.as_deref().map(recorded_name).map(str::to_owned);
            recorded
                .names
                .extend(name.filter(|name| !name.is_empty() && seen.insert(name.clone())));
            Ok(())
        })
        .with_context(|| format!("read the migration history in the dump's table {table:?}"))?;
        if !recorded.names.is_empty() {
            break;
        }
    }
    Ok(recorded)
}

/// The App's migration history, as it was when the import began.
pub(super) struct Tracking {
    pub table: String,
    /// What [`list`] answered, or nothing if there is no such table.
    listed: Option<Param>,
    pub names: Vec<String>,
    /// The tables that Workers declare and the database doesn't have. A deploy
    /// makes the one whose Worker carries migrations.
    missing: Vec<String>,
}

/// Lists a tracking table's names as one JSON array.
pub(super) fn list(table: &str) -> String {
    format!(
        "SELECT json_group_array(name ORDER BY id) AS names FROM {}",
        quote(table)
    )
}

/// Finds those of `tables` that the database has.
pub(super) fn existing(tables: &[String]) -> String {
    let names: Vec<_> = tables.iter().map(|table| text(table)).collect();
    format!(
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name COLLATE NOCASE IN ({})",
        names.join(", ")
    )
}

impl Tracking {
    pub fn missing(table: String) -> Self {
        Self {
            missing: vec![table.clone()],
            table,
            listed: None,
            names: Vec::new(),
        }
    }

    pub fn listed(table: String, listed: String, missing: Vec<String>) -> serde_json::Result<Self> {
        let names: Vec<Option<String>> = serde_json::from_str(&listed)?;
        Ok(Self {
            table,
            listed: Some(Param::Text(listed)),
            names: names.into_iter().flatten().collect(),
            missing,
        })
    }

    /// The tables that Workers declare beside the App's own.
    pub fn elsewhere(&self) -> impl Iterator<Item = &String> {
        let own = |name: &&String| name.eq_ignore_ascii_case(&self.table);
        self.missing.iter().filter(move |name| !own(name))
    }

    /// Fail their whole transaction if the history has changed.
    pub fn unchanged(&self) -> Vec<Statement<'_>> {
        let fail = format!("SELECT json_extract('{{}}', {}) WHERE", text(MIGRATED));
        let listed = self.listed.iter().map(|listed| Statement {
            sql: format!("{fail} ({}) IS NOT ?", list(&self.table)),
            params: vec![listed],
        });
        let made = sql(format!("{fail} EXISTS ({})", existing(&self.missing)));
        listed.chain([made]).collect()
    }

    /// Makes the table hold the names of this JSON array, and no others.
    pub fn replace<'a>(&self, names: &'a Param) -> [Statement<'a>; 3] {
        let table = quote(&self.table);
        [
            sql(create_table(&self.table)),
            sql(format!("DELETE FROM {table}")),
            Statement {
                sql: format!(
                    "INSERT INTO {table} (name) SELECT value FROM json_each(?) ORDER BY key"
                ),
                params: vec![names],
            },
        ]
    }
}

/// Those of `names` that `others` lacks.
pub(super) fn lacking(others: &[String], names: &[String]) -> Vec<String> {
    let others: HashSet<_> = others.iter().collect();
    let names = names.iter().filter(|name| !others.contains(name));
    names.cloned().collect()
}
