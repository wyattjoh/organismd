//! Checks a whole file of untrusted origin, and reads its objects again to write them.
//!
//! [`check`] holds one line at a time and keeps little of each object, so no file fills memory. It
//! refuses what an export never writes, as far as that shows without SQLite: whether the SQL and the
//! values are accepted is the copier's to find out. Rows that are out of their table's order aren't
//! seen here either, since nothing in the file says what that order is.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fmt;
use std::io::{self, BufRead, Read as _};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::de::{DeserializeOwned, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, de};
use serde_json::value::RawValue;

use super::ids::{Id, Ids};
use super::{End, FORMAT, HEADS, Header, Kind, ObjectEnd, Tally};
use crate::metrics::is_unprintable;
use crate::token::sha256_hex;

/// The key under which the copier marks an object that it is still writing.
pub const RESERVED_KEY: &str = "__organismd_import";

/// The most bytes of a line, newline included. That is room for an export's largest page of values,
/// 16 MiB of text with six bytes for each character. The exporter must keep keys within it too.
pub(super) const MAX_LINE: usize = 128 << 20;
const MAX_HEADER: usize = 64 * 1024;
/// The most rows or entries of a page.
pub(super) const MAX_PAGE: usize = 10_000;
pub(super) const MAX_OBJECTS: u64 = 1_000_000;
/// SQLite's limits as workerd sets them: the columns of a table, here with its rowid, and the bytes
/// of a statement.
const MAX_COLUMNS: usize = 101;
const MAX_SQL: usize = 100_000;
/// The most entries of a schema, and counters. No limit of SQLite's, which reads all of a schema to
/// open a database; but each takes memory. The rehearsal refuses fewer already: workerd ends the
/// transaction of some 40,000 tables for its time.
const MAX_SCHEMA: usize = 100_000;
/// Far more settings than FTS5 has.
const MAX_SETTINGS: usize = 100;
/// The last time a JavaScript `Date` can hold.
const MAX_ALARM: i64 = 8_640_000_000_000_000;
/// The most bytes of rows in an object whose indexes may all be created after them. An index over an
/// expression can hold far more than its rows' text and so take more memory than [`Checked`] says.
/// That is accepted: it only ends the copier, in the App's own cgroup, and whoever may import may
/// run any code there anyway.
const LATE: u64 = 16 << 20;

/// The most characters that a refusal shows of a name, and has in all.
pub(super) const MAX_NAME: usize = 200;
pub(super) const MAX_REASON: usize = 1000;

/// Why a file can't be imported.
#[derive(Debug)]
pub enum Failed {
    Read(io::Error),
    /// Short and printable, whatever the file holds.
    Refused(String),
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "read the file: {error}"),
            Self::Refused(reason) => write!(f, "the file can't be imported: {reason}"),
        }
    }
}

impl std::error::Error for Failed {}

impl From<io::Error> for Failed {
    fn from(error: io::Error) -> Self {
        Self::Read(error)
    }
}

/// What a file that passed holds.
#[derive(Debug)]
pub struct Checked {
    pub header: Header,
    pub end: End,
    /// In the file's order.
    pub objects: Vec<Object>,
    /// The bytes of the largest row or key-value entry.
    pub largest: u64,
    /// The bytes of the largest line that holds a schema and its counters, whitespace and all.
    pub schema: u64,
    /// The most entries of a schema.
    pub entries: u64,
}

/// An object of a checked file. There may be a million, so this is small.
#[derive(Debug, PartialEq, Eq)]
pub struct Object {
    pub id: Id,
    /// Where its first line starts.
    pub offset: u64,
    /// The length of all its lines.
    pub bytes: u64,
    pub rows: u64,
    pub keys: u64,
    pub alarm: Option<i64>,
    /// The bytes of its rows in the file.
    pub text: u64,
    /// How many indexes its schema creates.
    pub indexes: u32,
    /// For each table of its schema, in order, whether it is one of the largest, whose indexes must
    /// be created before their rows. To create one afterwards takes memory for all of it at once, so
    /// the other tables have at most 16 MiB together. Empty if that holds for all.
    pub large: Box<[bool]>,
}

