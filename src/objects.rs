//! The file a Durable Object class is exported to, format 1.
//!
//! Each line is a JSON object, and its first bytes say what it is:
//!
//! - `header`: the class and how its objects are stored ([`Header`]).
//! - `object`: `id`, `schema` (`type`, `name` and `sql` of everything the object created, in that
//!   order) and `sequence` (the AUTOINCREMENT counters, as `[table, text]`). An FTS5 table with
//!   settings of its own also has `settings`, as `[name, value]`, each to be set by inserting them.
//! - `rows`: `table`, `columns`, `rows` and `sha256`, the digest of the exact text of `rows`. A value
//!   is `null` or `[type, text]`: `integer` in decimal, `real` as JavaScript writes it (`-0` and
//!   `Infinity` too), `text`, `blob` in base64, and `textBytes`, text that isn't valid UTF-8, in
//!   base64. A column that the table's `sql` doesn't name is its rowid, under a name that leads to it.
//! - `kv`: `entries` (`[key, value]`, the value as `config/copier/codec.js` writes it) and `sha256`, the
//!   digest of the exact text of `entries`.
//! - `objectEnd`: what the object held, and its alarm ([`ObjectEnd`]).
//! - `end`: what the file holds, and the digest of every byte before this line ([`End`]).
//!
//! The digests catch damage, not tampering, so an import takes a file only after [`check`]. While
//! a file is sent, lines that start with `{"control":` may stand between its own. They are no part
//! of it.

pub mod check;
pub mod ids;
#[cfg(test)]
pub mod made;
pub mod memory;
pub mod parts;
pub mod plan;
pub mod steps;

use std::fmt;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

pub const FORMAT: u32 = 1;

/// The most bytes a line that [`Lines`] hands over whole may have, its newline included.
const MAX_RECORD: usize = 4096;

/// The same for a control line, which may hold an error's text.
const MAX_CONTROL: usize = 64 * 1024;

const HEADS: [(&[u8], Kind); 7] = [
    (b"{\"kind\":\"header\"", Kind::Header),
    (b"{\"kind\":\"object\"", Kind::Object),
    (b"{\"kind\":\"rows\"", Kind::Rows),
    (b"{\"kind\":\"kv\"", Kind::Kv),
    (b"{\"kind\":\"objectEnd\"", Kind::ObjectEnd),
    (b"{\"kind\":\"end\"", Kind::End),
    (b"{\"control\":", Kind::Control),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Header,
    Object,
    Rows,
    Kv,
    ObjectEnd,
    End,
    Control,
}

impl Kind {
    /// Whether a line of this kind is small, and handed over whole.
    fn is_record(self) -> bool {
        matches!(self, Self::ObjectEnd | Self::End | Self::Control)
    }

    fn max_bytes(self) -> usize {
        match self {
            Self::Control => MAX_CONTROL,
            _ => MAX_RECORD,
        }
    }
}

/// The first line of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename = "header", rename_all = "camelCase")]
pub struct Header {
    pub format: u32,
    pub class: String,
    pub unique_key: String,
    pub sqlite: bool,
    pub compatibility_date: String,
    pub compatibility_flags: Vec<String>,
    /// The workerd release that read the objects.
    pub workerd: String,
    pub objects: u64,
}

/// The last line of each object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename = "objectEnd", rename_all = "camelCase")]
pub struct ObjectEnd {
    pub id: String,
    pub rows: u64,
    pub keys: u64,
    /// In milliseconds since the Unix epoch. An import sets it last.
    pub alarm: Option<i64>,
}

/// The last line of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename = "end", rename_all = "camelCase")]
pub struct End {
    pub objects: u64,
    pub rows: u64,
    pub keys: u64,
    pub sha256: String,
}

/// A record as a line of the file.
pub fn line(record: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    Ok(line)
}

/// Reads a line that [`Lines`] handed over whole.
pub fn parse<T: DeserializeOwned>(line: &[u8]) -> Result<T, Malformed> {
    serde_json::from_slice(line)
        .map_err(|error| Malformed(format!("a line can't be read: {error}")))
}

/// Why bytes are no export, or not a whole one.
#[derive(Debug, PartialEq, Eq)]
pub struct Malformed(String);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not an export this organismctl can read: {}", self.0)
    }
}

impl std::error::Error for Malformed {}

