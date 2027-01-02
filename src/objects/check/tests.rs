#[cfg(target_os = "linux")]
use std::io::{BufReader, Read};

use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use sha2::{Digest as _, Sha256};

use super::*;
use crate::objects::line;

const KEY: &str = "cells:v1:4:shop:Room";
/// What the copier wrote on workerd 1.20261229.1 for objects of the App in
/// `workerd/launcher/tests/copier.js`, with a header and an end as organismd writes them.
const ROOM: &str = include_str!("../fixtures/room.ndjson");
const PLAIN: &str = include_str!("../fixtures/plain.ndjson");

fn id(name: &str) -> String {
    Ids::new(KEY).of_name(name).to_string()
}

/// A line, which starts with its kind; `json!` would sort that among the fields.
fn kinded(kind: &str, fields: Value) -> String {
    let fields = fields.to_string();
    let comma = if fields == "{}" { "" } else { "," };
    format!("{{\"kind\":\"{kind}\"{comma}{}", &fields[1..])
}

fn page(head: &str, field: &str, list: &str) -> String {
    let sha256 = sha256_hex(list.as_bytes());
    let head = &head[..head.len() - 1];
    format!("{head},\"{field}\":{list},\"sha256\":\"{sha256}\"}}")
}

/// The object `name`'s first line.
fn object(name: &str, schema: Value) -> String {
    let fields = json!({"id": id(name), "schema": schema, "sequence": []});
    kinded("object", fields)
}

fn table(name: &str) -> Value {
    json!({"type": "table", "name": name, "sql": format!("CREATE TABLE {name}(x)")})
}

fn rows(table: &str, rows: Value) -> String {
    of_columns(table, json!(["_rowid_", "x"]), &rows.to_string())
}

fn of_columns(table: &str, columns: Value, rows: &str) -> String {
    let head = kinded("rows", json!({"table": table, "columns": columns}));
    page(&head, "rows", rows)
}

fn row(rowid: u32) -> Value {
    json!([["integer", rowid.to_string()], ["text", "é"]])
}

fn kv(keys: &[&str]) -> String {
    let value = json!({"v": 1, "root": "x", "nodes": []});
    let entries: Vec<_> = keys.iter().map(|key| json!([key, value])).collect();
    page(
        &kinded("kv", json!({})),
        "entries",
        &json!(entries).to_string(),
    )
}

fn ended(name: &str, rows: u64, keys: u64, alarm: Option<i64>) -> String {
    let id = id(name);
    let end = ObjectEnd {
        id,
        rows,
        keys,
        alarm,
    };
    serde_json::to_string(&end).unwrap()
}

/// Two objects, without the file's header and end.
fn lines() -> Vec<String> {
    vec![
        object("a", json!([table("t"), table("u")])),
        rows("t", json!([row(1), row(2)])),
        rows("t", json!([row(3)])),
        rows("u", json!([row(1)])),
        kv(&["a", "b"]),
        kv(&["c"]),
        ended("a", 4, 3, Some(1_767_225_600_000)),
        object("b", json!([table("t")])),
        rows("t", json!([row(1)])),
        kv(&["a"]),
        ended("b", 1, 1, None),
    ]
}

fn header(objects: u64) -> Header {
    Header {
        format: FORMAT,
        class: "Room".into(),
        unique_key: KEY.into(),
        sqlite: true,
        compatibility_date: "2026-03-01".into(),
        compatibility_flags: vec!["nodejs_compat".into()],
        workerd: "1.20261229.1".into(),
        objects,
    }
}

/// A file of `lines`, whose header and end fit them: only someone who means to can have made it.
fn sealed(lines: &[String]) -> Vec<u8> {
    sealed_under(&header(ends(lines).count() as u64), lines)
}

fn ends(lines: &[String]) -> impl Iterator<Item = ObjectEnd> {
    lines
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
}

fn sealed_under(header: &Header, lines: &[String]) -> Vec<u8> {
    let mut file = line(header).unwrap();
    for line in lines {
        file.extend(line.bytes());
        file.push(b'\n');
    }
    let mut tally = Tally::default();
    tally.bytes(&file);
    ends(lines).for_each(|end| tally.object(&end));
    file.extend(line(&tally.end()).unwrap());
    file
}

fn refusal(file: &[u8]) -> String {
    match check(file) {
        Err(Failed::Refused(reason)) => reason,
        other => panic!("{other:?}: {}", String::from_utf8_lossy(file)),
    }
}

/// Checks that a sealed file of `lines` is refused for `reason`.
fn refused(lines: &[String], reason: &str) {
    let found = refusal(&sealed(lines));
    assert!(found.contains(reason), "{reason:?} isn't in {found:?}");
}