/// Checks all of `file`, which starts with its header.
pub fn check(file: impl BufRead) -> Result<Checked, Failed> {
    check_with(file, LATE)
}

fn check_with(mut file: impl BufRead, late: u64) -> Result<Checked, Failed> {
    let mut line = Vec::new();
    if !read_line(&mut file, &mut line, MAX_LINE)? {
        return Err(Failed::Refused("it is empty".into()));
    }
    let mut checker = Checker::new(&line, late).map_err(|reason| at(1, &reason))?;
    for number in 2_u64.. {
        let more = read_line(&mut file, &mut line, MAX_LINE).map_err(|failed| match failed {
            Failed::Refused(reason) => at(number, &checker.within(&reason)),
            failed => failed,
        })?;
        if !more {
            break;
        }
        if kind(&line) == Some(Kind::End) {
            let checked = checker.end(&line).map_err(|reason| at(number, &reason))?;
            if !file.fill_buf()?.is_empty() {
                return Err(Failed::Refused("it goes on after its end".into()));
            }
            return Ok(checked);
        }
        checker.line(&line).map_err(|reason| at(number, &reason))?;
    }
    Err(Failed::Refused(
        "its last line is missing, so it isn't the whole export".into(),
    ))
}

/// Reads a file's first line alone, to refuse one that can't be imported before the rest comes.
pub fn header(line: &[u8]) -> Result<Header, Failed> {
    // The limit is for objects, and none is read with it.
    (Checker::new(line, 0).map(|checker| checker.header)).map_err(|reason| at(1, &reason))
}

fn at(line: u64, reason: &str) -> Failed {
    Failed::Refused(cut(&format!("line {line}: {reason}"), MAX_REASON))
}

/// Reads the next line, newline included, or answers `false` at the end of the file.
pub(super) fn read_line(
    file: &mut impl BufRead,
    line: &mut Vec<u8>,
    max: usize,
) -> Result<bool, Failed> {
    line.clear();
    file.take(max as u64 + 1).read_until(b'\n', line)?;
    if line.len() > max {
        return Err(Failed::Refused(format!("a line is over {max} bytes")));
    }
    if !line.is_empty() && !line.ends_with(b"\n") {
        let reason = "the file's last line is cut, so it isn't the whole export";
        return Err(Failed::Refused(reason.into()));
    }
    Ok(!line.is_empty())
}

pub(super) fn kind(line: &[u8]) -> Option<Kind> {
    let head = HEADS.iter().find(|(head, _)| line.starts_with(head));
    head.map(|(_, kind)| *kind)
}

/// An `object` line.
pub(super) struct ObjectLine<'a> {
    id: &'a RawValue,
    pub(super) schema: &'a RawValue,
    pub(super) sequence: &'a RawValue,
}

impl<'a> ObjectLine<'a> {
    /// The names of the tables that `large` marks ([`Object::large`]).
    pub(super) fn large(&self, large: &[bool]) -> Result<Vec<String>, String> {
        let mut names = Vec::new();
        if large.is_empty() {
            return Ok(names);
        }
        let mut large = large.iter();
        each(self.schema, MAX_SCHEMA, "entries in a schema", |entry| {
            let [kind, entry_name, ..] = fields(entry.get(), ["type", "name", "sql", "settings"])?;
            let is_table = text(present("type", kind)?, |kind| Ok(kind == "table"))?;
            if is_table && large.next() == Some(&true) {
                names.push(name(present("name", entry_name)?)?);
            }
            Ok(())
        })?;
        Ok(names)
    }

    pub(super) fn read(line: &'a str) -> Result<Self, String> {
        let [_, id, schema, sequence] = all_fields(line, ["kind", "id", "schema", "sequence"])?;
        Ok(Self {
            id,
            schema,
            sequence,
        })
    }
}

/// A `rows` line.
pub(super) struct RowsLine<'a> {
    pub(super) table: String,
    pub(super) columns: &'a RawValue,
    pub(super) rows: &'a RawValue,
    sha256: &'a RawValue,
}

impl<'a> RowsLine<'a> {
    pub(super) fn read(line: &'a str) -> Result<Self, String> {
        let [_, table, columns, rows, sha256] =
            all_fields(line, ["kind", "table", "columns", "rows", "sha256"])?;
        Ok(Self {
            table: name(table)?,
            columns,
            rows,
            sha256,
        })
    }
}

