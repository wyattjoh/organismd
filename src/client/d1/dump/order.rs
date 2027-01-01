//! An order of rows in which every row's parents come before it.

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension as _, params};

use super::source::Source;
use super::{Table, quote};

/// The longest chain of rows that D1 deletes when its first one goes.
const MAX_CASCADE: u32 = 10;

/// Some of the rows, in the order that they are inserted.
pub(super) enum Step {
    /// All of a table's.
    Table(usize),
    /// Those that `work.placed` lists in these positions.
    Placed { first: i64, last: i64 },
}

/// Orders the tables by their foreign keys, and the rows of those that
/// reference themselves or each other.
pub(super) fn plan(
    connection: &Connection,
    tables: &[Table],
    sources: &[Source],
    problems: &mut Vec<String>,
) -> anyhow::Result<Vec<Step>> {
    connection.execute_batch(
        "BEGIN;
         CREATE TABLE work.placed (
             position INTEGER PRIMARY KEY, tbl INTEGER NOT NULL, id INTEGER NOT NULL);",
    )?;
    for (number, (table, source)) in tables.iter().zip(sources).enumerate() {
        source.number(connection, number, &table.name)?;
    }
    let steps = groups(sources)
        .into_iter()
        .map(|group| match group[..] {
            [table] if !references_any(&sources[table], &group) => Ok(Step::Table(table)),
            _ => place(connection, tables, sources, &group, problems),
        })
        .collect::<anyhow::Result<_>>()?;
    connection.execute_batch("COMMIT")?;
    Ok(steps)
}

fn references_any(source: &Source, group: &[usize]) -> bool {
    (source.foreign_keys.iter()).any(|key| group.contains(&key.parent))
}

/// Groups tables that reference each other, parents first: Tarjan's strongly
/// connected components.
fn groups(sources: &[Source]) -> Vec<Vec<usize>> {
    #[derive(Default)]
    struct Search {
        /// For each table met, when, and the earliest one that it reaches.
        met: HashMap<usize, (usize, usize)>,
        open: Vec<usize>,
        groups: Vec<Vec<usize>>,
    }

    fn visit(search: &mut Search, sources: &[Source], table: usize) -> usize {
        let order = search.met.len();
        search.met.insert(table, (order, order));
        search.open.push(table);
        let mut earliest = order;
        for key in &sources[table].foreign_keys {
            let reached = match search.met.get(&key.parent) {
                None => visit(search, sources, key.parent),
                Some((order, _)) if search.open.contains(&key.parent) => *order,
                Some(_) => continue,
            };
            earliest = earliest.min(reached);
        }
        search.met.insert(table, (order, earliest));
        if earliest == order {
            let start = search.open.iter().position(|open| *open == table);
            let mut group = search.open.split_off(start.unwrap_or_default());
            group.sort_unstable();
            search.groups.push(group);
        }
        earliest
    }

    let mut search = Search::default();
    for table in 0..sources.len() {
        if !search.met.contains_key(&table) {
            visit(&mut search, sources, table);
        }
    }
    search.groups
}

/// Places the rows of a group: first those that wait for no other row of it,
/// then, wave by wave, those whose last parent is in the wave before.
fn place(
    connection: &Connection,
    tables: &[Table],
    sources: &[Source],
    group: &[usize],
    problems: &mut Vec<String>,
) -> anyhow::Result<Step> {
    connection.execute_batch(
        "CREATE TABLE work.edge (
             parent_tbl INTEGER, parent INTEGER, child_tbl INTEGER, child INTEGER,
             PRIMARY KEY (parent_tbl, parent, child_tbl, child)) WITHOUT ROWID;
         CREATE TABLE work.waiting (
             tbl INTEGER, id INTEGER, parents INTEGER NOT NULL,
             PRIMARY KEY (tbl, id)) WITHOUT ROWID;",
    )?;
    for &child in group {
        for key in &sources[child].foreign_keys {
            let parent = key.parent;
            if !group.contains(&parent) {
                continue;
            }
            // As SQLite matches a foreign key: by the parent column's affinity
            // and collation, so the child's own affinity is taken off by the +.
            let matches: Vec<_> = (key.columns.iter())
                .map(|(from, to)| format!("p.{} = +c.{}", quote(to), quote(from)))
                .collect();
            let (child_id, parent_id) = (sources[child].id("c"), sources[parent].id("p"));
            connection.execute_batch(&format!(
                "INSERT OR IGNORE INTO work.edge
                 SELECT {parent}, {parent_id}, {child}, {child_id} FROM {} {}
                 WHERE NOT ({parent} = {child} AND {parent_id} = {child_id})",
                sources[child].from(child, &tables[child].name, "c"),
                sources[parent].join(parent, &tables[parent].name, "p", &matches.join(" AND ")),
            ))?;
        }
    }
    connection.execute_batch(
        "INSERT INTO work.waiting SELECT child_tbl, child, 1 FROM work.edge WHERE true
         ON CONFLICT DO UPDATE SET parents = parents + 1",
    )?;

    let last = || -> rusqlite::Result<i64> {
        let sql = "SELECT ifnull(max(position), 0) FROM work.placed";
        connection
            .prepare_cached(sql)?
            .query_row((), |row| row.get(0))
    };
    let first = last()? + 1;
    for &table in group {
        let source = &sources[table];
        let id = source.id("t");
        connection.execute_batch(&format!(
            "INSERT INTO work.placed (tbl, id) SELECT {table}, {id} FROM {}
             WHERE NOT EXISTS (SELECT 1 FROM work.waiting AS w WHERE w.tbl = {table} AND w.id = {id})",
            source.from(table, &tables[table].name, "t"),
        ))?;
    }
    let mut wave = (first, last()?);
    let mut length = 0;
    while wave.0 <= wave.1 {
        length += 1;
        connection
            .prepare_cached(
                "INSERT INTO work.waiting
                 SELECT e.child_tbl, e.child, 0 FROM work.placed AS p
                 CROSS JOIN work.edge AS e ON e.parent_tbl = p.tbl AND e.parent = p.id
                 WHERE p.position BETWEEN ?1 AND ?2
                 ON CONFLICT DO UPDATE SET parents = parents - 1",
            )?
            .execute(params![wave.0, wave.1])?;
        connection
            .prepare_cached(
                "INSERT INTO work.placed (tbl, id)
                 SELECT DISTINCT e.child_tbl, e.child FROM work.placed AS p
                 CROSS JOIN work.edge AS e ON e.parent_tbl = p.tbl AND e.parent = p.id
                 CROSS JOIN work.waiting AS w ON w.tbl = e.child_tbl AND w.id = e.child
                 WHERE p.position BETWEEN ?1 AND ?2 AND w.parents = 0
                 ORDER BY e.child_tbl, e.child",
            )?
            .execute(params![wave.0, wave.1])?;
        wave = (wave.1 + 1, last()?);
    }
    if let Some(stuck) = connection
        .query_row(
            "SELECT tbl, id FROM work.waiting WHERE parents > 0 LIMIT 1",
            (),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    {
        problems.push(format!(
            "rows of {} reference each other in a loop, so none of them can go first",
            loop_tables(connection, tables, stuck)?
        ));
    } else if length > MAX_CASCADE && stays_linked(connection, tables, sources, group)? {
        problems.push(format!(
            "rows of {} reference each other in a chain of {length} rows, and by ON DELETE CASCADE columns that an import can't clear; D1 deletes no chain of more than {MAX_CASCADE}, so a later import might not be able to remove them",
            named(group.iter().map(|table| &tables[*table].name))
        ));
    }
    connection.execute_batch("DROP TABLE work.edge; DROP TABLE work.waiting;")?;
    Ok(Step::Placed {
        first,
        last: wave.1,
    })
}