#[test]
fn what_the_copier_wrote_passes() {
    let room = check(ROOM.as_bytes()).unwrap();
    assert_eq!((room.end.objects, room.end.rows, room.end.keys), (4, 34, 6));
    let counts: Vec<_> = (room.objects.iter())
        .map(|object| (object.rows, object.keys, object.alarm, object.indexes))
        .collect();
    let future = Some(4_102_444_800_000);
    assert_eq!(
        counts,
        [
            (15, 0, None, 0),
            (19, 0, None, 1),
            (0, 6, None, 0),
            (0, 0, future, 0)
        ]
    );
    for object in &room.objects {
        let lines = &ROOM[object.offset as usize..][..object.bytes as usize];
        let start = format!("{{\"kind\":\"object\",\"id\":\"{}\"", object.id);
        assert!(lines.starts_with(&start), "{lines}");
        assert_eq!(lines.matches("\"kind\":\"objectEnd\"").count(), 1);
        assert!(lines.ends_with("}\n"));
        assert!(object.large.is_empty());
    }

    let plain = check(PLAIN.as_bytes()).unwrap();
    assert!(!plain.header.sqlite);
    assert_eq!((plain.end.objects, plain.end.keys), (1, 2));
}

#[test]
fn a_file_passes_with_its_lines_and_with_none() {
    let checked = check(&*sealed(&lines())).unwrap();
    let counts: Vec<_> = (checked.objects.iter())
        .map(|object| (object.id.to_string(), object.rows, object.keys))
        .collect();
    assert_eq!(counts, [(id("a"), 4, 3), (id("b"), 1, 1)]);
    assert_eq!(check(&*sealed(&[])).unwrap().objects, []);
}

#[test]
fn a_cut_file_is_refused() {
    let file = sealed(&lines());
    for length in 0..file.len() {
        refusal(&file[..length]);
    }
    let mut borders = 0;
    for (at, _) in ROOM.match_indices('\n') {
        if at + 1 < ROOM.len() {
            let reason = refusal(&ROOM.as_bytes()[..=at]);
            assert!(reason.contains("isn't the whole export"), "{reason}");
            borders += 1;
        }
        let reason = refusal(&ROOM.as_bytes()[..at]);
        assert!(reason.contains("the file's last line is cut"), "{reason}");
    }
    assert!(borders > 15, "{borders}");
}

#[test]
fn a_flipped_byte_anywhere_is_refused() {
    let file = sealed(&lines());
    for at in 0..file.len() {
        for bit in [1, 0x20, 0x80] {
            let mut file = file.clone();
            file[at] ^= bit;
            refusal(&file);
        }
    }
    let text = String::from_utf8(file).unwrap();
    for (from, to, reason) in [
        ("[\"integer\",\"3\"]", "[\"integer\",\"2\"]", "digest"),
        ("nodejs_compat", "nodejs_compas", "digest"),
        (
            "\"alarm\":1767225600000",
            "\"alarm\":1767225600001",
            "digest",
        ),
        ("\"rows\":5,", "\"rows\":4,", "but says 2, 4 and 4"),
    ] {
        let changed = text.replacen(from, to, 1);
        assert_ne!(changed, text);
        let found = refusal(changed.as_bytes());
        assert!(found.contains(reason), "{from}: {found}");
    }
}

#[test]
fn moved_pages_are_refused_even_in_a_sealed_file() {
    let swapped = |a, b| {
        let mut lines = lines();
        lines.swap(a, b);
        lines
    };
    // Neither line knows its place among its table's, so only the file's digest tells.
    let file = |lines: &[String]| String::from_utf8(sealed(lines)).unwrap();
    let (moved, whole) = (file(&swapped(1, 2)), file(&lines()));
    let end = |file: &str| file.rfind("{\"kind\":\"end\"").unwrap();
    let file = format!("{}{}", &moved[..end(&moved)], &whole[end(&whole)..]);
    assert!(refusal(file.as_bytes()).contains("don't match its digest"));

    refused(&swapped(2, 3), "table \"t\": its rows are out of order");
    refused(&swapped(4, 5), "key \"a\": it is twice or out of order");
    refused(&swapped(3, 4), "its rows come after the object's keys");
    // From one object into the other.
    refused(
        &swapped(3, 8),
        "table \"u\": it isn't in the object's schema",
    );
    refused(&swapped(6, 7), "its last line is missing");
    let mut lines = lines();
    let page = lines.remove(2);
    lines.insert(8, page);
    refused(&lines, &format!("object {}: it holds 3 rows", id("a")));
}

