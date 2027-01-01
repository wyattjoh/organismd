//! Rows as SQL that restores every value and its storage class exactly.

use std::cmp::Reverse;
use std::fmt::Write as _;

use anyhow::Context;
use rusqlite::OptionalExtension as _;
use rusqlite::types::ValueRef;
use serde::Serialize;

use super::order::Step;
use super::{MAX_HEX_BLOB_BYTES, MAX_PARAMETERS, MAX_STATEMENT_BYTES, Stage, quote};

/// One row, ready to be sent as often as needed.
#[derive(Clone, Debug)]
pub struct Row {
    /// The table's position in [`super::Dump::tables`].
    pub table: usize,
    /// `(value,…)`, with a `?` for each of `params`.
    values: String,
    params: Vec<Param>,
}

/// A value too large to be written in a statement, as JSON that D1 binds. The
/// bytes of a blob, or of a text that is not plain UTF-8, go as their hex, which
/// the SQL around the parameter turns back, unless that is over D1's limit.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Param {
    Text(String),
    Blob(Vec<u8>),
}

/// One statement as D1's query route takes it. Of rows, an INSERT of one or
/// more of a table's, within D1's limits.
#[derive(Debug, Serialize)]
pub struct Statement<'a> {
    pub sql: String,
    pub params: Vec<&'a Param>,
}

/// Pulls a stage's rows one at a time, parents first.
pub struct Rows<'a> {
    stage: &'a Stage<'a>,
    step: usize,
    /// The next row id or position to look for within the step.
    next: Option<i64>,
}

impl Row {
    /// About how many bytes the row takes in a request.
    pub fn size(&self) -> usize {
        let params = self.params.iter().map(|param| match param {
            Param::Text(text) => text.len(),
            // An array of numbers: three digits and a comma each, at most.
            Param::Blob(blob) => 4 * blob.len(),
        });
        self.values.len() + params.sum::<usize>()
    }
}

impl Stage<'_> {
    /// All rows of the dump, in an order where each row's parents come first.
    pub fn rows(&self) -> Rows<'_> {
        Rows {
            stage: self,
            step: 0,
            next: Some(i64::MIN),
        }
    }

    /// Writes rows, in their order, as the fewest statements that D1 takes.
    pub fn statements<'a>(&self, rows: &'a [Row]) -> Vec<Statement<'a>> {
        let mut statements: Vec<Statement<'a>> = Vec::new();
        let mut table = None;
        for row in rows {
            match statements.last_mut() {
                Some(last)
                    if table == Some(row.table)
                        && last.sql.len() + 1 + row.values.len() < MAX_STATEMENT_BYTES
                        && last.params.len() + row.params.len() <= MAX_PARAMETERS =>
                {
                    last.sql.push(',');
                    last.sql.push_str(&row.values);
                    last.params.extend(&row.params);
                }
                _ => statements.push(Statement {
                    sql: format!("{}{}", self.inserts[row.table], row.values),
                    params: row.params.iter().collect(),
                }),
            }
            table = Some(row.table);
        }
        statements
    }

    /// Reads a table's first row whose id is at least `id`.
    fn row(&self, table: usize, id: i64) -> anyhow::Result<Option<(i64, Row)>> {
        let (source, name) = (&self.dump.sources[table], &self.dump.tables[table].name);
        let columns: Vec<_> = (self.dump.tables[table].inserted())
            .map(|column| format!("t.{}", quote(&column.name)))
            .collect();
        let row_id = source.id("t");
        let sql = format!(
            "SELECT {row_id}, {} FROM {} WHERE {row_id} >= ?1 ORDER BY {row_id} LIMIT 1",
            columns.join(", "),
            source.from(table, name, "t"),
        );
        let room = MAX_STATEMENT_BYTES - 1 - self.inserts[table].len();
        let mut statement = self.dump.connection.prepare_cached(&sql)?;
        let row = statement.query_row([id], |row| {
            let values = (1..=columns.len()).map(|column| row.get_ref(column));
            let values = values.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((row.get(0)?, encode(table, &values, room)))
        });
        row.optional()
            .with_context(|| format!("read a row of table {name:?}"))
    }

    fn placed(&self, position: i64) -> rusqlite::Result<(usize, i64)> {
        self.dump
            .connection
            .prepare_cached("SELECT tbl, id FROM work.placed WHERE position = ?1")?
            .query_row([position], |row| Ok((row.get(0)?, row.get(1)?)))
    }
}

impl Rows<'_> {
    fn pull(&mut self) -> anyhow::Result<Option<Row>> {
        while let Some(step) = self.stage.dump.steps.get(self.step) {
            let found = match (step, self.next) {
                (Step::Table(table), Some(id)) => self.stage.row(*table, id)?,
                (Step::Placed { first, last }, Some(position)) if position <= *last => {
                    let position = position.max(*first);
                    if position > *last {
                        None
                    } else {
                        let (table, id) = self.stage.placed(position)?;
                        let row = self.stage.row(table, id)?;
                        let (_, row) = row.context("a placed row is missing")?;
                        Some((position, row))
                    }
                }
                _ => None,
            };
            if let Some((at, row)) = found {
                self.next = at.checked_add(1);
                return Ok(Some(row));
            }
            self.step += 1;
            self.next = Some(i64::MIN);
        }
        Ok(None)
    }
}

