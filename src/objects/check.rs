//! Checks a whole file of untrusted origin, and reads its objects again to write them.
//!
//! [`check`] holds one line at a time and keeps little of each object, so no file fills memory. It
//! refuses what an export never writes, as far as that shows without SQLite: whether the SQL and the
//! values are accepted is the copier's to find out. Rows that are out of their table's order aren't
//! seen here either, since nothing in the file says what that order is.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::{self, BufRead, Read as _};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::de::{DeserializeOwned, Deserializer as _, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, de};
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
const MAX_OBJECTS: u64 = 1_000_000;
/// SQLite's limits as workerd sets them: the columns of a table, here with its rowid, and the bytes
/// of a statement.
const MAX_COLUMNS: usize = 101;
const MAX_SQL: usize = 100_000;
/// The most entries of a schema, and counters. No limit of SQLite's, which reads all of a schema to
/// open a database; but each takes memory.
const MAX_SCHEMA: usize = 100_000;
/// Far more settings than FTS5 has.
const MAX_SETTINGS: usize = 100;
/// The last time a JavaScript `Date` can hold.
const MAX_ALARM: i64 = 8_640_000_000_000_000;
/// From this many bytes of rows in the file on, a table is large.
const LARGE: u64 = 256 << 20;

/// The most characters that a refusal shows of a name, and has in all.
const MAX_NAME: usize = 200;
const MAX_REASON: usize = 1000;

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
    /// How many indexes its schema creates.
    pub indexes: u32,
    /// The tables whose indexes must be created before their rows: to create one afterwards takes a
    /// single transaction, which fails near 1 GiB.
    pub large: Box<[Box<str>]>,
}

/// Checks all of `file`, which starts with its header.
pub fn check(file: impl BufRead) -> Result<Checked, Failed> {
    check_with(file, LARGE)
}

fn check_with(mut file: impl BufRead, large: u64) -> Result<Checked, Failed> {
    let mut line = Vec::new();
    if !read_line(&mut file, &mut line, MAX_LINE)? {
        return Err(Failed::Refused("it is empty".into()));
    }
    let mut checker = Checker::new(&line, large).map_err(|reason| at(1, &reason))?;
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
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObjectLine<'a> {
    #[serde(rename = "kind")]
    _kind: IgnoredAny,
    #[serde(borrow)]
    id: Cow<'a, str>,
    #[serde(borrow)]
    pub(super) schema: &'a RawValue,
    #[serde(borrow)]
    pub(super) sequence: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaEntry<'a> {
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    sql: Cow<'a, str>,
    #[serde(borrow)]
    settings: Option<&'a RawValue>,
}

/// A `rows` line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RowsLine<'a> {
    #[serde(rename = "kind")]
    _kind: IgnoredAny,
    #[serde(borrow)]
    pub(super) table: Cow<'a, str>,
    #[serde(borrow)]
    pub(super) columns: &'a RawValue,
    #[serde(borrow)]
    pub(super) rows: &'a RawValue,
    #[serde(borrow)]
    sha256: Cow<'a, str>,
}

/// A `kv` line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KvLine<'a> {
    #[serde(rename = "kind")]
    _kind: IgnoredAny,
    #[serde(borrow)]
    pub(super) entries: &'a RawValue,
    #[serde(borrow)]
    sha256: Cow<'a, str>,
}

struct Checker {
    header: Header,
    ids: Ids,
    large: u64,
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
    large: Vec<Box<str>>,
    /// The last key read.
    key: Option<String>,
}

/// The table whose pages are being read.
struct Table {
    /// Which of [`Open::tables`] it is.
    index: usize,
    columns: Vec<String>,
    /// The bytes of its rows.
    bytes: u64,
}