#[test]
fn an_object_twice_or_of_another_key_is_refused() {
    let mut twice = lines();
    twice.extend_from_within(7..);
    refused(&twice, &format!("object {} is in the file twice", id("b")));

    let of = |id: &str| {
        let fields = json!({"id": id, "schema": [], "sequence": []});
        vec![kinded("object", fields)]
    };
    let other = Ids::new("cells:v1:4:mail:Room").of_name("a").to_string();
    let reason = format!("object {other}: its ID doesn't belong to the class's key \"{KEY}\"");
    refused(&of(&other), "more objects than the 0");
    let found = refusal(&sealed_under(&header(1), &of(&other)));
    assert!(found.contains(&reason), "{found}");
    for other in [&id("a")[1..], &id("a").to_uppercase(), ""] {
        let found = refusal(&sealed_under(&header(1), &of(other)));
        assert!(found.contains("is no Durable Object ID"), "{found}");
    }
}

#[test]
fn wrong_counts_are_refused() {
    for (rows, keys) in [(3, 3), (5, 3), (4, 2), (4, 4)] {
        let mut lines = lines();
        lines[6] = ended("a", rows, keys, None);
        refused(&lines, "it holds 4 rows and 3 keys, but says");
    }
    let mut lines = lines();
    lines[6] = ended("b", 4, 3, None);
    refused(&lines, "it ends as object");
    let lines = self::lines();
    let found = refusal(&sealed_under(&header(3), &lines));
    assert!(found.contains("and 3 objects in its header"), "{found}");
    let found = refusal(&sealed_under(&header(1), &lines));
    assert!(found.contains("more objects than the 1"), "{found}");

    let file = String::from_utf8(sealed(&lines)).unwrap();
    for count in ["\"objects\":2,\"rows\"", "\"rows\":5", "\"keys\":4"] {
        let (start, end) = file.split_at(file.rfind(count).unwrap());
        let changed = end.replacen(['2', '5', '4'], "9", 1);
        let found = refusal(format!("{start}{changed}").as_bytes());
        assert!(found.contains("but says"), "{found}");
    }
}

#[test]
fn an_unknown_kind_format_or_field_is_refused() {
    for line in [
        "",
        "x",
        "{}",
        "{\"kind\":\"blob\"}",
        "{\"kind\": \"kv\"}",
        "{\"control\":\"progress\"}",
    ] {
        let mut lines = lines();
        lines.insert(3, line.into());
        let reason = format!("line 5: object {}: a line of an unknown kind", id("a"));
        refused(&lines, &reason);
    }
    let text = String::from_utf8(sealed(&lines())).unwrap();
    let mut file = text.clone().into_bytes();
    file[text.find('é').unwrap()] = 0xff;
    let reason = format!("line 3: object {}: it isn't UTF-8", id("a"));
    assert_eq!(refusal(&file), reason);
    let mut twice = lines();
    twice.insert(0, serde_json::to_string(&header(2)).unwrap());
    refused(&twice, "a second header");

    let other = Header {
        format: 2,
        ..header(2)
    };
    let found = refusal(&sealed_under(&other, &lines()));
    assert!(found.contains("the file has format 2"), "{found}");
    assert!(refusal(b"").contains("empty"));
    assert!(refusal(b"{\"kind\":\"end\"}\n").contains("isn't the header"));

    // Every kind of line, with a field more and with one less.
    for at in [0, 1, 4, 6] {
        let line = &lines()[at];
        let more = format!("{},\"more\":1}}", &line[..line.len() - 1]);
        let mut lines = lines();
        lines[at] = more;
        let found = refusal(&sealed_under(&header(2), &lines));
        assert!(found.contains("unknown field"), "{found}");
    }
    let twice = lines()[0].replace("\"sequence\"", "\"id\":1,\"sequence\"");
    let found = refusal(&sealed_under(&header(2), &[twice]));
    assert!(found.contains("its field \"id\" is there twice"), "{found}");
    let mut less = lines();
    less[10] = less[10].replace(",\"alarm\":null", "");
    let found = refusal(&sealed_under(&header(2), &less));
    assert!(found.contains("its field \"alarm\" is missing"), "{found}");
    let file = String::from_utf8(sealed(&lines())).unwrap();
    for (from, to) in [
        ("\"sqlite\":true", "\"sqlite\":true,\"more\":1"),
        (
            "\"objects\":2,\"rows\"",
            "\"more\":1,\"objects\":2,\"rows\"",
        ),
    ] {
        let found = refusal(file.replacen(from, to, 1).as_bytes());
        assert!(found.contains("unknown field \"more\""), "{found}");
    }
    let mut entry = table("t");
    entry["more"] = json!(1);
    let found = refusal(&sealed_under(&header(1), &[object("a", json!([entry]))]));
    assert!(found.contains("unknown field"), "{found}");
}

#[test]
fn nothing_may_follow_the_end() {
    for more in ["\n", " ", "x", "{\"kind\":\"end\"}\n"] {
        let mut file = sealed(&lines());
        file.extend(more.bytes());
        assert_eq!(refusal(&file), "it goes on after its end", "{more:?}");
    }
}