/// A `kv` line.
pub(super) struct KvLine<'a> {
    pub(super) entries: &'a RawValue,
    sha256: &'a RawValue,
}

impl<'a> KvLine<'a> {
    pub(super) fn read(line: &'a str) -> Result<Self, String> {
        let [_, entries, sha256] = all_fields(line, ["kind", "entries", "sha256"])?;
        Ok(Self { entries, sha256 })
    }
}

struct Checker {
    header: Header,
    ids: Ids,
    late: u64,
    largest: u64,
    schema: u64,
    entries: u64,
    tally: Tally,
    /// How many bytes of the file were read.
    offset: u64,
    seen: HashSet<Id>,
    objects: Vec<Object>,
    open: Option<Open>,
}

/// The object whose lines are being read.
struct Open {
    object: Object,
    /// Of its schema, in order.
    tables: Vec<Box<str>>,
    table: Option<Table>,
    /// Each table that has rows, by its place in `tables`, and the bytes of those.
    sizes: Vec<(usize, u64)>,
    /// The bytes of the largest row or entry.
    largest: u64,
    /// The last key read.
    key: Option<String>,
}

/// The table whose pages are being read.
struct Table {
    /// Which of [`Open::tables`] it is.
    index: usize,
    columns: Vec<String>,
}

impl Checker {
    fn new(line: &[u8], late: u64) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        if kind(line) != Some(Kind::Header) {
            return Err("it isn't the header of an export".into());
        }
        if line.len() > MAX_HEADER {
            return Err(format!("the header is over {MAX_HEADER} bytes"));
        }
        // Another format's header may have other fields.
        let Format { format } = serde_json::from_slice(line).map_err(unreadable)?;
        if format != FORMAT {
            return Err(format!(
                "the file has format {format}, and only {FORMAT} can be read"
            ));
        }
        let header: Header = record(
            line,
            [
                "kind",
                "format",
                "class",
                "uniqueKey",
                "sqlite",
                "compatibilityDate",
                "compatibilityFlags",
                "workerd",
                "objects",
            ],
        )?;
        if header.objects > MAX_OBJECTS {
            return Err(format!(
                "the file holds {} objects, and at most {MAX_OBJECTS} can be imported",
                header.objects
            ));
        }
        let mut tally = Tally::default();
        tally.bytes(line);
        Ok(Self {
            ids: Ids::new(&header.unique_key),
            header,
            late,
            largest: 0,
            schema: 0,
            entries: 0,
            tally,
            offset: line.len() as u64,
            seen: HashSet::new(),
            objects: Vec::new(),
            open: None,
        })
    }

    /// `reason` with the object whose lines are being read, if any.
    fn within(&self, reason: &str) -> String {
        match &self.open {
            Some(open) => format!("object {}: {reason}", open.object.id),
            None => reason.into(),
        }
    }

    /// Checks any line but the first and the last.
    fn line(&mut self, line: &[u8]) -> Result<(), String> {
        let kind = match kind(line) {
            Some(Kind::Header) => return Err(self.within("a second header")),
            Some(Kind::Control) | None => return Err(self.within("a line of an unknown kind")),
            Some(kind) => kind,
        };
        let text = str::from_utf8(line).map_err(|_| self.within("it isn't UTF-8"))?;
        if kind == Kind::Object {
            if let Some(open) = &self.open {
                return Err(unended(&open.object.id));
            }
            self.open = Some(self.object(text)?);
        } else {
            let Some(open) = &mut self.open else {
                return Err("it belongs to no object".into());
            };
            let result = match kind {
                Kind::Rows => open.rows(text),
                Kind::Kv => open.kv(text),
                _ => open.end(line, self.late),
            };
            result.map_err(|reason| format!("object {}: {reason}", open.object.id))?;
        }
        self.tally.bytes(line);
        self.offset += line.len() as u64;
        if kind == Kind::ObjectEnd {
            let Open {
                mut object,
                largest,
                ..
            } = self.open.take().expect("open above");
            self.largest = self.largest.max(largest);
            object.bytes = self.offset - object.offset;
            self.tally.object(&ObjectEnd {
                id: String::new(),
                rows: object.rows,
                keys: object.keys,
                alarm: object.alarm,
            });
            self.objects.push(object);
        }
        Ok(())
    }

    fn object(&mut self, line: &str) -> Result<Open, String> {
        if self.objects.len() as u64 == self.header.objects {
            return Err(format!(
                "the file holds more objects than the {} its header says",
                self.header.objects
            ));
        }
        let length = line.len() as u64;
        let line = ObjectLine::read(line)?;
        let id = text(line.id, |id| {
            Id::parse(id).ok_or_else(|| format!("{} is no Durable Object ID", shown(id)))
        })?;
        if !self.ids.holds(&id) {
            return Err(format!(
                "object {id}: its ID doesn't belong to the class's key {}",
                shown(&self.header.unique_key)
            ));
        }
        if !self.seen.insert(id) {
            return Err(format!("object {id} is in the file twice"));
        }
        let mut open = Open {
            object: Object {
                id,
                offset: self.offset,
                bytes: 0,
                rows: 0,
                keys: 0,
                alarm: None,
                text: 0,
                indexes: 0,
                large: Box::default(),
            },
            tables: Vec::new(),
            table: None,
            sizes: Vec::new(),
            largest: 0,
            key: None,
        };
        let entries = (open.schema(line.schema))
            .and_then(|entries| check_sequence(line.sequence).map(|()| entries))
            .map_err(|reason| format!("object {id}: {reason}"))?;
        self.schema = self.schema.max(length);
        self.entries = self.entries.max(entries as u64);
        if !self.header.sqlite && (line.schema.get() != "[]" || line.sequence.get() != "[]") {
            return Err(format!(
                "object {id}: it has a schema, but its class has no SQLite"
            ));
        }
        Ok(open)
    }

    fn end(self, line: &[u8]) -> Result<Checked, String> {
        if let Some(open) = &self.open {
            return Err(unended(&open.object.id));
        }
        if line.len() > Kind::End.max_bytes() {
            return Err("the last line is too long".into());
        }
        let end: End = record(line, ["kind", "objects", "rows", "keys", "sha256"])?;
        let read = self.tally.end();
        let counts = |end: &End| (end.objects, end.rows, end.keys);
        if counts(&end) != counts(&read) || self.header.objects != read.objects {
            return Err(format!(
                "the file holds {} objects, {} rows and {} keys, but says {}, {} and {}, and {} \
                 objects in its header",
                read.objects,
                read.rows,
                read.keys,
                end.objects,
                end.rows,
                end.keys,
                self.header.objects
            ));
        }
        if end.sha256 != read.sha256 {
            return Err("the file is damaged: its bytes don't match its digest".into());
        }
        Ok(Checked {
            header: self.header,
            end,
            objects: self.objects,
            largest: self.largest,
            schema: self.schema,
            entries: self.entries,
        })
    }
}

