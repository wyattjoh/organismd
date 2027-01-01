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

/// The most bytes of a list in a part, unless a single element is larger.
const MAX_BYTES: usize = 8 << 20;
/// The fewest rows that a part may be held to for its table's indexes.
const MIN_ROWS: usize = 500;

/// A part of an object, in the order an import writes them.
#[derive(Debug)]
pub enum Part<'a> {
    /// Its schema and its counters, each the exact text of the list.
    Object {
        schema: &'a str,
        sequence: &'a str,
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
    /// The digest of `[elements]`.
    pub sha256: String,
}

/// Reads one object, a line at a time.
pub struct Parts<'o, R> {
    object: &'o Object,
    file: R,
    line: String,
    page: Option<Page>,
    ended: bool,
}

/// The page that [`Parts::line`] holds.
struct Page {
    /// The table and the text of its columns, or `None` for keys.
    table: Option<(String, String)>,
    /// Where in the line the elements are that weren't handed over.
    rest: Range<usize>,
    /// The most elements of a part.
    most: usize,
}

impl Object {
    /// Reads the object from `file`, in which [`check`](super::check::check) found it.
    pub fn parts<R: BufRead + Seek>(&self, mut file: R) -> io::Result<Parts<'_, R>> {
        file.seek(SeekFrom::Start(self.offset))?;
        Ok(Parts {
            object: self,
            file,
            line: String::new(),
            page: None,
            ended: false,
        })
    }

    /// The most rows of `table` to write at once. Each can change a page in every index that is
    /// there already.
    fn batch(&self, table: &str) -> usize {
        if self.large.iter().any(|name| **name == *table) {
            (MAX_PAGE / (1 + self.indexes as usize)).max(MIN_ROWS)
        } else {
            MAX_PAGE
        }
    }
}

impl<R: BufRead> Parts<'_, R> {
    /// The next part, or `None` after [`Part::End`].
    pub fn next(&mut self) -> Result<Option<Part<'_>>, Failed> {
        if self.ended {
            return Ok(None);
        }
        if self.page.as_ref().is_none_or(|page| page.rest.is_empty()) {
            self.page = None;
            self.read()?;
            match kind(self.line.as_bytes()) {
                Some(Kind::Object) => {
                    let line: ObjectLine<'_> = reread(&self.line)?;
                    return Ok(Some(Part::Object {
                        schema: line.schema.get(),
                        sequence: line.sequence.get(),
                    }));
                }
                Some(Kind::ObjectEnd) => {
                    self.ended = true;
                    let end = parse(self.line.as_bytes()).map_err(|_| changed())?;
                    return Ok(Some(Part::End(end)));
                }
                Some(Kind::Rows) => {
                    let line: RowsLine<'_> = reread(&self.line)?;
                    self.page = Some(Page {
                        most: self.object.batch(&line.table),
                        rest: elements(&self.line, line.rows),
                        table: Some((line.table.into(), line.columns.get().into())),
                    });
                }
                Some(Kind::Kv) => {
                    let line: KvLine<'_> = reread(&self.line)?;
                    self.page = Some(Page {
                        most: MAX_PAGE,
                        rest: elements(&self.line, line.entries),
                        table: None,
                    });
                }
                _ => return Err(changed()),
            }
        }
        let page = self.page.as_mut().ok_or_else(changed)?;
        let list = page.cut(&self.line)?;
        Ok(Some(match &page.table {
            Some((table, columns)) => Part::Rows {
                table,
                columns,
                rows: list,
            },
            None => Part::Kv(list),
        }))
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
    fn cut<'a>(&mut self, line: &'a str) -> Result<List<'a>, Failed> {
        let Range { start, end } = self.rest;
        let (mut at, mut count) = (start, 0);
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
            (at, count) = (next, count + 1);
        }
        self.rest.start = if at < end { at + 1 } else { end };
        let elements = &line[start..at];
        let mut digest = Sha256::new();
        for text in ["[", elements, "]"] {
            digest.update(text);
        }
        Ok(List {
            elements,
            count,
            sha256: hex(&digest.finalize()),
        })
    }
}

/// Where in `line` the elements of `list` are, which was read from it.
fn elements(line: &str, list: &RawValue) -> Range<usize> {
    let list = list.get();
    let start = list.as_ptr() as usize - line.as_ptr() as usize;
    start + 1..start + list.len() - 1
}

fn reread<'a, T: serde::Deserialize<'a>>(line: &'a str) -> Result<T, Failed> {
    serde_json::from_str(line).map_err(|_| changed())
}

fn changed() -> Failed {
    let reason = "the file changed after it was checked";
    Failed::Read(io::Error::new(io::ErrorKind::InvalidData, reason))
}

#[cfg(test)]
mod tests;
