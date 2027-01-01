//! The requests that write a checked file's objects: lines of JSON for `/rehearse` and `/write` of
//! the copier, as `config/copier/write.js` takes them. Whoever sends them adds nothing.
//!
//! A request holds at most one batch, 2 MiB and 10,000 rows or keys, but for a single element that
//! is larger, and the object's schema. An object that fits in one is written in a single
//! transaction, and so never shows the import's mark.

use std::collections::HashSet;
use std::io::{self, BufRead, Seek};

use serde::de::IgnoredAny;
use serde_json::{json, value::RawValue};
use sha2::{Digest as _, Sha256};

use super::check::{Failed, MAX_PAGE, Object};
use super::parts::{Ahead, MAX_BYTES, Part, Parts};

/// Of one import, whose objects are first all rehearsed and then written.
pub struct Steps {
    import: String,
    external: u64,
    /// The digests of what was rehearsed.
    rehearsed: HashSet<[u8; 32]>,
}

/// The requests of one object, each to be sent once the one before was answered.
pub struct Requests<'a, R> {
    object: &'a Object,
    parts: Parts<'a, R>,
    steps: &'a mut Steps,
    rehearses: bool,
    schema: String,
    sequence: String,
    early: Vec<String>,
    /// The last key handed over, as JSON.
    after: String,
}

impl Steps {
    /// `import` is the mark of an object that is being written, and `external` the most text of one
    /// with external-content FTS5 ([`external`](super::memory::external)).
    pub fn new(import: &str, external: u64) -> Self {
        Self {
            import: import.into(),
            external,
            rehearsed: HashSet::new(),
        }
    }

    /// What `/write/<id>` takes to write `object`, which must be empty.
    pub fn write<'a, R: BufRead + Seek>(
        &'a mut self,
        object: &'a Object,
        file: R,
    ) -> io::Result<Requests<'a, R>> {
        Ok(self.requests(object, object.parts(file)?, false))
    }

    /// What `/rehearse` takes to try all of `object` but its rows: its schema, unless that of an
    /// earlier object was the same, and its keys. There may be nothing to try.
    pub fn rehearse<'a, R: BufRead + Seek>(
        &'a mut self,
        object: &'a Object,
        file: R,
    ) -> io::Result<Requests<'a, R>> {
        let parts = object.parts(file)?.without_rows();
        Ok(self.requests(object, parts, true))
    }

    fn requests<'a, R>(
        &'a mut self,
        object: &'a Object,
        parts: Parts<'a, R>,
        rehearses: bool,
    ) -> Requests<'a, R> {
        Requests {
            object,
            parts,
            steps: self,
            rehearses,
            schema: String::new(),
            sequence: String::new(),
            early: Vec::new(),
            after: "null".into(),
        }
    }

    /// Whether the copier hasn't tried the like of this object's schema yet.
    fn is_new(&mut self, object: &Object, schema: &str, sequence: &str) -> Result<bool, Failed> {
        // A counter fails by its table, and never by its value.
        let counters: Vec<(&RawValue, IgnoredAny)> =
            serde_json::from_str(sequence).map_err(io::Error::from)?;
        let mut digest = Sha256::new_with_prefix(schema);
        for (table, _) in counters {
            digest.update(table.get());
        }
        let new = self.rehearsed.insert(digest.finalize().into());
        // Each object that may be too large for its FTS5 tables is to be named.
        Ok(new || object.text > self.external)
    }
}

impl<R: BufRead> Requests<'_, R> {
    /// The body of the next request, or `None` after the last.
    pub fn next(&mut self) -> Result<Option<Vec<u8>>, Failed> {
        let mut body = String::new();
        // Whether the request holds all of the object so far, and how full it is.
        let (mut whole, mut weight) = (false, 0);
        while let Some(ahead) = self.parts.ahead()? {
            let (bytes, more) = match ahead {
                Ahead::Object => (0, 0),
                Ahead::List { bytes, weight } => (bytes, weight),
                // With rows, building the indexes would be too much for one transaction.
                Ahead::End if whole || self.rehearses => {
                    (self.schema.len() + self.sequence.len(), 0)
                }
                Ahead::End => (MAX_BYTES, 0),
            };
            let full = body.len() + bytes > MAX_BYTES || weight + more > MAX_PAGE;
            if full && !body.is_empty() {
                break;
            }
            weight += more;
            match self.parts.next()? {
                Some(Part::Object {
                    schema,
                    sequence,
                    early,
                }) => {
                    self.early = early.to_vec();
                    whole = true;
                    (self.schema, self.sequence) = (schema.into(), sequence.into());
                    if !self.rehearses {
                        body += &self.begin();
                    } else if self.steps.is_new(self.object, schema, sequence)? {
                        body += &self.begin();
                        body += &self.finish(0, 0, None);
                    }
                }
                Some(Part::Rows {
                    table,
                    columns,
                    rows,
                }) => {
                    for text in [
                        r#"{"step":"rows","table":"#,
                        &json!(table).to_string(),
                        r#","columns":"#,
                        columns,
                        r#","rows":["#,
                        rows.elements,
                        r#"],"sha256":""#,
                        &rows.sha256,
                        "\"}\n",
                    ] {
                        body += text;
                    }
                }
                Some(Part::Kv(entries)) => {
                    for text in [
                        r#"{"step":"kv","after":"#,
                        &self.after,
                        r#","entries":["#,
                        entries.elements,
                        r#"],"sha256":""#,
                        &entries.sha256,
                        "\"}\n",
                    ] {
                        body += text;
                    }
                    let (key, _): (&RawValue, IgnoredAny) =
                        serde_json::from_str(entries.last).map_err(io::Error::from)?;
                    self.after = key.get().into();
                }
                Some(Part::End(_)) if !self.rehearses => {
                    let Object {
                        rows, keys, alarm, ..
                    } = *self.object;
                    body += &self.finish(rows, keys, alarm);
                }
                Some(Part::End(_)) | None => {}
            }
        }
        Ok((!body.is_empty()).then(|| body.into_bytes()))
    }

    fn begin(&self) -> String {
        let text = self.object.text;
        format!(
            "{{\"step\":\"begin\",\"import\":{},\"schema\":{},\"early\":{},\"text\":{text},\
             \"external\":{}}}\n",
            json!(self.steps.import),
            self.schema,
            json!(self.early),
            self.steps.external
        )
    }

    fn finish(&self, rows: u64, keys: u64, alarm: Option<i64>) -> String {
        format!(
            "{{\"step\":\"finish\",\"schema\":{},\"sequence\":{},\"rows\":{rows},\"keys\":{keys},\
             \"alarm\":{}}}\n",
            self.schema,
            self.sequence,
            json!(alarm)
        )
    }
}

#[cfg(test)]
mod tests;