fn unended(id: &Id) -> String {
    format!("object {id}: its last line is missing")
}

impl Open {
    /// Answers how many entries `schema` has.
    fn schema(&mut self, schema: &RawValue) -> Result<usize, String> {
        let mut names = HashSet::new();
        each_packed(schema, MAX_SCHEMA, "entries in a schema", |entry| {
            let [kind, entry_name, sql, settings] =
                fields(entry.get(), ["type", "name", "sql", "settings"])?;
            // SQLite stores a statement as it was written but for its start, which is one of these.
            let (kind, starts): (_, &[&str]) = text(present("type", kind)?, |kind| match kind {
                "table" => Ok(("table", &["CREATE TABLE ", "CREATE VIRTUAL TABLE "][..])),
                "index" => Ok(("index", &["CREATE INDEX ", "CREATE UNIQUE INDEX "])),
                "view" => Ok(("view", &["CREATE VIEW "])),
                "trigger" => Ok(("trigger", &["CREATE TRIGGER "])),
                other => Err(format!("its schema has an unknown type {}", shown(other))),
            })?;
            let entry_name = name(present("name", entry_name)?)?;
            let refuse = |reason: &str| Err(format!("{kind} {}: {reason}", shown(&entry_name)));
            if reserved(&entry_name) {
                return refuse("its name is reserved");
            }
            text(present("sql", sql)?, |sql| {
                if sql.len() > MAX_SQL {
                    return refuse(&format!("its SQL is over {MAX_SQL} bytes"));
                }
                if !starts.iter().any(|start| sql.starts_with(start)) {
                    return refuse("its SQL isn't what SQLite stores for one");
                }
                Ok(())
            })?;
            // SQLite takes no two letters for one but ASCII's.
            if !names.insert((kind, entry_name.to_ascii_lowercase())) {
                return refuse("it is in the schema twice");
            }
            if let Some(settings) = settings {
                if kind != "table" {
                    return refuse("only a table has settings");
                }
                if let Err(reason) = check_settings(settings) {
                    return refuse(&reason);
                }
            }
            match kind {
                "table" => self.tables.push(entry_name.into()),
                "index" => self.object.indexes += 1,
                _ => {}
            }
            Ok(())
        })
    }