impl Checker {
    fn new(line: &[u8], large: u64) -> Result<Self, String> {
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
            &[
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
            large,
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
            Some(Kind::Header) => return Err("a second header".into()),
            Some(Kind::Control) | None => return Err("a line of an unknown kind".into()),
            Some(kind) => kind,
        };
        if kind == Kind::Object {
            if let Some(open) = &self.open {
                return Err(unended(&open.object.id));
            }
            self.open = Some(self.object(line)?);
        } else {
            let Some(open) = &mut self.open else {
                return Err("it belongs to no object".into());
            };
            let result = match kind {
                Kind::Rows => open.rows(line, self.large),
                Kind::Kv => open.kv(line),
                _ => open.end(line),
            };
            result.map_err(|reason| format!("object {}: {reason}", open.object.id))?;
        }
        self.tally.bytes(line);
        self.offset += line.len() as u64;
        if kind == Kind::ObjectEnd {
            let mut object = self.open.take().expect("open above").object;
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

    fn object(&mut self, line: &[u8]) -> Result<Open, String> {
        if self.objects.len() as u64 == self.header.objects {
            return Err(format!(
                "the file holds more objects than the {} its header says",
                self.header.objects
            ));
        }
        let line: ObjectLine<'_> = serde_json::from_slice(line).map_err(unreadable)?;
        let id = Id::parse(&line.id)
            .ok_or_else(|| format!("{} is no Durable Object ID", shown(&line.id)))?;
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
                indexes: 0,
                large: Box::default(),
            },
            tables: Vec::new(),
            table: None,
            large: Vec::new(),
            key: None,
        };
        (open.schema(line.schema))
            .and_then(|()| check_sequence(line.sequence))
            .map_err(|reason| format!("object {id}: {reason}"))?;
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
        let end: End = record(line, &["objects", "rows", "keys", "sha256"])?;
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
        })
    }
}

fn unended(id: &Id) -> String {
    format!("object {id}: its last line is missing")
}

impl Open {
    fn schema(&mut self, schema: &RawValue) -> Result<(), String> {
        let mut names = HashSet::new();
        each(schema, MAX_SCHEMA, "entries in a schema", |entry| {
            let entry: SchemaEntry<'_> = serde_json::from_str(entry.get()).map_err(unreadable)?;
            // SQLite stores a statement as it was written but for its start, which is one of these.
            let (kind, starts): (_, &[&str]) = match &*entry.kind {
                "table" => ("table", &["CREATE TABLE ", "CREATE VIRTUAL TABLE "]),
                "index" => ("index", &["CREATE INDEX ", "CREATE UNIQUE INDEX "]),
                "view" => ("view", &["CREATE VIEW "]),
                "trigger" => ("trigger", &["CREATE TRIGGER "]),
                other => return Err(format!("its schema has an unknown type {}", shown(other))),
            };
            let refuse = |reason: &str| Err(format!("{kind} {}: {reason}", shown(&entry.name)));
            if reserved(&entry.name) {
                return refuse("its name is reserved");
            }
            // No name is longer than the statement that gives it.
            if entry.name.len() > MAX_SQL {
                return refuse(&format!("its name is over {MAX_SQL} bytes"));
            }
            if entry.sql.len() > MAX_SQL {
                return refuse(&format!("its SQL is over {MAX_SQL} bytes"));
            }
            if !starts.iter().any(|start| entry.sql.starts_with(start)) {
                return refuse("its SQL isn't what SQLite stores for one");
            }
            // SQLite takes no two letters for one but ASCII's.
            if !names.insert((kind, entry.name.to_ascii_lowercase())) {
                return refuse("it is in the schema twice");
            }
            if let Some(settings) = entry.settings {
                if kind != "table" {
                    return refuse("only a table has settings");
                }
                if let Err(reason) = check_settings(settings) {
                    return refuse(&reason);
                }
            }
            match kind {
                "table" => self.tables.push(entry.name.into()),
                "index" => self.object.indexes += 1,
                _ => {}
            }
            Ok(())
        })?;
        Ok(())
    }

    fn rows(&mut self, line: &[u8], large: u64) -> Result<(), String> {
        let page: RowsLine<'_> = serde_json::from_slice(line).map_err(unreadable)?;
        let name = shown(&page.table);
        self.page(&page, large)
            .map_err(|reason| format!("table {name}: {reason}"))
    }

    fn page(&mut self, page: &RowsLine<'_>, large: u64) -> Result<(), String> {
        if self.key.is_some() {
            return Err("its rows come after the object's keys".into());
        }
        let mut columns = Vec::new();
        each(page.columns, MAX_COLUMNS, "columns", |column| {
            text(column, |column| {
                columns.push(column.to_owned());
                Ok(())
            })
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
                last.insert(Table {
                    index: next + index,
                    columns,
                    bytes: 0,
                })
            }
        };
        let rows = check_page(page.rows, &page.sha256, "rows", |row| {
            let cells = each(row, table.columns.len(), "values in a row", check_cell)?;
            if cells != table.columns.len() {
                return Err(format!(
                    "a row has {cells} values for {} columns",
                    table.columns.len()
                ));
            }
            Ok(())
        })?;
        let before = table.bytes;
        table.bytes += page.rows.get().len() as u64;
        if before < large && table.bytes >= large {
            self.large.push((*page.table).into());
        }
        self.object.rows += rows as u64;
        Ok(())
    }

