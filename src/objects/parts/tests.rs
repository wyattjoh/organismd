use std::io::Cursor;

use serde_json::{Value, json};

use super::*;
use crate::objects::check::check;
use crate::objects::ids::Ids;
use crate::objects::{End, FORMAT, Header, Tally, line};
use crate::token::sha256_hex;

const ROOM: &str = include_str!("../fixtures/room.ndjson");

/// An object's parts, each list as its elements' text and count.
#[derive(Debug, Default)]
struct Read {
    schema: String,
    sequence: String,
    rows: Vec<(String, String, String, usize)>,
    keys: Vec<(String, usize)>,
    end: Option<ObjectEnd>,
}

fn read(object: &Object, file: &[u8]) -> Read {
    let mut parts = object.parts(Cursor::new(file)).unwrap();
    let mut read = Read::default();
    let list = |list: &List<'_>| {
        let text = format!("[{}]", list.elements);
        assert_eq!(sha256_hex(text.as_bytes()), list.sha256);
        let elements: Vec<&RawValue> = serde_json::from_str(&text).unwrap();
        assert_eq!(elements.len(), list.count);
        assert_eq!(elements.last().unwrap().get(), list.last);
        assert!(list.count == 1 || text.len() <= MAX_BYTES, "{}", text.len());
        (list.elements.to_owned(), list.count)
    };
    while let Some(part) = parts.next().unwrap() {
        assert!(read.end.is_none());
        match part {
            Part::Object { schema, sequence } => {
                (read.schema, read.sequence) = (schema.into(), sequence.into());
            }
            Part::Rows {
                table,
                columns,
                rows,
            } => {
                let (rows, count) = list(&rows);
                read.rows.push((table.into(), columns.into(), rows, count));
            }
            Part::Kv(entries) => read.keys.push(list(&entries)),
            Part::End(end) => read.end = Some(end),
        }
    }
    assert!(parts.next().unwrap().is_none());
    read
}

#[test]
fn what_the_copier_wrote_reads_the_same_again() {
    let checked = check(ROOM.as_bytes()).unwrap();
    // In any order, since each object has its offset.
    for object in checked.objects.iter().rev() {
        let read = read(object, ROOM.as_bytes());
        let lines = &ROOM[object.offset as usize..][..object.bytes as usize];
        let mut again = format!(
            "{{\"kind\":\"object\",\"id\":\"{}\",\"schema\":{},\"sequence\":{}}}\n",
            object.id, read.schema, read.sequence
        );
        for (table, columns, rows, _) in &read.rows {
            let (table, sha256) = (json!(table), sha256_hex(format!("[{rows}]").as_bytes()));
            again += &format!(
                "{{\"kind\":\"rows\",\"table\":{table},\"columns\":{columns},\"rows\":[{rows}],\
                 \"sha256\":\"{sha256}\"}}\n"
            );
        }
        for (entries, _) in &read.keys {
            let sha256 = sha256_hex(format!("[{entries}]").as_bytes());
            again +=
                &format!("{{\"kind\":\"kv\",\"entries\":[{entries}],\"sha256\":\"{sha256}\"}}\n");
        }
        again += std::str::from_utf8(&line(&read.end.unwrap()).unwrap()).unwrap();
        assert_eq!(again, lines);
    }
}

/// A file of one object with a page of `rows` and one of `entries`.
fn file(rows: &Value, entries: &Value) -> Vec<u8> {
    let key = "cells:v1:4:shop:Room";
    let id = Ids::new(key).of_name("a").to_string();
    let header = Header {
        format: FORMAT,
        class: "Room".into(),
        unique_key: key.into(),
        sqlite: true,
        compatibility_date: "2026-03-01".into(),
        compatibility_flags: vec![],
        workerd: "1.20261229.1".into(),
        objects: 1,
    };
    let schema = json!([{"type": "table", "name": "t", "sql": "CREATE TABLE t(x)"}]);
    let digest = |list: &Value| sha256_hex(list.to_string().as_bytes());
    let end = ObjectEnd {
        id: id.clone(),
        rows: rows.as_array().unwrap().len() as u64,
        keys: entries.as_array().unwrap().len() as u64,
        alarm: None,
    };
    let mut file = line(&header).unwrap();
    file.extend(
        format!(
            "{{\"kind\":\"object\",\"id\":\"{id}\",\"schema\":{schema},\"sequence\":[]}}\n\
             {{\"kind\":\"rows\",\"table\":\"t\",\"columns\":[\"x\"],\"rows\":{rows},\
             \"sha256\":\"{}\"}}\n\
             {{\"kind\":\"kv\",\"entries\":{entries},\"sha256\":\"{}\"}}\n",
            digest(rows),
            digest(entries)
        )
        .bytes(),
    );
    file.extend(line(&end).unwrap());
    let mut tally = Tally::default();
    tally.bytes(&file);
    tally.object(&end);
    let end: End = tally.end();
    file.extend(line(&end).unwrap());
    file
}