/// Whether the tables of a group cascade in a loop even once the import has cut
/// what it can, as `drop_tables` in `import.rs` does: a column set to NULL, or,
/// where a row may be its own parent, to the row's own key.
fn stays_linked(
    connection: &Connection,
    tables: &[Table],
    sources: &[Source],
    group: &[usize],
) -> rusqlite::Result<bool> {
    // A change of a column that is referenced itself would cascade too.
    let is_key = |table: usize, column: &str| {
        let mut keys = sources.iter().flat_map(|source| &source.foreign_keys);
        keys.any(|key| {
            let mut columns = key.columns.iter();
            key.parent == table && columns.any(|(_, to)| to.eq_ignore_ascii_case(column))
        })
    };
    // Rows that take their own key one by one may clash in a unique index.
    let mut clears = connection.prepare(
        "SELECT 1 FROM pragma_table_info(?1, 'main') AS c
         WHERE c.name = ?2 COLLATE NOCASE AND NOT c.pk AND (NOT c.\"notnull\" OR ?3 AND NOT EXISTS (
             SELECT 1 FROM pragma_index_list(?1, 'main') AS l, pragma_index_info(l.name, 'main') AS i
             WHERE l.\"unique\" AND i.name = c.name))",
    )?;
    let mut links = Vec::new();
    for &child in group {
        for key in &sources[child].foreign_keys {
            if !key.cascades || !group.contains(&key.parent) {
                continue;
            }
            let own = key.parent == child && key.columns.len() == 1;
            let mut cut = false;
            for (from, _) in &key.columns {
                let name = &tables[child].name;
                cut |= !is_key(child, from) && clears.exists(params![name, from, own])?;
            }
            if !cut {
                links.push((child, key.parent));
            }
        }
    }
    // What is left once no link leads to a table without one is a loop.
    loop {
        let children: HashSet<_> = links.iter().map(|(child, _)| *child).collect();
        let before = links.len();
        links.retain(|(_, parent)| children.contains(parent));
        if links.len() == before {
            return Ok(before > 0);
        }
    }
}

fn named<'a>(names: impl IntoIterator<Item = &'a String>) -> String {
    let names: BTreeSet<_> = names.into_iter().collect();
    let names: Vec<_> = names.into_iter().map(|name| format!("{name:?}")).collect();
    let s = if names.len() == 1 { "" } else { "s" };
    format!("table{s} {}", names.join(" and "))
}

/// Names the tables of a loop of rows, found from one that could not be
/// placed. Each such row has a parent that could not be either.
fn loop_tables(
    connection: &Connection,
    tables: &[Table],
    stuck: (usize, i64),
) -> anyhow::Result<String> {
    connection.execute_batch("CREATE INDEX work.edge_child ON edge (child_tbl, child)")?;
    let mut parent = connection.prepare(
        "SELECT e.parent_tbl, e.parent FROM work.edge AS e
         CROSS JOIN work.waiting AS w ON w.tbl = e.parent_tbl AND w.id = e.parent
         WHERE e.child_tbl = ?1 AND e.child = ?2 AND w.parents > 0 LIMIT 1",
    )?;
    let mut met = HashSet::new();
    let mut path = Vec::new();
    let mut row = stuck;
    while met.insert(row) {
        path.push(row);
        row = parent.query_row(params![row.0, row.1], |row| Ok((row.get(0)?, row.get(1)?)))?;
    }
    let start = (path.iter().position(|met| *met == row)).unwrap_or_default();
    Ok(named(path[start..].iter().map(|row| &tables[row.0].name)))
}