    fn rows(&mut self, line: &str) -> Result<(), String> {
        let page = RowsLine::read(line)?;
        let name = shown(&page.table);
        self.page(&page)
            .map_err(|reason| format!("table {name}: {reason}"))
    }

    fn page(&mut self, page: &RowsLine<'_>) -> Result<(), String> {
        if self.key.is_some() {
            return Err("its rows come after the object's keys".into());
        }
        let mut columns = Vec::new();
        each_packed(page.columns, MAX_COLUMNS, "columns", |column| {
            columns.push(name(column)?);
            Ok(())
        })?;
        // An export has every page of a table together, and the tables in the schema's order.
        let table = match &mut self.table {
            Some(table) if *self.tables[table.index] == *page.table => {
                if table.columns != columns {
                    return Err("its columns change between two pages".into());
                }
                table
            }
            last => {
                let next = last.as_ref().map_or(0, |last| last.index + 1);
                let find =
                    |tables: &[Box<str>]| tables.iter().position(|name| **name == *page.table);
                let Some(index) = find(&self.tables[next..]) else {
                    return Err(if find(&self.tables[..next]).is_some() {
                        "its rows are out of order".into()
                    } else {
                        "it isn't in the object's schema".into()
                    });
                };
                if columns.is_empty() {
                    return Err("it has no columns".into());
                }
                if insert_length(&page.table, &columns) > MAX_SQL {
                    return Err("its columns' names are too long to write a row".into());
                }
                self.sizes.push((next + index, 0));
                last.insert(Table {
                    index: next + index,
                    columns,
                })
            }
        };
        let largest = &mut self.largest;
        let rows = check_page(page.rows, page.sha256, "rows", |row| {
            *largest = (*largest).max(row.get().len() as u64);
            let cells = each_packed(row, table.columns.len(), "values in a row", check_cell)?;
            if cells != table.columns.len() {
                return Err(format!(
                    "a row has {cells} values for {} columns",
                    table.columns.len()
                ));
            }
            Ok(())
        })?;
        let bytes = page.rows.get().len() as u64;
        self.object.text += bytes;
        if let Some((_, size)) = self.sizes.last_mut() {
            *size += bytes;
        }
        self.object.rows += rows as u64;
        Ok(())
    }

    fn kv(&mut self, line: &str) -> Result<(), String> {
        let page = KvLine::read(line)?;
        let (last, largest) = (&mut self.key, &mut self.largest);
        let keys = check_page(page.entries, page.sha256, "keys", |entry| {
            *largest = (*largest).max(entry.get().len() as u64);
            let (key, value) = pair(entry).ok_or("an entry isn't a key and its value")?;
            let key = text(key, |key| Ok(key.to_owned()))?;
            if key == RESERVED_KEY {
                return Err(format!(
                    "key {}: organismd needs this key itself",
                    shown(&key)
                ));
            }
            if !value.get().starts_with('{') {
                return Err(format!("key {}: its value can't be read", shown(&key)));
            }
            // An export has them in the order of their bytes, as Rust compares strings.
            if last.as_ref().is_some_and(|last| *last >= key) {
                return Err(format!("key {}: it is twice or out of order", shown(&key)));
            }
            *last = Some(key);
            Ok(())
        })?;
        self.object.keys += keys as u64;
        Ok(())
    }