/// What a file says of an object with this schema alone, or `None` if it passes.
fn schema_refusal(schema: Value) -> Option<String> {
    let lines = [object("a", schema), ended("a", 0, 0, None)];
    match check(&*sealed(&lines)) {
        Ok(_) => None,
        Err(Failed::Refused(reason)) => Some(reason),
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn a_statement_that_sqlite_never_stores_is_refused() {
    let entry = |kind: &str, sql: &str| json!([{"type": kind, "name": "n", "sql": sql}]);
    for (kind, sql) in [
        ("table", "CREATE TABLE n(x)"),
        ("table", "CREATE VIRTUAL TABLE n USING fts5(x)"),
        ("index", "CREATE INDEX n ON t(x)"),
        ("index", "CREATE UNIQUE INDEX n ON t(x)"),
        ("view", "CREATE VIEW n AS SELECT 1"),
        (
            "trigger",
            "CREATE TRIGGER n AFTER DELETE ON t BEGIN SELECT 1; END",
        ),
    ] {
        assert_eq!(schema_refusal(entry(kind, sql)), None, "{sql}");
        for other in ["table", "index", "view", "trigger"] {
            if other != kind {
                let reason = schema_refusal(entry(other, sql)).unwrap();
                let expected = format!("{other} \"n\": its SQL isn't what SQLite stores");
                assert!(reason.contains(&expected), "{reason}");
            }
        }
    }
    for sql in [
        "",
        "create table n(x)",
        "CREATE  TABLE n(x)",
        " CREATE TABLE n(x)",
        "CREATE TEMP TABLE n(x)",
        "CREATE TABLE",
        "DROP TABLE n",
        "PRAGMA foreign_keys=ON",
    ] {
        assert!(schema_refusal(entry("table", sql)).is_some(), "{sql}");
    }
    // A list of the fields' values, which serde takes for the entry.
    let listed = schema_refusal(json!([["table", "n", "CREATE TABLE n(x)", null]])).unwrap();
    assert!(listed.contains("where an object should be"), "{listed}");
    for kind in ["", "Table", "pragma"] {
        let reason = schema_refusal(entry(kind, "CREATE TABLE n(x)")).unwrap();
        assert!(reason.contains("unknown type"), "{reason}");
    }
}

#[test]
fn a_reserved_or_repeated_name_is_refused() {
    for name in ["sqlite_x", "SQLite_x", "_cf_KV", "_CF_x", "sqlite_", "_cf_"] {
        let reason = schema_refusal(json!([table(name)])).unwrap();
        let expected = format!("table \"{name}\": its name is reserved");
        assert!(reason.contains(&expected), "{reason}");
    }
    for name in ["sqlite", "_cf", "x_cf_", "__x", "ſqlite_x", "sqliteé"] {
        assert_eq!(schema_refusal(json!([table(name)])), None, "{name}");
    }
    let twice = json!([table("Room"), table("rOOM")]);
    let reason = schema_refusal(twice).unwrap();
    assert!(
        reason.contains("table \"rOOM\": it is in the schema twice"),
        "{reason}"
    );
    let trigger = json!({"type": "trigger", "name": "t", "sql": "CREATE TRIGGER t"});
    assert_eq!(schema_refusal(json!([table("t"), trigger])), None);
    assert_eq!(schema_refusal(json!([table("Ä"), table("ä")])), None);
}

#[test]
fn the_reserved_key_is_refused() {
    let with = |key| vec![object("a", json!([])), kv(&[key]), ended("a", 0, 1, None)];
    refused(
        &with("__organismd_import"),
        "key \"__organismd_import\": organismd needs",
    );
    check(&*sealed(&with("__organismd_imports"))).unwrap();
}

#[test]
fn a_page_that_no_table_can_hold_is_refused() {
    let with = |page: String| {
        let schema = json!([table("t")]);
        vec![object("a", schema), page, ended("a", 1, 0, None)]
    };
    check(&*sealed(&with(rows("t", json!([row(1)]))))).unwrap();
    for (cells, reason) in [
        (json!([null]), "a row has 1 values for 2 columns"),
        (json!([null, null, null]), "over 2 values in a row"),
        (json!([null, 1]), "a value isn't a type and its text"),
        (json!([null, ["text"]]), "a value isn't a type and its text"),
        (json!([null, ["text", 1]]), "where a string should be"),
        (json!([null, ["date", "1"]]), "unknown type \"date\""),
        (
            json!([null, ["integer", "9223372036854775808"]]),
            "is no integer",
        ),
        (json!([null, ["integer", "+1"]]), "\"+1\" is no integer"),
        (json!([null, ["real", "nan"]]), "\"nan\" is no real"),
        (json!([null, ["blob", "AP8"]]), "\"AP8\" is no blob"),
        (json!([null, ["textBytes", "?"]]), "\"?\" is no textBytes"),
    ] {
        refused(&with(rows("t", json!([cells]))), reason);
    }
    refused(
        &with(rows("T", json!([row(1)]))),
        "table \"T\": it isn't in the object's schema",
    );
    refused(&with(rows("t", json!([]))), "a page is empty");
    refused(&with(rows("t", json!({}))), "where a list should be");
    let spaced = of_columns("t", json!(["_rowid_", "x"]), "[ [null,null]]");
    refused(&with(spaced), "spaces between its elements");
    let spaced = of_columns("t", json!(["_rowid_", "x"]), "[[null, null]]");
    refused(&with(spaced), "spaces between its elements");
    let spaced = rows("t", json!([row(1)])).replace("\"_rowid_\",", "\"_rowid_\", ");
    refused(&with(spaced), "spaces between its elements");
    let damaged = rows("t", json!([row(1)])).replace("é", "è");
    refused(&with(damaged), "a page is damaged");
    let none = of_columns("t", json!([]), "[[]]");
    refused(&with(none), "it has no columns");

    let other = of_columns("t", json!(["_rowid_", "y"]), "[[null,null]]");
    let mut lines = with(rows("t", json!([row(1)])));
    lines.insert(2, other);
    refused(&lines, "its columns change between two pages");

    for entries in [
        "[1]",
        "[[\"a\"]]",
        "[[\"a\",1]]",
        "[[1,{}]]",
        "[[\"a\",{},1]]",
    ] {
        let page = page(&kinded("kv", json!({})), "entries", entries);
        refusal(&sealed(&with(page)));
    }
}

#[test]
fn large_values_of_base64_are_read_whole() {
    for length in [0, 3071, 3072, 3073, 6144, 7000] {
        let text = BASE64.encode(vec![0xa5; length]);
        assert!(is_base64(&text), "{length}");
        for at in [0, text.len() / 2, text.len().saturating_sub(5)] {
            if length > 0 {
                let mut text = text.clone();
                text.replace_range(at..=at, "=");
                assert!(!is_base64(&text), "{length}: {at}");
            }
        }
    }
}

#[test]
fn a_class_without_sqlite_has_keys_only() {
    let plain = Header {
        sqlite: false,
        ..header(1)
    };
    let found = refusal(&sealed_under(&plain, &[object("a", json!([table("t")]))]));
    assert!(found.contains("its class has no SQLite"), "{found}");
}

#[test]
fn counters_settings_and_alarms_are_checked() {
    let with = |schema: Value, sequence: Value, alarm| {
        let fields = json!({"id": id("a"), "schema": schema, "sequence": sequence});
        sealed(&[kinded("object", fields), ended("a", 0, 0, alarm)])
    };
    let none = || json!([]);
    check(&*with(none(), json!([["t", "41"]]), Some(MAX_ALARM))).unwrap();
    check(&*with(none(), none(), Some(1))).unwrap();
    for alarm in [0, -1, MAX_ALARM + 1] {
        let found = refusal(&with(none(), none(), Some(alarm)));
        assert!(found.contains("which is no time"), "{found}");
    }
    for counter in [
        json!(["t"]),
        json!(["t", "x"]),
        json!(["t", null]),
        json!(1),
    ] {
        refusal(&with(none(), json!([counter]), None));
    }
    let spaced = with(none(), json!([["t", "1"]]), None);
    let spaced = String::from_utf8(spaced).unwrap();
    let spaced = spaced.replace("[\"t\",\"1\"]", "[\"t\", \"1\"]");
    assert!(refusal(spaced.as_bytes()).contains("a counter has spaces"));
    let set = |settings: Value| {
        let mut entry = table("t");
        entry["settings"] = settings;
        json!([entry])
    };
    let rank = json!(["rank", ["text", "bm25()"]]);
    check(&*with(set(json!([rank])), none(), None)).unwrap();
    for settings in [json!([["rank"]]), json!([["rank", "x"]]), json!({})] {
        refusal(&with(set(settings), none(), None));
    }
    let view = json!([{"type": "view", "name": "v", "sql": "CREATE VIEW v", "settings": []}]);
    let found = refusal(&with(view, none(), None));
    assert!(found.contains("only a table has settings"), "{found}");
}

#[test]
fn each_limit_holds_to_the_last() {
    // SQL.
    let sql = |length| {
        let mut sql = "CREATE TABLE t(x)".to_owned();
        sql.extend(std::iter::repeat_n(' ', length - sql.len()));
        json!([{"type": "table", "name": "t", "sql": sql}])
    };
    assert_eq!(schema_refusal(sql(100_000)), None);
    let reason = schema_refusal(sql(100_001)).unwrap();
    assert!(reason.contains("its SQL is over 100000 bytes"), "{reason}");

    let long = table(&"t".repeat(100_001));
    let reason = schema_refusal(json!([long])).unwrap();
    assert!(reason.contains("is over 100000 bytes"), "{reason}");

    // Rows and keys in a page.
    let of_rows = |count: u32| {
        let page = rows("t", (1..=count).map(row).collect());
        let end = ended("a", count.into(), 0, None);
        [object("a", json!([table("t")])), page, end]
    };
    check(&*sealed(&of_rows(10_000))).unwrap();
    refused(&of_rows(10_001), "over 10000 rows in a page");
    let of_keys = |count: u32| {
        let keys: Vec<_> = (0..count).map(|key| format!("{key:05}")).collect();
        let keys: Vec<_> = keys.iter().map(String::as_str).collect();
        let end = ended("a", 0, count.into(), None);
        [object("a", json!([])), kv(&keys), end]
    };
    check(&*sealed(&of_keys(10_000))).unwrap();
    refused(&of_keys(10_001), "over 10000 keys in a page");

    // Columns.
    let with_columns = |count: usize| {
        let columns = (0..count).map(|i| format!("c{i}")).collect();
        let row = json!([vec![Value::Null; count]]);
        let page = of_columns("t", columns, &row.to_string());
        [
            object("a", json!([table("t")])),
            page,
            ended("a", 1, 0, None),
        ]
    };
    check(&*sealed(&with_columns(101))).unwrap();
    refused(&with_columns(102), "over 101 columns");

    // Entries of a schema, counters and settings.
    let tables = |count: usize| (0..count).map(|i| table(&format!("t{i}"))).collect();
    assert_eq!(schema_refusal(tables(100_000)), None);
    let reason = schema_refusal(tables(100_001)).unwrap();
    assert!(
        reason.contains("over 100000 entries in a schema"),
        "{reason}"
    );
    let many = |count| serde_json::value::to_raw_value(&vec![("t", "1"); count]).unwrap();
    check_sequence(&many(100_000)).unwrap();
    assert!(check_sequence(&many(100_001)).unwrap_err().contains("over"));
    let many = |count| serde_json::value::to_raw_value(&vec![("t", ()); count]).unwrap();
    check_settings(&many(100)).unwrap();
    assert!(check_settings(&many(101)).unwrap_err().contains("over"));

    // Objects, as the header says them; more than that are refused anyway.
    let found = refusal(&sealed_under(&header(1_000_000), &[]));
    assert!(found.contains("but says"), "{found}");
    let found = refusal(&sealed_under(&header(1_000_001), &[]));
    assert!(found.contains("at most 1000000 can be imported"), "{found}");

    // The header, and the last lines.
    let flags = |length| Header {
        compatibility_flags: vec!["x".repeat(length)],
        ..header(0)
    };
    let length = MAX_HEADER - line(&flags(0)).unwrap().len();
    check(&*sealed_under(&flags(length), &[])).unwrap();
    let found = refusal(&sealed_under(&flags(length + 1), &[]));
    assert!(found.contains("the header is over 65536 bytes"), "{found}");
    let padded = |line: &str, length: usize| {
        let spaces = " ".repeat(length - line.len());
        format!("{}{spaces}}}", &line[..line.len() - 1])
    };
    let of_end = |length| {
        [
            object("a", json!([])),
            padded(&ended("a", 0, 0, None), length),
        ]
    };
    check(&*sealed(&of_end(4095))).unwrap();
    refused(&of_end(4096), "its last line is too long");
    let file = String::from_utf8(sealed(&[])).unwrap();
    let (header, end) = file.trim_end().split_once('\n').unwrap();
    let of_end = |length| format!("{header}\n{}\n", padded(end, length));
    check(of_end(4095).as_bytes()).unwrap();
    let found = refusal(of_end(4096).as_bytes());
    assert!(found.contains("the last line is too long"), "{found}");
}

#[test]
fn a_line_has_at_most_its_limit() {
    let mut line = Vec::new();
    let mut read = |text: &str| {
        let result = read_line(&mut text.as_bytes(), &mut line, 4);
        (result.map_err(|error| error.to_string()), line.len())
    };
    assert_eq!(read(""), (Ok(false), 0));
    assert_eq!(read("abc\nd"), (Ok(true), 4));
    let (result, length) = read("abcd\n");
    assert!(result.unwrap_err().contains("a line is over 4 bytes"));
    assert_eq!(length, 5);
    assert!(read("abc").0.unwrap_err().contains("cut"));
}

#[test]
fn the_largest_tables_get_their_indexes_first() {
    let tables = ["t", "u", "v", "w"];
    let sizes = [2, 9, 3, 9];
    let mut lines = vec![object("a", tables.iter().map(|name| table(name)).collect())];
    for (name, count) in tables.iter().zip(sizes) {
        // In pages of one row each.
        lines.extend((1..=count).map(|rowid| rows(name, json!([row(rowid)]))));
    }
    lines.push(ended("a", 23, 0, None));
    let file = sealed(&lines);
    let one = json!([row(1)]).to_string().len() as u64;
    for (late, large) in [
        (23, &[][..]),
        (22, &["u"]),
        (14, &["u"]),
        (13, &["u", "w"]),
        (5, &["u", "w"]),
        (4, &["u", "v", "w"]),
        (0, &["t", "u", "v", "w"]),
    ] {
        let checked = check_with(&*file, late * one).unwrap();
        let object = &checked.objects[0];
        let found = ObjectLine::read(&lines[0]).unwrap().large(&object.large);
        assert_eq!(found.unwrap(), large, "{late}");
        assert_eq!((object.text, checked.largest), (23 * one, one - 2));
    }
}

#[test]
fn the_largest_element_is_known() {
    let value = json!({"v": 1, "root": "x".repeat(1000), "nodes": []});
    let entries = json!([["a", value]]).to_string();
    let mut lines = lines();
    lines[9] = page(&kinded("kv", json!({})), "entries", &entries);
    let checked = check(&*sealed(&lines)).unwrap();
    assert_eq!(checked.largest, entries.len() as u64 - 2);
}

#[test]
fn a_table_whose_rows_no_statement_can_write_is_refused() {
    // Each name has two quotes, which are doubled, and stands in two of its own.
    let of = |length: usize| {
        let names: Vec<_> = (0..10)
            .map(|i| {
                let more = usize::from(i < length % 10);
                format!("{i}\"\"{}", "x".repeat(length / 10 + more))
            })
            .collect();
        let page = of_columns(
            "t",
            json!(names),
            &json!([vec![Value::Null; 10]]).to_string(),
        );
        [
            object("a", json!([table("t")])),
            page,
            ended("a", 1, 0, None),
        ]
    };
    let rest = "INSERT INTO \"t\"() VALUES ()".len() + 10 * (7 + 21);
    check(&*sealed(&of(MAX_SQL - rest))).unwrap();
    refused(
        &of(MAX_SQL - rest + 1),
        "table \"t\": its columns' names are too long",
    );
}

#[test]
fn a_refusal_shows_little_of_the_file_and_nothing_unprintable() {
    let long = "\u{1b}[31m\u{202e}\n\"".repeat(100_000);
    let mut files = vec![];
    for entry in [
        json!({"type": long, "name": "t", "sql": ""}),
        json!({"type": "table", "name": long, "sql": ""}),
        json!({"type": "table", "name": "t", "sql": "", long.as_str(): 1}),
        json!({"type": ["table"], "name": "t", "sql": ""}),
        json!(long),
    ] {
        files.push(sealed_under(&header(1), &[object("a", json!([entry]))]));
    }
    files.push(sealed_under(&header(1), &[object("a", json!(long))]));
    let id = kinded("object", json!({"id": long, "schema": [], "sequence": []}));
    files.push(sealed_under(&header(1), &[id]));
    let start = object("a", json!([table("t")]));
    for page in [
        rows(&long, json!([row(1)])),
        rows("t", json!([[null, [long, "x"]]])),
        rows("t", json!([[null, ["real", long]]])),
        rows("t", json!(long)),
        kv(&[&long, &long]),
    ] {
        files.push(sealed_under(&header(1), &[start.clone(), page]));
    }
    let other = Header {
        unique_key: long[..20_000].into(),
        ..header(1)
    };
    files.push(sealed_under(&other, &[start]));
    for file in files {
        let reason = refusal(&file);
        assert!(reason.chars().count() <= 1001, "{}", reason.len());
        assert!(!reason.contains(is_unprintable), "{reason:?}");
        assert!(reason.starts_with("line "), "{reason}");
    }
}

/// `pattern` again and again, and `last` after it, without holding them.
#[cfg(target_os = "linux")]
struct Repeated<'a> {
    pattern: &'a [u8],
    times: usize,
    at: usize,
}

#[cfg(target_os = "linux")]
impl Read for Repeated<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut written = 0;
        while written < buffer.len() && self.times > 0 {
            let part = &self.pattern[self.at..];
            let length = part.len().min(buffer.len() - written);
            buffer[written..written + length].copy_from_slice(&part[..length]);
            written += length;
            self.at += length;
            if self.at == self.pattern.len() {
                (self.at, self.times) = (0, self.times - 1);
            }
        }
        Ok(written)
    }
}