/// What [`Lines::next`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Piece<'a> {
    /// The next bytes of the file, which needn't be a whole line.
    Bytes(&'a [u8]),
    /// A whole `objectEnd`, `end` or control line, newline included.
    Record(Kind, &'a [u8]),
}

/// Takes a stream of lines apart as it comes, in chunks cut anywhere. A line can be as large as
/// a page, so it holds the start of one, until that says what it is, and whole records only.
#[derive(Default)]
pub struct Lines {
    held: Vec<u8>,
    state: State,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum State {
    /// At the start of a line, whose first bytes are held.
    #[default]
    Start,
    /// In a line that is passed on as it comes.
    Passing,
    /// In a record, which is held.
    Record(Kind),
    /// What is held was handed over.
    Given(bool),
}

impl Lines {
    /// The next piece of `chunk`, which it takes off the front, or `None` once all of it is read.
    pub fn next<'a, 'c: 'a>(
        &'a mut self,
        chunk: &mut &'c [u8],
    ) -> Result<Option<Piece<'a>>, Malformed> {
        if let State::Given(passing) = self.state {
            self.held.clear();
            self.state = if passing {
                State::Passing
            } else {
                State::Start
            };
        }
        while let Some((&byte, rest)) = chunk.split_first() {
            match self.state {
                State::Passing => {
                    let newline = chunk.iter().position(|&byte| byte == b'\n');
                    if newline.is_some() {
                        self.state = State::Start;
                    }
                    let (bytes, rest) = chunk.split_at(newline.map_or(chunk.len(), |at| at + 1));
                    *chunk = rest;
                    return Ok(Some(Piece::Bytes(bytes)));
                }
                State::Start => {
                    self.held.push(byte);
                    *chunk = rest;
                    match kind(&self.held)? {
                        Some(kind) if kind.is_record() => self.state = State::Record(kind),
                        Some(_) => {
                            self.state = State::Given(true);
                            return Ok(Some(Piece::Bytes(&self.held)));
                        }
                        None => {}
                    }
                }
                State::Record(kind) => {
                    self.held.push(byte);
                    *chunk = rest;
                    if byte == b'\n' {
                        self.state = State::Given(false);
                        return Ok(Some(Piece::Record(kind, &self.held)));
                    }
                    let max = kind.max_bytes();
                    if self.held.len() == max {
                        return Err(Malformed(format!("a line of over {max} bytes")));
                    }
                }
                State::Given(_) => unreachable!("left above"),
            }
        }
        Ok(None)
    }

    /// Whether the last line read is whole, so that another may follow or the stream may end.
    pub fn between_lines(&self) -> bool {
        match self.state {
            State::Start => self.held.is_empty(),
            State::Given(passing) => !passing,
            State::Passing | State::Record(_) => false,
        }
    }
}

/// The kind of line that starts with `start`, or `None` while it is too short to tell.
fn kind(start: &[u8]) -> Result<Option<Kind>, Malformed> {
    if let Some((_, kind)) = HEADS.iter().find(|(head, _)| *head == start) {
        return Ok(Some(*kind));
    }
    if HEADS.iter().any(|(head, _)| head.starts_with(start)) {
        return Ok(None);
    }
    Err(Malformed(format!(
        "a line starts with {:?}",
        String::from_utf8_lossy(start)
    )))
}

/// The digest and the counts of a file, as it is written or read.
#[derive(Default)]
pub struct Tally {
    digest: Sha256,
    objects: u64,
    rows: u64,
    keys: u64,
}

