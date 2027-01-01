//! Reads the objects of a checked file again, in parts small enough for the copier.

use std::io::{self, BufRead, Seek, SeekFrom};
use std::ops::Range;

use serde::de::IgnoredAny;
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};

use super::check::{
    Failed, KvLine, MAX_LINE, MAX_PAGE, Object, ObjectLine, RowsLine, kind, read_line,
};
use super::{Kind, ObjectEnd, parse};
use crate::token::hex;

/// The most bytes of a list in a part, unless a single element is larger. The copier takes about
/// twenty times as much memory for it.
pub(super) const MAX_BYTES: usize = 2 << 20;
/// The fewest rows that a part may be held to for its table's indexes.
const MIN_ROWS: usize = 500;

/// A part of an object, in the order an import writes them.
#[derive(Debug)]
pub enum Part<'a> {
    /// Its schema and its counters, each the exact text of the list.
    Object {
        schema: &'a str,
        sequence: &'a str,
        /// The tables that get their indexes before their rows.
        early: &'a [String],
    },
    Rows {
        table: &'a str,
        /// The exact text of the list.
        columns: &'a str,
        rows: List<'a>,
    },
    Kv(List<'a>),
    End(ObjectEnd),
}

/// Whole elements of a page's list.
#[derive(Debug)]
pub struct List<'a> {
    /// The elements with a comma between each two, but without the list's brackets.
    pub elements: &'a str,
    pub count: usize,
    /// The last of them.
    pub last: &'a str,
    /// The digest of `[elements]`.
    pub sha256: String,
}

/// Reads one object, a line at a time.
pub struct Parts<'o, R> {
    object: &'o Object,
    file: R,
    line: String,
    early: Vec<String>,
    at: At,
    /// Whether rows are handed over, or passed by.
    rows: bool,
}

/// What [`Parts::line`] holds that is still to be handed over.
enum At {
    Nothing,
    Object,
    Page(Page),
    End,
    /// The object's last line was handed over.
    Ended,
}

/// What the next part is.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Ahead {
    Object,
    /// The bytes of its elements, and what part of the most that a request may hold they are, of
    /// [`MAX_PAGE`].
    List {
        bytes: usize,
        weight: usize,
    },
    End,
}

/// A page of rows or keys.
struct Page {
    /// The table and the text of its columns, or `None` for keys.
    table: Option<(String, String)>,
    /// Where in the line the elements are that weren't handed over.
    rest: Range<usize>,
    /// The most elements of a part.
    most: usize,
    /// The next part, once it was looked for.
    next: Option<Cut>,
}

/// Where in the line a part is.
struct Cut {
    elements: Range<usize>,
    /// Where its last element starts.
    last: usize,
    count: usize,
}

impl Object {
    /// Reads the object from `file`, in which [`check`](super::check::check) found it.
    pub fn parts<R: BufRead + Seek>(&self, mut file: R) -> io::Result<Parts<'_, R>> {
        file.seek(SeekFrom::Start(self.offset))?;
        Ok(Parts {
            object: self,
            file,
            line: String::new(),
            early: Vec::new(),
            at: At::Nothing,
            rows: true,
        })
    }
}