/// Runs in a process of its own, since others' memory would count too.
#[cfg(target_os = "linux")]
#[test]
fn no_line_fills_memory() {
    const CHILD: &str = "ORGANISM_TEST_CHECK_MEMORY";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("objects::check::tests::no_line_fills_memory")
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let peak = || {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
        let kib = line.unwrap().trim().trim_end_matches(" kB");
        kib.parse::<usize>().unwrap() / 1024
    };
    // A value of many small parts, and the line around it.
    let refuse = |start: &str,
                  (open, part, close): (&str, &str, &str),
                  end: &dyn Fn(&str) -> String,
                  mib: usize| {
        let pattern = part.repeat(1024);
        let times = (mib << 20) / pattern.len();
        let list = || {
            let repeated = Repeated {
                pattern: pattern.as_bytes(),
                times,
                at: 0,
            };
            (open.as_bytes().chain(repeated)).chain(close.as_bytes())
        };
        let mut digest = Sha256::new();
        let mut buffer = vec![0; 1 << 20];
        let mut reader = list();
        // A line over the limit is refused before its digest is looked at.
        if mib <= 128 {
            loop {
                match reader.read(&mut buffer).unwrap() {
                    0 => break,
                    length => digest.update(&buffer[..length]),
                }
            }
        }
        let end = end(&crate::token::hex(&digest.finalize()));
        let mut head = line(&header(1)).unwrap();
        head.extend(start.bytes());
        let file = head.chain(list()).chain(end.as_bytes());
        match check(BufReader::new(file)) {
            Err(Failed::Refused(reason)) => reason,
            other => panic!("{other:?}"),
        }
    };
    let id = id("a");
    let first = format!("{{\"kind\":\"object\",\"id\":\"{id}\",\"schema\":");
    let of_t = object("a", json!([table("t")]));
    let page = format!("{of_t}\n{{\"kind\":\"rows\",\"table\":\"t\",\"columns\":");
    let digested = |sha256: &str| format!(",\"sha256\":\"{sha256}\"}}\n");
    let empty_lists = ("[", "[],", "[]]");
    // Six characters each, should an error quote them.
    let string = ("\"", "\u{7f}", "\"");
    let sequence = |_: &str| ",\"sequence\":[]}\n".to_owned();
    for (start, value, end, reason, mib) in [
        (
            first.clone(),
            empty_lists,
            &sequence as &dyn Fn(&str) -> String,
            "where an object should be",
            32,
        ),
        (
            first.clone(),
            string,
            &sequence,
            "where a list should be",
            32,
        ),
        (
            format!("{first}["),
            string,
            &|_| "],\"sequence\":[]}\n".into(),
            "where an object should be",
            32,
        ),
        (
            format!("{first}[],\"sequence\":["),
            string,
            &|_| "]}\n".into(),
            "a counter isn't",
            32,
        ),
        (
            first.replace("\"schema\":", ""),
            string,
            &|_| ":1}\n".into(),
            "an unknown field",
            32,
        ),
        (
            page.replace("\"t\",\"columns\":", ""),
            string,
            &|_| ",\"columns\":[],\"rows\":[],\"sha256\":\"\"}\n".into(),
            "is over 100000 bytes",
            32,
        ),
        (
            format!("{page}[\"x\"],\"rows\":"),
            string,
            &digested,
            "where a list should be",
            32,
        ),
        (
            format!("{first}[],\"sequence\":"),
            ("[", "[\"\",\"1\"],", "[\"\",\"1\"]]"),
            &|_| "}\n".into(),
            "over 100000 counters",
            32,
        ),
        (
            page.clone(),
            ("[", "\"\",", "\"\"]"),
            &|_| ",\"rows\":[],\"sha256\":\"\"}\n".into(),
            "over 101 columns",
            32,
        ),
        (
            format!("{page}[\"x\"],\"rows\":"),
            ("[", "[null],", "[null]]"),
            &digested,
            "over 10000 rows",
            32,
        ),
        (
            format!("{of_t}\n{{\"kind\":\"kv\",\"entries\":"),
            empty_lists,
            &digested,
            "an entry isn't",
            32,
        ),
        (
            format!("{page}[\"x\"],\"rows\":"),
            empty_lists,
            &digested,
            "a row has 0 values",
            127,
        ),
        (
            format!("{page}[\"x\"],\"rows\":"),
            empty_lists,
            &digested,
            &format!("line 3: object {id}: a line is over 134217728 bytes"),
            129,
        ),
    ] {
        let found = refuse(&start, value, end, mib);
        assert!(found.contains(reason), "{reason:?} isn't in {found:?}");
        let (peak, most) = (peak(), mib.max(32) + 48);
        assert!(peak < most, "{peak} MiB for a line of {mib}: {reason}");
    }
}