impl Tally {
    /// Counts bytes of the file, in order: every one but those of the `end` line.
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.digest.update(bytes);
    }

    /// Counts an object, whose `objectEnd` line goes to [`Tally::bytes`] as well.
    pub fn object(&mut self, object: &ObjectEnd) {
        self.objects += 1;
        self.rows = self.rows.saturating_add(object.rows);
        self.keys = self.keys.saturating_add(object.keys);
    }

    /// The `end` record of a file that ends here.
    pub fn end(self) -> End {
        let digest = self.digest.finalize();
        End {
            objects: self.objects,
            rows: self.rows,
            keys: self.keys,
            sha256: digest.iter().map(|byte| format!("{byte:02x}")).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> Vec<u8> {
        let header = Header {
            format: FORMAT,
            class: "Room".into(),
            unique_key: "cells:v1:4:shop:Room".into(),
            sqlite: true,
            compatibility_date: "2026-03-01".into(),
            compatibility_flags: vec!["nodejs_compat".into()],
            workerd: "1.20261229.1".into(),
            objects: 1,
        };
        let object = ObjectEnd {
            id: "ab".into(),
            rows: 1,
            keys: 1,
            alarm: Some(1_767_225_600_000),
        };
        let mut bytes = line(&header).unwrap();
        bytes.extend(b"{\"kind\":\"object\",\"id\":\"ab\",\"schema\":[],\"sequence\":[]}\n");
        bytes.extend(
            "{\"kind\":\"rows\",\"rows\":[[[\"text\",\"é {\\\"kind\\\":\\\"end\\\"\"]]]}\n".bytes(),
        );
        bytes.extend(b"{\"control\":\"progress\",\"objects\":0}\n");
        bytes.extend(b"{\"kind\":\"kv\",\"entries\":[]}\n");
        bytes.extend(line(&object).unwrap());
        bytes
    }

    #[derive(Debug, PartialEq)]
    struct Stream {
        /// The file's own.
        bytes: Vec<u8>,
        records: Vec<(Kind, Vec<u8>)>,
        whole: bool,
    }

    fn read<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Result<Stream, Malformed> {
        let mut lines = Lines::default();
        let (mut bytes, mut records) = (Vec::new(), Vec::new());
        for mut chunk in chunks {
            while let Some(piece) = lines.next(&mut chunk)? {
                match piece {
                    Piece::Bytes(piece) => bytes.extend(piece),
                    Piece::Record(kind, line) => {
                        if kind != Kind::Control {
                            bytes.extend(line);
                        }
                        records.push((kind, line.to_vec()));
                    }
                }
            }
        }
        let whole = lines.between_lines();
        Ok(Stream {
            bytes,
            records,
            whole,
        })
    }

    #[test]
    fn a_stream_reads_the_same_however_it_is_cut() {
        let mut tally = Tally::default();
        let stream = {
            let mut stream = file();
            let Stream { bytes, records, .. } = read([stream.as_slice()]).unwrap();
            tally.bytes(&bytes);
            tally.object(&parse(&records[1].1).unwrap());
            stream.extend(line(&tally.end()).unwrap());
            stream
        };
        let whole = read([stream.as_slice()]).unwrap();
        let text = String::from_utf8(stream.clone()).unwrap();
        let control = "{\"control\":\"progress\",\"objects\":0}\n";
        assert_eq!(whole.bytes, text.replace(control, "").into_bytes());
        let kinds: Vec<_> = whole.records.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, [Kind::Control, Kind::ObjectEnd, Kind::End]);
        assert_eq!(whole.records[0].1, control.as_bytes());
        assert!(whole.whole);

        for size in 1..=stream.len() {
            assert_eq!(
                read(stream.chunks(size)).unwrap(),
                whole,
                "chunks of {size}"
            );
        }
        for first in 0..=stream.len() {
            let (start, rest) = stream.split_at(first);
            for second in 0..=rest.len() {
                let (middle, end) = rest.split_at(second);
                assert_eq!(
                    read([start, middle, end]).unwrap(),
                    whole,
                    "{first}, {second}"
                );
            }
        }
    }

    #[test]
    fn only_a_stream_cut_between_lines_is_whole() {
        let stream = file();
        for length in 0..=stream.len() {
            let ends = length == 0 || stream[length - 1] == b'\n';
            assert_eq!(read([&stream[..length]]).unwrap().whole, ends, "{length}");
        }
    }

    #[test]
    fn a_page_is_passed_on_without_being_held() {
        let mut lines = Lines::default();
        let mut page = b"{\"kind\":\"rows\",\"rows\":\"".to_vec();
        page.resize(1 << 20, b'x');
        let mut chunk = page.as_slice();
        let mut pieces = 0;
        while lines.next(&mut chunk).unwrap().is_some() {
            pieces += 1;
        }
        assert_eq!(pieces, 2);
        assert!(lines.held.capacity() < 64, "{}", lines.held.capacity());
    }

    #[test]
    fn a_line_of_an_unknown_kind_or_an_endless_record_is_refused() {
        for start in [
            "\n",
            "x",
            "{\"kind\":\"blob\"",
            "{\"kind\": \"end\"",
            "{\"kinds\"",
        ] {
            assert!(read([start.as_bytes()]).is_err(), "{start}");
        }
        for (start, max) in [
            ("{\"control\":\"", MAX_CONTROL),
            ("{\"kind\":\"end\"", MAX_RECORD),
        ] {
            let mut record = start.as_bytes().to_vec();
            record.resize(max - 1, b'x');
            assert!(read([record.as_slice()]).is_ok());
            record.push(b'\n');
            assert!(read([record.as_slice()]).is_ok());
            record.insert(20, b'x');
            assert!(read([record.as_slice()]).is_err());
        }
    }

    #[test]
    fn a_record_of_another_kind_or_with_a_part_missing_is_refused() {
        let end = line(&Tally::default().end()).unwrap();
        assert_eq!(parse::<End>(&end).unwrap(), Tally::default().end());
        assert!(parse::<ObjectEnd>(&end).is_err());
        assert!(parse::<End>(b"{\"kind\":\"end\",\"objects\":1}").is_err());
    }

    #[test]
    fn the_tally_counts_what_the_objects_held() {
        let mut tally = Tally::default();
        tally.bytes(b"ab");
        tally.bytes(b"c");
        for alarm in [None, Some(1)] {
            tally.object(&ObjectEnd {
                id: "ab".into(),
                rows: 3,
                keys: 2,
                alarm,
            });
        }
        let end = tally.end();
        assert_eq!((end.objects, end.rows, end.keys), (2, 6, 4));
        assert_eq!(
            end.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