/// The text of a list without its brackets.
fn listed(list: &Value) -> String {
    let text = list.to_string();
    text[1..text.len() - 1].to_owned()
}

#[test]
fn a_page_is_cut_between_elements() {
    // Seven bytes each time.
    let text = |bytes: usize| json!([["text", "é],[\"".repeat(bytes / 7)]]);
    let eighth = MAX_BYTES / 8;
    // A row over the limit goes alone, wherever it stands.
    let sizes = [3, 3, 3, 9, 1, 9, 9, 1, 1];
    let rows: Value = sizes.iter().map(|size| text(size * eighth)).collect();
    let entries: Value = ["a", "b", "c"]
        .iter()
        .map(|key| json!([key, {"v": 1, "root": "x".repeat(5 * eighth), "nodes": []}]))
        .collect();
    let file = file(&rows, &entries);
    let checked = check(&*file).unwrap();
    let read = read(&checked.objects[0], &file);
    let counts: Vec<_> = read.rows.iter().map(|(.., count)| *count).collect();
    assert_eq!(counts, [2, 1, 1, 1, 1, 1, 2]);
    let joined: Vec<_> = read.rows.iter().map(|(_, _, rows, _)| &**rows).collect();
    assert!(joined.join(",") == listed(&rows));
    let counts: Vec<_> = read.keys.iter().map(|(_, count)| *count).collect();
    assert_eq!(counts, [1, 1, 1]);
    let joined: Vec<_> = read.keys.iter().map(|(entries, _)| &**entries).collect();
    assert!(joined.join(",") == listed(&entries));
}

#[test]
fn a_part_of_exactly_the_limit_is_whole() {
    // Two rows and what stands around them: `[["text","…"]]` each, a comma and the brackets.
    let row = |length: usize| json!([["text", "x".repeat(length - 13)]]);
    assert_eq!(row(20).to_string().len(), 20);
    for (more, counts) in [(0, vec![2]), (1, vec![1, 1])] {
        let half = (MAX_BYTES - 3) / 2;
        let rows = json!([row(half), row(MAX_BYTES - 3 - half + more)]);
        assert_eq!(rows.to_string().len(), MAX_BYTES + more);
        let file = file(&rows, &json!([["a", {}]]));
        let read = read(&check(&*file).unwrap().objects[0], &file);
        let found: Vec<_> = read.rows.iter().map(|(.., count)| *count).collect();
        assert_eq!(found, counts);
    }
}

#[test]
fn rows_of_a_table_with_early_indexes_come_in_smaller_parts() {
    let rows: Value = (0..10_000).map(|_| json!([null])).collect();
    let entries: Value = (0..10_000)
        .map(|key| json!([format!("{key:05}"), {}]))
        .collect();
    let file = file(&rows, &entries);
    let mut object = check(&*file).unwrap().objects.remove(0);
    for (large, indexes, most) in [
        (false, 3, 10_000),
        (true, 0, 10_000),
        (true, 3, 2500),
        (true, 19, 500),
        (true, 40, 500),
    ] {
        object.large = large.then(|| "t".into()).into_iter().collect();
        object.indexes = indexes;
        let read = read(&object, &file);
        assert_eq!(read.rows.len(), 10_000 / most, "{large} {indexes}");
        assert!(read.rows.iter().all(|(.., count)| *count == most));
        assert_eq!(read.keys.len(), 1);
    }
}

#[test]
fn a_file_that_changed_since_is_an_error() {
    let object = &check(ROOM.as_bytes()).unwrap().objects[0];
    let end = (object.offset + object.bytes) as usize;
    for file in [
        &ROOM[..end - 200],
        &ROOM[..object.offset as usize],
        &ROOM[1..],
    ] {
        let mut parts = object.parts(Cursor::new(file)).unwrap();
        let failed = loop {
            match parts.next() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("read whole"),
                Err(error) => break error,
            }
        };
        assert!(!failed.to_string().is_empty());
    }
}