    fn kv(&mut self, line: &[u8]) -> Result<(), String> {
        let page: KvLine<'_> = serde_json::from_slice(line).map_err(unreadable)?;
        let last = &mut self.key;
        let keys = check_page(page.entries, &page.sha256, "keys", |entry| {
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

    fn end(&mut self, line: &[u8]) -> Result<(), String> {
        if line.len() > Kind::ObjectEnd.max_bytes() {
            return Err("its last line is too long".into());
        }
        let end: ObjectEnd = record(line, &["id", "rows", "keys", "alarm"])?;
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
        object.large = std::mem::take(&mut self.large).into();
        Ok(())
    }
}

/// Whether SQLite or workerd keeps names like this one for itself.
fn reserved(name: &str) -> bool {
    ["sqlite_", "_cf_"].iter().any(|prefix| {
        (name.as_bytes().get(..prefix.len()))
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
    })
}

fn check_sequence(sequence: &RawValue) -> Result<(), String> {
    each(sequence, MAX_SCHEMA, "counters", |counter| {
        let (table, value) = pair(counter).ok_or("a counter isn't a table and its value")?;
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
    sha256: &str,
    what: &str,
    mut check: impl FnMut(&'a RawValue) -> Result<(), String>,
) -> Result<usize, String> {
    if sha256_hex(list.get().as_bytes()) != sha256 {
        return Err("a page is damaged: it doesn't match its digest".into());
    }
    // With its brackets and a comma after each element but the last.
    let mut length = 1;
    let count = each(list, MAX_PAGE, &format!("{what} in a page"), |element| {
        length += element.get().len() + 1;
        check(element)
    })?;
    if count == 0 {
        return Err("a page is empty".into());
    }
    // What is cut from a page later is the text between two elements.
    if length != list.get().len() {
        return Err("a page has spaces between its elements".into());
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

/// Reads a small record, which must have `kind` and each of `fields`, and no other.
fn record<T: DeserializeOwned>(line: &[u8], fields: &[&str]) -> Result<T, String> {
    let mut found: BTreeMap<Cow<'_, str>, &RawValue> =
        serde_json::from_slice(line).map_err(unreadable)?;
    for field in fields.iter().chain(&["kind"]) {
        if found.remove(*field).is_none() {
            return Err(format!("its field {} is missing", shown(field)));
        }
    }
    if let Some(field) = found.keys().next() {
        return Err(format!("it has an unknown field {}", shown(field)));
    }
    serde_json::from_slice(line).map_err(unreadable)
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
    serde_json::Deserializer::from_str(list.get())
        .deserialize_seq(Each { max, what, visit })
        .map_err(|error| unplaced(&error))
}

/// Both elements of a list of two.
fn pair(list: &RawValue) -> Option<(&RawValue, &RawValue)> {
    serde_json::from_str(list.get()).ok()
}

/// Hands a string to `read`, without a copy where it can.
fn text<T>(string: &RawValue, read: impl FnOnce(&str) -> Result<T, String>) -> Result<T, String> {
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
    serde_json::Deserializer::from_str(string.get())
        .deserialize_str(Text(read))
        .map_err(|error| unplaced(&error))
}

/// Why JSON can't be read, which may quote the file.
fn unreadable(error: serde_json::Error) -> String {
    format!("it can't be read: {}", unplaced(&error))
}

/// The error without its place, which is one within the part of the line that was read.
fn unplaced(error: &serde_json::Error) -> String {
    let text = error.to_string();
    let place = format!(" at line {} column {}", error.line(), error.column());
    text.strip_suffix(&place).unwrap_or(&text).to_owned()
}

/// A name from the file, in quotes.
fn shown(name: &str) -> String {
    serde_json::Value::from(cut(name, MAX_NAME)).to_string()
}

/// The first `max` characters of `text`, without what a terminal would act on.
fn cut(text: &str, max: usize) -> String {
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
