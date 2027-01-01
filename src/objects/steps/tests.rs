use std::io::Cursor;

use serde_json::Value;

use super::*;
use crate::objects::check::{Checked, check};
use crate::objects::made::{Made, file};

const VALUE: &str = r#"{"v":1,"root":1,"nodes":[]}"#;

fn table(name: &str) -> Value {
    let sql = format!("CREATE TABLE {name}(id INTEGER PRIMARY KEY, x)");
    json!({"type": "table", "name": name, "sql": sql})
}

/// Rows of about `bytes` each.
fn rows(count: usize, bytes: usize) -> Vec<Value> {
    let text = "x".repeat(bytes);
    (0..count)
        .map(|id| json!([["integer", id.to_string()], ["text", text]]))
        .collect()
}

fn read<R: BufRead>(mut requests: Requests<'_, R>) -> Vec<Vec<Value>> {
    let mut read = Vec::new();
    while let Some(body) = requests.next().unwrap() {
        let text = String::from_utf8(body).unwrap();
        assert!(text.ends_with('\n'));
        let steps = text.lines().map(|step| serde_json::from_str(step).unwrap());
        read.push(steps.collect());
    }
    assert!(requests.next().unwrap().is_none());
    read
}

fn kinds(requests: &[Vec<Value>]) -> Vec<Vec<&str>> {
    (requests.iter())
        .map(|steps| {
            (steps.iter())
                .map(|step| step["step"].as_str().unwrap())
                .collect()
        })
        .collect()
}

fn checked(objects: &[Made]) -> (Checked, Vec<u8>) {
    let file = file(objects);
    (check(&*file).unwrap(), file)
}

#[test]
fn a_small_object_is_one_request() {
    let schema = json!([table("t"), table("u")]);
    let made = Made::new("a", schema.clone())
        .rows("t", &["id", "x"], &rows(2, 3))
        .rows("u", &["id", "x"], &rows(1, 3))
        .kv(&[("a", VALUE), ("b\"", VALUE)])
        .kv(&[("c", VALUE)]);
    let (checked, file) = checked(&[made]);
    let mut steps = Steps::new("copy", 7);
    let object = &checked.objects[0];
    let read = read(steps.write(object, Cursor::new(&file)).unwrap());
    let all = ["begin", "rows", "rows", "kv", "kv", "finish"];
    assert_eq!(kinds(&read), [all]);
    let [begin, first, _, one, two, finish] = &read[0][..] else {
        panic!("{read:?}");
    };
    assert_eq!(
        *begin,
        json!({
            "step": "begin", "import": "copy", "schema": schema, "early": [],
            "text": object.text, "external": 7,
        })
    );
    assert_eq!(first["table"], "t");
    assert_eq!(first["columns"], json!(["id", "x"]));
    assert_eq!(first["rows"], json!(rows(2, 3)));
    assert_eq!(one["after"], Value::Null);
    assert_eq!(two["after"], "b\"");
    assert_eq!(
        *finish,
        json!({
            "step": "finish", "schema": schema, "sequence": [], "rows": 3, "keys": 3,
            "alarm": null,
        })
    );
}

#[test]
fn a_larger_object_takes_a_batch_at_a_time() {
    let made = Made::new("a", json!([table("t"), table("u"), table("v")]))
        .rows("t", &["id", "x"], &rows(5, MAX_BYTES / 4 - 200))
        .rows("u", &["id", "x"], &rows(1, MAX_BYTES * 3))
        .rows("v", &["id", "x"], &rows(1, 10))
        .kv(&[("a", VALUE)]);
    let (checked, file) = checked(&[made]);
    let mut steps = Steps::new("copy", 0);
    let mut requests = (steps.write(&checked.objects[0], Cursor::new(&file))).unwrap();
    let mut large = 0;
    while let Some(body) = requests.next().unwrap() {
        // A batch may have what stands around it on top.
        large += usize::from(body.len() > MAX_BYTES + 1024);
    }
    assert_eq!(large, 1, "only the row that is larger than a batch");
    let read = read(
        steps
            .write(&checked.objects[0], Cursor::new(&file))
            .unwrap(),
    );
    let expected: [&[&str]; 5] = [
        &["begin", "rows"],
        &["rows"],
        &["rows"],
        &["rows", "kv"],
        &["finish"],
    ];
    assert_eq!(kinds(&read), expected);
}

#[test]
fn many_small_rows_fill_a_request_too() {
    let made = Made::new("a", json!([table("t"), table("u"), table("v")]))
        .rows("t", &["id", "x"], &rows(6000, 1))
        .rows("u", &["id", "x"], &rows(4000, 1))
        .rows("v", &["id", "x"], &rows(1, 1));
    let (mut checked, file) = checked(&[made]);
    let object = &mut checked.objects[0];
    let mut steps = Steps::new("copy", 0);
    let written = read(steps.write(object, Cursor::new(&file)).unwrap());
    let expected: [&[&str]; 3] = [&["begin", "rows", "rows"], &["rows"], &["finish"]];
    assert_eq!(kinds(&written), expected);

    // Each row of `t` now counts for its index too.
    object.large = [true, false, false].into();
    object.indexes = 1;
    let written = read(steps.write(object, Cursor::new(&file)).unwrap());
    let expected: [&[&str]; 3] = [&["begin", "rows"], &["rows", "rows", "rows"], &["finish"]];
    assert_eq!(kinds(&written), expected);
    assert_eq!(written[0][0]["early"], json!(["t"]));
}

#[test]
fn a_rehearsal_tries_each_schema_once_and_every_key() {
    let counted = |name: &str, counter: &str, value: &str| {
        Made::new(name, json!([table("t")])).sequence(json!([[counter, value]]))
    };
    let objects = [
        Made::new("a", json!([table("t")]))
            .rows("t", &["id", "x"], &rows(3, 10))
            .kv(&[("a", VALUE)]),
        Made::new("b", json!([table("t")])).rows("t", &["id", "x"], &rows(3, 10)),
        Made::new("c", json!([table("t")])).kv(&[("a", VALUE)]),
        Made::new("d", json!([table("u")])),
        counted("e", "t", "1"),
        counted("f", "t", "2"),
        counted("g", "u", "2"),
        Made::new("h", json!([table("t")])).rows("t", &["id", "x"], &rows(1, 1000)),
    ];
    let (checked, file) = checked(&objects);
    let mut steps = Steps::new("copy", 1000);
    let tried: Vec<_> = (checked.objects.iter())
        .map(|object| read(steps.rehearse(object, Cursor::new(&file)).unwrap()))
        .collect();
    let schema: &[&str] = &["begin", "finish"];
    let expected: [&[&[&str]]; 8] = [
        &[&["begin", "finish", "kv"]],
        &[],
        &[&["kv"]],
        &[schema],
        &[schema],
        &[],
        &[schema],
        // Over the limit for external content; only the copier can tell that it has none.
        &[schema],
    ];
    for (tried, expected) in tried.iter().zip(expected) {
        assert_eq!(kinds(tried), expected);
    }
    let finish = &tried[0][0][1];
    assert_eq!((&finish["rows"], &finish["keys"]), (&json!(0), &json!(0)));
}