    fn end(&mut self, line: &[u8], late: u64) -> Result<(), String> {
        if line.len() > Kind::ObjectEnd.max_bytes() {
            return Err("its last line is too long".into());
        }
        let end: ObjectEnd = record(line, ["kind", "id", "rows", "keys", "alarm"])?;
        let object = &mut self.object;
        if end.id != object.id.to_string() {
            return Err(format!("it ends as object {}", shown(&end.id)));
        }
        if (end.rows, end.keys) != (object.rows, object.keys) {
            return Err(format!(
                "it holds {} rows and {} keys, but says {} and {}",
                object.rows, object.keys, end.rows, end.keys
            ));
        }
        if let Some(alarm) = end.alarm
            && !(1..=MAX_ALARM).contains(&alarm)
        {
            return Err(format!("its alarm is at {alarm}, which is no time"));
        }
        object.alarm = end.alarm;
        if object.text > late {
            let mut large = vec![false; self.tables.len()];
            self.sizes.sort_by_key(|(_, bytes)| Reverse(*bytes));
            let mut rest = object.text;
            for (index, bytes) in &self.sizes {
                if rest <= late {
                    break;
                }
                large[*index] = true;
                rest -= bytes;
            }
            object.large = large.into();
        }
        Ok(())
    }
}

/// The most bytes of the statement with which `write.js` inserts a row. The table can be there, and
/// be read, where this is over the limit: each name takes its quotes, and each value its cast.
fn insert_length(table: &str, columns: &[String]) -> usize {
    let quoted = |name: &str| name.len() + name.matches('"').count() + 2;
    let columns = columns.iter().map(|name| quoted(name));
    "INSERT INTO () VALUES ()".len()
        + quoted(table)
        + columns
            .map(|name| name + ",+CAST(? AS INTEGER),".len())
            .sum::<usize>()
}

/// Whether SQLite or workerd keeps names like this one for itself.
fn reserved(name: &str) -> bool {
    ["sqlite_", "_cf_"].iter().any(|prefix| {
        (name.as_bytes().get(..prefix.len()))
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
    })
}

fn check_sequence(sequence: &RawValue) -> Result<(), String> {
    each_packed(sequence, MAX_SCHEMA, "counters", |counter| {
        let (table, value) = pair(counter).ok_or("a counter isn't a table and its value")?;
        // With its brackets and the comma.
        if table.get().len() + value.get().len() + 3 != counter.get().len() {
            return Err("a counter has spaces between its table and its value".into());
        }
        let table = text(table, |table| Ok(shown(table)))?;
        text(value, |value| check_value("integer", value))
            .map_err(|reason| format!("table {table}: its counter: {reason}"))
    })?;
    Ok(())
}

fn check_settings(settings: &RawValue) -> Result<(), String> {
    each(settings, MAX_SETTINGS, "settings", |setting| {
        let (name, value) = pair(setting).ok_or("a setting isn't a name and its value")?;
        text(name, |_| Ok(()))?;
        check_cell(value)
    })?;
    Ok(())
}

/// Checks a page's digest and each element, and answers how many there are.
fn check_page<'a>(
    list: &'a RawValue,
    sha256: &RawValue,
    what: &str,
    check: impl FnMut(&'a RawValue) -> Result<(), String>,
) -> Result<usize, String> {
    let digest = sha256_hex(list.get().as_bytes());
    if !text(sha256, |sha256| Ok(digest == sha256))? {
        return Err("a page is damaged: it doesn't match its digest".into());
    }
    let count = each_packed(list, MAX_PAGE, &format!("{what} in a page"), check)?;
    if count == 0 {
        return Err("a page is empty".into());
    }
    Ok(count)
}

/// Checks a value: `null` or `[type, text]`.
fn check_cell(cell: &RawValue) -> Result<(), String> {
    if cell.get() == "null" {
        return Ok(());
    }
    let (kind, value) = pair(cell).ok_or("a value isn't a type and its text")?;
    text(kind, |kind| text(value, |value| check_value(kind, value)))
}