impl<R: BufRead> Parts<'_, R> {
    /// The same without the object's rows.
    pub fn without_rows(mut self) -> Self {
        self.rows = false;
        self
    }

    /// The next part, or `None` after [`Part::End`].
    pub fn next(&mut self) -> Result<Option<Part<'_>>, Failed> {
        self.advance()?;
        if matches!(self.at, At::Object) {
            self.at = At::Nothing;
            let line = ObjectLine::read(&self.line).map_err(|_| changed())?;
            self.early = (line.large(&self.object.large)).map_err(|_| changed())?;
            return Ok(Some(Part::Object {
                schema: line.schema.get(),
                sequence: line.sequence.get(),
                early: &self.early,
            }));
        }
        if matches!(self.at, At::End) {
            self.at = At::Ended;
            let end = parse(self.line.as_bytes()).map_err(|_| changed())?;
            return Ok(Some(Part::End(end)));
        }
        let At::Page(page) = &mut self.at else {
            return Ok(None);
        };
        let cut = page.next.take().ok_or_else(changed)?;
        let list = cut.list(&self.line);
        Ok(Some(match &page.table {
            Some((table, columns)) => Part::Rows {
                table,
                columns,
                rows: list,
            },
            None => Part::Kv(list),
        }))
    }

    /// What [`Parts::next`] will hand over.
    pub(super) fn ahead(&mut self) -> Result<Option<Ahead>, Failed> {
        self.advance()?;
        Ok(match &self.at {
            At::Object => Some(Ahead::Object),
            At::End => Some(Ahead::End),
            At::Page(page) => page.next.as_ref().map(|cut| Ahead::List {
                bytes: cut.elements.len(),
                weight: cut.count * (MAX_PAGE / page.most),
            }),
            At::Nothing | At::Ended => None,
        })
    }

    /// Reads on until there is something to hand over.
    fn advance(&mut self) -> Result<(), Failed> {
        loop {
            match &mut self.at {
                At::Object | At::End | At::Ended => return Ok(()),
                At::Page(page) if page.next.is_some() => return Ok(()),
                At::Page(page) if !page.rest.is_empty() => {
                    page.next = Some(page.cut(&self.line)?);
                    return Ok(());
                }
                At::Page(_) | At::Nothing => {}
            }
            self.read()?;
            self.at = match kind(self.line.as_bytes()) {
                Some(Kind::Object) => At::Object,
                Some(Kind::ObjectEnd) => At::End,
                Some(Kind::Rows) if !self.rows => At::Nothing,
                Some(Kind::Rows) => {
                    let line = RowsLine::read(&self.line).map_err(|_| changed())?;
                    At::Page(Page {
                        most: self.batch(&line.table),
                        rest: elements(&self.line, line.rows),
                        table: Some((line.table, line.columns.get().into())),
                        next: None,
                    })
                }
                Some(Kind::Kv) => {
                    let line = KvLine::read(&self.line).map_err(|_| changed())?;
                    At::Page(Page {
                        most: MAX_PAGE,
                        rest: elements(&self.line, line.entries),
                        table: None,
                        next: None,
                    })
                }
                _ => return Err(changed()),
            };
        }
    }

    /// The most rows of `table` to write at once. Each can change a page in every index that is
    /// there already.
    fn batch(&self, table: &str) -> usize {
        if self.early.iter().any(|name| name == table) {
            (MAX_PAGE / (1 + self.object.indexes as usize)).max(MIN_ROWS)
        } else {
            MAX_PAGE
        }
    }

    fn read(&mut self) -> Result<(), Failed> {
        let mut line = std::mem::take(&mut self.line).into_bytes();
        if !read_line(&mut self.file, &mut line, MAX_LINE)? {
            return Err(changed());
        }
        self.line = String::from_utf8(line).map_err(|_| changed())?;
        Ok(())
    }
}

impl Page {
    /// Takes as many elements off the front as a part may have, and at least one.
    fn cut(&mut self, line: &str) -> Result<Cut, Failed> {
        let Range { start, end } = self.rest;
        let (mut at, mut last, mut count) = (start, start, 0);
        while at < end && count < self.most {
            let element = if count == 0 { at } else { at + 1 };
            let mut values =
                serde_json::Deserializer::from_str(&line[element..end]).into_iter::<IgnoredAny>();
            if !matches!(values.next(), Some(Ok(_))) {
                return Err(changed());
            }
            let next = element + values.byte_offset();
            if count > 0 && next - start + 2 > MAX_BYTES {
                break;
            }
            (at, last, count) = (next, element, count + 1);
        }
        self.rest.start = if at < end { at + 1 } else { end };
        Ok(Cut {
            elements: start..at,
            last,
            count,
        })
    }
}

impl Cut {
    fn list(self, line: &str) -> List<'_> {
        let elements = &line[self.elements.clone()];
        let mut digest = Sha256::new();
        for text in ["[", elements, "]"] {
            digest.update(text);
        }
        List {
            elements,
            count: self.count,
            last: &line[self.last..self.elements.end],
            sha256: hex(&digest.finalize()),
        }
    }
}

/// Where in `line` the elements of `list` are, which was read from it.
fn elements(line: &str, list: &RawValue) -> Range<usize> {
    let list = list.get();
    let start = list.as_ptr() as usize - line.as_ptr() as usize;
    start + 1..start + list.len() - 1
}

fn changed() -> Failed {
    let reason = "the file changed after it was checked";
    Failed::Read(io::Error::new(io::ErrorKind::InvalidData, reason))
}

#[cfg(test)]
mod tests;