impl Iterator for Rows<'_> {
    type Item = anyhow::Result<Row>;

    fn next(&mut self) -> Option<Self::Item> {
        self.pull().transpose()
    }
}

/// A text that reads the same between quotes in SQL.
fn plain(text: &[u8]) -> Option<&str> {
    std::str::from_utf8(text)
        .ok()
        .filter(|text| !text.contains('\0'))
}

/// How many bytes [`literal`] writes for a text or a blob.
fn literal_len(value: ValueRef<'_>) -> Option<usize> {
    match value {
        ValueRef::Text(text) => Some(match plain(text) {
            Some(plain) => plain.len() + plain.matches('\'').count() + 2,
            None => 2 * text.len() + "CAST(x'' AS TEXT)".len(),
        }),
        ValueRef::Blob(blob) => Some(2 * blob.len() + 3),
        _ => None,
    }
}

/// Writes a row within `room` bytes, binding its largest values if need be.
fn encode(table: usize, values: &[ValueRef<'_>], room: usize) -> Row {
    const PLACEHOLDER: &str = "CAST(unhex(?) AS TEXT)";
    // The parentheses, and each value with its comma.
    let mut total = 2;
    let mut large = Vec::new();
    for (column, value) in values.iter().enumerate() {
        let len = literal_len(*value).unwrap_or_else(|| {
            let mut sql = String::new();
            literal(&mut sql, *value);
            sql.len()
        });
        total += len + 1;
        if len > PLACEHOLDER.len() && literal_len(*value).is_some() {
            large.push((Reverse(len), column));
        }
    }
    large.sort_unstable();
    let mut bound = vec![false; values.len()];
    for (Reverse(len), column) in large {
        if total <= room {
            break;
        }
        bound[column] = true;
        total -= len - PLACEHOLDER.len();
    }

    let mut row = Row {
        table,
        values: String::with_capacity(total),
        params: Vec::new(),
    };
    for (column, value) in values.iter().enumerate() {
        row.values.push(if column == 0 { '(' } else { ',' });
        match *value {
            ValueRef::Text(text) if bound[column] => match plain(text) {
                Some(text) => {
                    row.values.push('?');
                    row.params.push(Param::Text(text.to_owned()));
                }
                None => {
                    row.values.push_str("CAST(");
                    bind_bytes(&mut row, text);
                    row.values.push_str(" AS TEXT)");
                }
            },
            ValueRef::Blob(blob) if bound[column] => bind_bytes(&mut row, blob),
            value => literal(&mut row.values, value),
        }
    }
    row.values.push(')');
    row
}

fn bind_bytes(row: &mut Row, bytes: &[u8]) {
    if bytes.len() > MAX_HEX_BLOB_BYTES {
        row.values.push('?');
        row.params.push(Param::Blob(bytes.to_owned()));
        return;
    }
    let mut hex = String::with_capacity(2 * bytes.len());
    push_hex(&mut hex, bytes);
    row.values.push_str("unhex(?)");
    row.params.push(Param::Text(hex));
}

fn literal(sql: &mut String, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => sql.push_str("NULL"),
        ValueRef::Integer(integer) => sql.push_str(&integer.to_string()),
        ValueRef::Real(real) => real_literal(sql, real),
        ValueRef::Text(text) => match plain(text) {
            Some(plain) => {
                sql.push('\'');
                sql.push_str(&plain.replace('\'', "''"));
                sql.push('\'');
            }
            None => {
                sql.push_str("CAST(");
                blob_literal(sql, text);
                sql.push_str(" AS TEXT)");
            }
        },
        ValueRef::Blob(blob) => blob_literal(sql, blob),
    }
}

fn blob_literal(sql: &mut String, blob: &[u8]) {
    sql.push_str("x'");
    push_hex(sql, blob);
    sql.push('\'');
}

fn push_hex(text: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        text.push(HEX[usize::from(byte >> 4)].into());
        text.push(HEX[usize::from(byte & 15)].into());
    }
}

/// SQLite doesn't round every decimal to the nearest real, and not the same in
/// every release. One of 15 digits or fewer near 1 is safe; any other real is
/// written as its integer significand times or over powers of two, all exact.
pub(super) fn real_literal(sql: &mut String, real: f64) {
    const STEP: i32 = 62;
    if real.is_infinite() {
        sql.push_str(if real > 0.0 { "9e999" } else { "-9e999" });
        return;
    }
    let decimal = format!("{real:?}");
    let digits = decimal.bytes().filter(u8::is_ascii_digit).count();
    if digits <= 15 && !decimal.contains('e') {
        sql.push_str(&decimal);
        return;
    }
    let bits = real.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let (mut significand, mut power) = match exponent {
        0 => (fraction, -1074),
        _ => (fraction | (1 << 52), exponent - 1075),
    };
    let zeros = significand.trailing_zeros() as i32;
    significand >>= zeros;
    power += zeros;
    let sign = if real.is_sign_negative() { "-" } else { "" };
    let _ = write!(sql, "{sign}{significand}.0");
    while power != 0 {
        let step = power.clamp(-STEP, STEP);
        let operator = if step < 0 { '/' } else { '*' };
        let _ = write!(sql, "{operator}{}", 1_i64 << step.abs());
        power -= step;
    }
}