fn check_value(kind: &str, value: &str) -> Result<(), String> {
    let right = match kind {
        "integer" => value.parse::<i64>().is_ok_and(|n| n.to_string() == value),
        "real" => {
            matches!(value, "Infinity" | "-Infinity")
                || value.bytes().all(|byte| b"0123456789+-.e".contains(&byte))
                    && value.parse::<f64>().is_ok()
        }
        "text" => true,
        "blob" | "textBytes" => is_base64(value),
        _ => return Err(format!("a value has an unknown type {}", shown(kind))),
    };
    if !right {
        return Err(format!("{} is no {kind}", shown(value)));
    }
    Ok(())
}

/// Whether `text` is base64 with its padding. Decodes it a part at a time, to hold none of it.
fn is_base64(text: &str) -> bool {
    let mut bytes = [0; 3072];
    let mut parts = text.as_bytes().chunks(4096).peekable();
    while let Some(part) = parts.next() {
        let whole = parts.peek().is_none() || !part.ends_with(b"=");
        if !whole || BASE64.decode_slice(part, &mut bytes).is_err() {
            return false;
        }
    }
    true
}

/// Reads a small record, which must have `kind` and each of `names`, and no other field.
fn record<T: DeserializeOwned, const N: usize>(line: &[u8], names: [&str; N]) -> Result<T, String> {
    let line = str::from_utf8(line).map_err(|_| "it isn't UTF-8")?;
    all_fields(line, names)?;
    serde_json::from_str(line).map_err(unreadable)
}

/// The value of each field that `names` lists, all of which `object` must have.
pub(super) fn all_fields<'a, const N: usize>(
    object: &'a str,
    names: [&str; N],
) -> Result<[&'a RawValue; N], String> {
    let found = fields(object, names)?;
    let mut all = [RawValue::NULL; N];
    for ((value, found), name) in all.iter_mut().zip(found).zip(names) {
        *value = present(name, found)?;
    }
    Ok(all)
}

fn present<'a>(name: &str, field: Option<&'a RawValue>) -> Result<&'a RawValue, String> {
    field.ok_or_else(|| format!("its field {} is missing", shown(name)))
}

/// The value of each field that `names` lists. `object` may have no other, and none twice.
fn fields<'a, const N: usize>(
    object: &'a str,
    names: [&str; N],
) -> Result<[Option<&'a RawValue>; N], String> {
    struct Fields<'s, const N: usize>([&'s str; N]);
    impl<'de, const N: usize> Visitor<'de> for Fields<'_, N> {
        type Value = [Option<&'de RawValue>; N];

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut found = [None; N];
            while let Some(at) = map.next_key_seed(Name(&self.0))? {
                if found[at].replace(map.next_value()?).is_some() {
                    let reason = format!("its field {} is there twice", shown(self.0[at]));
                    return Err(de::Error::custom(reason));
                }
            }
            Ok(found)
        }
    }

    /// Reads a field's name as its place among those known.
    struct Name<'s>(&'s [&'s str]);
    impl<'de> DeserializeSeed<'de> for Name<'_> {
        type Value = usize;

        fn deserialize<D: Deserializer<'de>>(self, name: D) -> Result<usize, D::Error> {
            name.deserialize_str(self)
        }
    }
    impl Visitor<'_> for Name<'_> {
        type Value = usize;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a field")
        }

        fn visit_str<E: de::Error>(self, name: &str) -> Result<usize, E> {
            (self.0.iter().position(|known| *known == name))
                .ok_or_else(|| E::custom(format!("it has an unknown field {}", shown(name))))
        }
    }

    starts_with('{', object, "an object")?;
    let mut json = serde_json::Deserializer::from_str(object);
    (json.deserialize_map(Fields(names)))
        .and_then(|found| json.end().map(|()| found))
        .map_err(unreadable)
}

/// Whether `json` is `what`, which its first character tells. To be asked before serde, whose
/// error would hold all of a string that stands where something else should, and escape it.
pub(super) fn starts_with(first: char, json: &str, what: &str) -> Result<(), String> {
    if !json.starts_with(first) {
        return Err(format!("it has something else where {what} should be"));
    }
    Ok(())
}

