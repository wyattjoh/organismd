//! Files made by hand, for tests: with the digests and counts an export would give them.

use serde_json::{Value, json};

use super::check::Object;
use super::ids::{Id, Ids};
use super::{FORMAT, Header, ObjectEnd, Tally, line};
use crate::token::sha256_hex;

/// Of the class `Room` of App `shop`.
pub const KEY: &str = "cells:v1:4:shop:Room";

/// An object of the file.
pub struct Made {
    pub id: Id,
    schema: Value,
    sequence: Value,
    pages: String,
    end: ObjectEnd,
    text: u64,
}

impl Made {
    pub fn new(name: &str, schema: Value) -> Self {
        let id = Ids::new(KEY).of_name(name);
        Self {
            id,
            schema,
            sequence: json!([]),
            pages: String::new(),
            end: ObjectEnd {
                id: id.to_string(),
                rows: 0,
                keys: 0,
                alarm: None,
            },
            text: 0,
        }
    }

    pub fn sequence(mut self, sequence: Value) -> Self {
        self.sequence = sequence;
        self
    }

    /// Adds pages of a table, in the order of its key.
    pub fn rows(mut self, table: &str, columns: &[&str], rows: &[Value]) -> Self {
        for page in rows.chunks(10_000) {
            let list = json!(page).to_string();
            self.pages += &format!(
                "{{\"kind\":\"rows\",\"table\":{},\"columns\":{},\"rows\":{list},\"sha256\":\"{}\"}}\n",
                json!(table),
                json!(columns),
                sha256_hex(list.as_bytes())
            );
            self.end.rows += page.len() as u64;
            self.text += list.len() as u64;
        }
        self
    }

    /// Adds a page of keys, in order, each with the text of its value.
    pub fn kv(mut self, entries: &[(&str, &str)]) -> Self {
        let list: Vec<_> = (entries.iter())
            .map(|(key, value)| format!("[{},{value}]", json!(key)))
            .collect();
        let list = format!("[{}]", list.join(","));
        self.pages += &format!(
            "{{\"kind\":\"kv\",\"entries\":{list},\"sha256\":\"{}\"}}\n",
            sha256_hex(list.as_bytes())
        );
        self.end.keys += entries.len() as u64;
        self
    }

    fn lines(&self) -> String {
        format!(
            "{{\"kind\":\"object\",\"id\":\"{}\",\"schema\":{},\"sequence\":{}}}\n{}{}",
            self.id,
            self.schema,
            self.sequence,
            self.pages,
            String::from_utf8(line(&self.end).unwrap()).unwrap()
        )
    }

    /// The object alone, as if a check had let it pass, and the file it is in.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn unchecked(&self) -> (Object, Vec<u8>) {
        let file = self.lines().into_bytes();
        let object = Object {
            id: self.id,
            offset: 0,
            bytes: file.len() as u64,
            rows: self.end.rows,
            keys: self.end.keys,
            alarm: self.end.alarm,
            text: self.text,
            indexes: 0,
            large: Box::default(),
        };
        (object, file)
    }
}

/// A whole file of a class with SQLite.
pub fn file(objects: &[Made]) -> Vec<u8> {
    let objects: Vec<_> = (objects.iter())
        .map(|made| (made.lines(), made.end.clone()))
        .collect();
    sealed(&objects)
}

/// The same of objects' lines, each with what its last one says.
pub fn sealed(objects: &[(String, ObjectEnd)]) -> Vec<u8> {
    let header = Header {
        format: FORMAT,
        class: "Room".into(),
        unique_key: KEY.into(),
        sqlite: true,
        compatibility_date: "2026-09-01".into(),
        compatibility_flags: vec![],
        workerd: "1.20261229.1".into(),
        objects: objects.len() as u64,
    };
    let mut file = line(&header).unwrap();
    let mut tally = Tally::default();
    for (lines, end) in objects {
        file.extend(lines.bytes());
        tally.object(end);
    }
    tally.bytes(&file);
    file.extend(line(&tally.end()).unwrap());
    file
}