/// Visits each element of a list, and answers how many there are. It keeps none, and stops after
/// `max`, so a line full of tiny ones takes no more memory than itself.
fn each<'a>(
    list: &'a RawValue,
    max: usize,
    what: &str,
    visit: impl FnMut(&'a RawValue) -> Result<(), String>,
) -> Result<usize, String> {
    struct Each<'s, F> {
        max: usize,
        what: &'s str,
        visit: F,
    }
    impl<'de, F: FnMut(&'de RawValue) -> Result<(), String>> Visitor<'de> for Each<'_, F> {
        type Value = usize;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a list")
        }

        fn visit_seq<A: SeqAccess<'de>>(mut self, mut list: A) -> Result<usize, A::Error> {
            let mut count = 0;
            while let Some(element) = list.next_element()? {
                if count == self.max {
                    let (max, what) = (self.max, self.what);
                    return Err(de::Error::custom(format!("over {max} {what}")));
                }
                count += 1;
                (self.visit)(element).map_err(de::Error::custom)?;
            }
            Ok(count)
        }
    }
    starts_with('[', list.get(), "a list")?;
    serde_json::Deserializer::from_str(list.get())
        .deserialize_seq(Each { max, what, visit })
        .map_err(|error| unplaced(&error))
}

/// The same of a list whose text goes to the copier as it is: nothing may stand between two elements
/// but a comma, or spaces could make a request of any size.
fn each_packed<'a>(
    list: &'a RawValue,
    max: usize,
    what: &str,
    mut visit: impl FnMut(&'a RawValue) -> Result<(), String>,
) -> Result<usize, String> {
    // With its brackets and a comma after each element but the last.
    let mut length = 1;
    let count = each(list, max, what, |element| {
        length += element.get().len() + 1;
        visit(element)
    })?;
    if length.max(2) != list.get().len() {
        return Err("a list has spaces between its elements".into());
    }
    Ok(count)
}

/// Both elements of a list of two.
fn pair(list: &RawValue) -> Option<(&RawValue, &RawValue)> {
    let list = list.get();
    list.starts_with('[')
        .then(|| serde_json::from_str(list).ok())?
}

/// A name that SQL gave, none of which is longer than its statement.
fn name(string: &RawValue) -> Result<String, String> {
    text(string, |name| {
        if name.len() > MAX_SQL {
            return Err(format!("the name {} is over {MAX_SQL} bytes", shown(name)));
        }
        Ok(name.to_owned())
    })
}

/// Hands a string to `read`, without a copy where it can.
pub(super) fn text<T>(
    string: &RawValue,
    read: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, String> {
    struct Text<F>(F);
    impl<T, F: FnOnce(&str) -> Result<T, String>> Visitor<'_> for Text<F> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a string")
        }

        fn visit_str<E: de::Error>(self, text: &str) -> Result<T, E> {
            (self.0)(text).map_err(E::custom)
        }
    }
    starts_with('"', string.get(), "a string")?;
    serde_json::Deserializer::from_str(string.get())
        .deserialize_str(Text(read))
        .map_err(|error| unplaced(&error))
}

/// Why JSON can't be read.
fn unreadable(error: serde_json::Error) -> String {
    format!("it can't be read: {}", unplaced(&error))
}

/// The error without its place, which is one within the part of the line that was read.
pub(super) fn unplaced(error: &serde_json::Error) -> String {
    let text = error.to_string();
    let place = format!(" at line {} column {}", error.line(), error.column());
    text.strip_suffix(&place).unwrap_or(&text).to_owned()
}

/// A name from the file, in quotes.
pub fn shown(name: &str) -> String {
    serde_json::Value::from(cut(name, MAX_NAME)).to_string()
}

/// The first `max` characters of `text`, without what a terminal would act on.
pub(super) fn cut(text: &str, max: usize) -> String {
    let mut characters = text.chars();
    let mut start: String = (characters.by_ref().take(max))
        .map(|c| if is_unprintable(c) { '\u{fffd}' } else { c })
        .collect();
    if characters.next().is_some() {
        start.push('…');
    }
    start
}

#[cfg(test)]
mod tests;
