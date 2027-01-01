//! The same copier with the code that writes: what one Prefix holds goes into another.

use bytes::Bytes;
use futures::TryStreamExt as _;
use object_store::ObjectStore as _;

use std::io::Cursor;

use super::*;
use crate::objects::check::{Object, check};
use crate::objects::made::{self, Made};
use crate::objects::memory::external;
use crate::objects::steps::{Requests, Steps};

const ROOM: &[u8] = include_bytes!("../../../../objects/fixtures/room.ndjson");
const PLAIN: &[u8] = include_bytes!("../../../../objects/fixtures/plain.ndjson");
const COPY: &str = "copy-1";

/// An object's exported lines, and the steps that write them.
struct Lines {
    text: String,
    schema: Box<RawValue>,
    sequence: Box<RawValue>,
    /// `rows` and `kv`, each as it stands in the file.
    pages: Vec<String>,
    end: ObjectEnd,
}

#[derive(Deserialize)]
struct Head {
    schema: Box<RawValue>,
    sequence: Box<RawValue>,
}

impl Lines {
    fn read(body: &[u8]) -> Self {
        let text = std::str::from_utf8(body).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        let end = crate::objects::parse(lines.pop().unwrap().as_bytes()).unwrap();
        let Head { schema, sequence } = serde_json::from_str(lines.remove(0)).unwrap();
        Self {
            text: text.into(),
            schema,
            sequence,
            pages: lines.into_iter().map(str::to_owned).collect(),
            end,
        }
    }

    /// The whole schema sorted, since SQLite lists it as it was made.
    fn schema(&self) -> Vec<String> {
        let entries: Vec<Value> = serde_json::from_str(self.schema.get()).unwrap();
        let mut entries: Vec<_> = entries.iter().map(Value::to_string).collect();
        entries.sort();
        entries
    }

    fn begin(&self, early: &[&str]) -> String {
        let external = external(None);
        format!(
            r#"{{"step":"begin","import":"{COPY}","schema":{},"early":{},"text":0,"external":{external}}}"#,
            self.schema,
            json!(early)
        )
    }

    fn pages(&self) -> Vec<String> {
        let mut after = json!(null).to_string();
        let mut steps = Vec::new();
        for page in &self.pages {
            if let Some(rest) = page.strip_prefix(r#"{"kind":"rows","#) {
                steps.push(format!(r#"{{"step":"rows",{rest}"#));
                continue;
            }
            let rest = page.strip_prefix(r#"{"kind":"kv","#).unwrap();
            steps.push(format!(r#"{{"step":"kv","after":{after},{rest}"#));
            let page: Page<'_> = serde_json::from_str(page).unwrap();
            let entries: Vec<(&RawValue, &RawValue)> =
                serde_json::from_str(page.rows.get()).unwrap();
            after = entries.last().unwrap().0.get().into();
        }
        steps
    }

    fn finish(&self, rows: u64, alarm: Option<i64>) -> String {
        format!(
            r#"{{"step":"finish","schema":{},"sequence":{},"rows":{rows},"keys":{},"alarm":{}}}"#,
            self.schema,
            self.sequence,
            self.end.keys,
            json!(alarm)
        )
    }
}

fn table(name: &str, sql: &str) -> Value {
    json!({"type": "table", "name": name, "sql": sql})
}

/// The steps of an object that has nothing but this schema.
fn bare(schema: &Value) -> [String; 2] {
    [
        json!({"step": "begin", "import": COPY, "schema": schema, "early": []}).to_string(),
        json!({
            "step": "finish", "schema": schema, "sequence": [],
            "rows": 0, "keys": 0, "alarm": null,
        })
        .to_string(),
    ]
}

/// A `kv` step of one entry whose digest is right.
fn entry(key: &str, document: &str) -> String {
    let entries = format!("[[{},{document}]]", json!(key));
    let digest = Sha256::digest(&entries);
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(r#"{{"step":"kv","after":null,"entries":{entries},"sha256":"{digest}"}}"#)
}

fn bodies<R: std::io::BufRead>(mut requests: Requests<'_, R>) -> Vec<Vec<u8>> {
    std::iter::from_fn(|| requests.next().unwrap()).collect()
}

/// Compares two objects, whose pages may end at other rows or keys.
fn same(written: &Export, file: &Export) {
    let schema = |export: &Export| {
        let mut entries: Vec<_> = (export.object["schema"].as_array().unwrap().iter())
            .map(Value::to_string)
            .collect();
        entries.sort();
        entries
    };
    let id = &file.end.id;
    assert_eq!(schema(written), schema(file), "{id}");
    assert_eq!(written.object["sequence"], file.object["sequence"], "{id}");
    assert!(written.tables == file.tables, "{id}: other rows");
    assert!(written.keys == file.keys, "{id}: other keys");
    assert_eq!(written.end, file.end);
}

fn refused_for((status, body): (StatusCode, Value), reason: &str) {
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains(reason), "{error}\nisn't: {reason}");
}

impl Rig {
    async fn steps(&self, path: &str, steps: &[String]) -> (StatusCode, Value) {
        let body = Bytes::from(steps.join("\n") + "\n");
        let (status, body) = self.send(Method::POST, path, Some(body)).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn write(&self, id: &str, steps: &[String]) {
        let answer = self.steps(&format!("/write/{id}"), steps).await;
        assert_eq!(answer, (StatusCode::OK, json!({})), "{id}");
    }

    /// Sends a request as organismd will.
    async fn post(&self, path: &str, body: Vec<u8>) -> (StatusCode, Value) {
        let (status, body) = self.send(Method::POST, path, Some(body.into())).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// Rehearses all of a checked file, then writes it, and compares what an export then reads.
    async fn import(&self, steps: &mut Steps, objects: &[Object], file: &[u8]) {
        let done = (StatusCode::OK, json!({}));
        for object in objects {
            for body in bodies(steps.rehearse(object, Cursor::new(file)).unwrap()) {
                assert_eq!(self.post("/rehearse", body).await, done, "{}", object.id);
            }
        }
        for object in objects {
            let id = object.id.to_string();
            assert_eq!(self.inspect(&id).await.1, json!({"empty": true}));
            let mut left = bodies(steps.write(object, Cursor::new(file)).unwrap());
            let last = left.pop().unwrap();
            for body in left {
                assert_eq!(self.post(&format!("/write/{id}"), body).await, done);
                // An import that is cut here leaves its mark.
                let marked = json!({"empty": false, "import": COPY});
                assert_eq!(self.inspect(&id).await.1, marked);
            }
            assert_eq!(self.post(&format!("/write/{id}"), last).await, done);
            let of_file = &file[object.offset as usize..][..object.bytes as usize];
            same(&self.export(&id).await, &Export::read(of_file));
        }
    }

    /// Checks that the rehearsal of an object, which no check has seen, is refused.
    async fn refuses(&self, made: &Made, reason: &str) {
        let mut steps = Steps::new(COPY, external(None));
        let (object, file) = made.unchecked();
        let requests = bodies(steps.rehearse(&object, Cursor::new(&file)).unwrap());
        let [body] = &requests[..] else {
            panic!("{} requests", requests.len());
        };
        let answer = self.post("/rehearse", body.clone()).await;
        refused_for(answer, reason);
    }

    async fn refused(&self, path: &str, steps: &[String], reason: &str) {
        refused_for(self.steps(path, steps).await, reason);
    }

    async fn clear(&self, id: &str) {
        let (status, body) = self.ask(Method::POST, &format!("/clear/{id}")).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(self.inspect(id).await.1, json!({"empty": true}));
    }

    async fn lines(&self, id: &str) -> Lines {
        let (status, body) = self.ask(Method::POST, &format!("/export/{id}")).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        Lines::read(&body)
    }

    async fn writer(&mut self, class: (&str, bool), date: &str) -> Instance {
        self.start(|cluster| copier_config(cluster, class, date, true))
            .await
    }

    /// Every file the Prefix keeps of an object, with what tells it from another.
    pub(super) async fn files(&self) -> BTreeMap<String, Option<String>> {
        let store = object_store::aws::AmazonS3Builder::new()
            .with_bucket_name(&self.bucket.name)
            .with_endpoint(&self.bucket.endpoint)
            .with_region(&self.bucket.region)
            .with_access_key_id(&self.bucket.access_key)
            .with_secret_access_key(&self.bucket.secret_key)
            .with_allow_http(true)
            .build()
            .unwrap();
        let prefix = object_store::path::Path::from(format!("{}/v1/do", self.prefix));
        let files: Vec<_> = store.list(Some(&prefix)).try_collect().await.unwrap();
        files
            .into_iter()
            .map(|file| (file.location.to_string(), file.e_tag))
            .collect()
    }
}

#[tokio::test]
#[ignore = "requires live SeaweedFS and pinned workerd; run explicitly in the Linux test shard"]
async fn the_copier_writes_what_it_read_into_another_prefix() {
    let mut rig = Rig::new();
    let app = rig.start(|cluster| app_config(cluster).0).await;
    let names = [
        "values", "tables", "entries", "large", "many", "related", "indexed", "keyed",
    ];
    let mut ids = BTreeMap::new();
    for name in names {
        ids.insert(name, rig.call("ROOM", name, name).await.0);
    }
    for name in ["future", "soon", "overdue", "cut", "begun"] {
        ids.insert(name, rig.call("ROOM", name, "id").await.0);
    }
    let plain = rig.call("PLAIN", "plain", "seed").await.0;
    let mut dumps = BTreeMap::new();
    for name in ["values", "tables", "related"] {
        dumps.insert(name, rig.call("ROOM", name, "dump").await.1);
    }
    assert!(app.stop().await.unwrap().success());

    let copier = rig.writer(("Room", true), DATE).await;
    let mut read = BTreeMap::new();
    for name in names {
        read.insert(name, rig.lines(&ids[name]).await);
    }
    // 14 MB of keys: they fill a page as their values do.
    assert_eq!(read["keyed"].pages.len(), 2);
    assert!(copier.stop().await.unwrap().success());
    let copier = rig.writer(("Plain", false), "2021-11-10").await;
    let read_plain = rig.lines(&plain).await;
    assert!(copier.stop().await.unwrap().success());

    rig.prefix = "copy";
    let copier = rig.writer(("Room", true), DATE).await;
    let objects: Vec<_> = (read.values())
        .map(|lines| (lines.text.clone(), lines.end.clone()))
        .collect();
    let file = made::sealed(&objects);
    let mut checked = check(&*file).unwrap();
    for object in &mut checked.objects {
        if object.id.to_string() == ids["indexed"] {
            object.large = [true, false].into();
        }
    }
    let mut steps = Steps::new(COPY, external(None));
    rig.import(&mut steps, &checked.objects, &file).await;

    let now = crate::lease::now_ms() as i64;
    let (future, soon) = (now + 3_600_000, now + 3_000);
    for (name, alarm) in [
        ("future", future),
        ("soon", soon),
        ("overdue", now - 600_000),
    ] {
        let mut steps = bare(&json!([]));
        steps[1] = steps[1].replace(r#""alarm":null"#, &format!(r#""alarm":{alarm}"#));
        rig.write(&ids[name], &steps).await;
    }
    check_pages(&rig, &ids["cut"], &read["many"]).await;
    rig.write(&ids["begun"], &[read["indexed"].begin(&["big"])])
        .await;
    while (crate::lease::now_ms() as i64) < soon + 2_000 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(rig.lines(&ids["soon"]).await.end.alarm, Some(soon));
    let overdue = rig.lines(&ids["overdue"]).await.end.alarm.unwrap();
    assert!((now..now + 5_000).contains(&overdue), "{now}, {overdue}");
    assert!(copier.stop().await.unwrap().success());

    let copier = rig.writer(("Plain", false), "2021-11-10").await;
    check_plain(&rig, &plain, &read_plain).await;
    assert!(copier.stop().await.unwrap().success());

    let app = rig.start(|cluster| app_config(cluster).0).await;
    for (name, dump) in &dumps {
        assert_eq!(rig.call("ROOM", name, "dump").await.1, *dump, "{name}");
    }
    let (_, search) = rig.call("ROOM", "related", "search").await;
    assert_eq!(
        search,
        json!({"before": 0, "after": ["cased"], "found": [1]})
    );
    assert_eq!(
        rig.call("ROOM", "tables", "matches").await.1,
        json!([1, 1, 3])
    );
    // Only the large table has its index before its rows.
    let (_, made) = rig.call("ROOM", "begun", "made").await;
    assert_eq!(made, json!(["big", "small", "big_a"]));
    for (name, fired) in [("soon", soon), ("overdue", overdue)] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        let expected = json!({"pending": null, "fired": [fired]});
        while rig.call("ROOM", name, "alarms").await.1 != expected {
            assert!(tokio::time::Instant::now() < deadline, "{name}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    let (_, waiting) = rig.call("ROOM", "future", "alarms").await;
    assert_eq!(waiting, json!({"pending": future, "fired": []}));
    assert!(app.stop().await.unwrap().success());
}

/// A batch that reads back differently leaves nothing of itself behind.
async fn check_pages(rig: &Rig, id: &str, lines: &Lines) {
    let path = format!("/write/{id}");
    rig.refused(&path, &lines.pages()[..1], "no import of it has begun")
        .await;
    rig.write(id, &[lines.begin(&[])]).await;
    let held = "it holds data";
    rig.refused(&path, &[lines.begin(&[])], held).await;
    let pages = lines.pages();
    let damaged = |page: &str| {
        let at = page.rfind(r#""sha256":""#).unwrap() + 10;
        let digit = if &page[at..=at] == "0" { "1" } else { "0" };
        format!("{}{digit}{}", &page[..at], &page[at + 1..])
    };
    let differs = r#"table "many": its rows read back differently"#;
    rig.refused(&path, &[pages[0].clone(), damaged(&pages[1])], differs)
        .await;
    // The first page isn't there either, or it would now be in twice.
    rig.write(id, &pages[..1]).await;
    rig.refused(&path, &pages[..1], r#"table "many""#).await;
    let short = lines.finish(lines.end.rows, None);
    rig.refused(&path, &[short], "it has 10000 rows, not 37500")
        .await;
    let marked = json!({"empty": false, "import": COPY});
    assert_eq!(rig.inspect(id).await.1, marked);
    let (status, _) = rig.ask(Method::POST, &format!("/export/{id}")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    rig.clear(id).await;
}

async fn check_plain(rig: &Rig, id: &str, lines: &Lines) {
    let steps = [
        vec![lines.begin(&[])],
        lines.pages(),
        vec![lines.finish(0, None)],
    ]
    .concat();
    let answer = rig.steps("/rehearse", &steps).await;
    assert_eq!(answer, (StatusCode::OK, json!({})));
    let wrong = entry("zz", r#"{"v":1,"nodes":[],"root":1}"#);
    let mut cut = steps.clone();
    cut.insert(2, wrong);
    rig.refused(&format!("/write/{id}"), &cut, r#"key "zz""#)
        .await;
    assert_eq!(rig.inspect(id).await.1, json!({"empty": true}));
    rig.write(id, &steps).await;
    assert_eq!(rig.lines(id).await.pages, lines.pages);
}

#[tokio::test]
#[ignore = "requires live SeaweedFS and pinned workerd; run explicitly in the Linux test shard"]
async fn a_refused_import_changes_nothing_in_the_bucket() {
    let mut rig = Rig::new();
    let app = rig.start(|cluster| app_config(cluster).0).await;
    rig.call("ROOM", "values", "values").await;
    assert!(app.stop().await.unwrap().success());
    let before = rig.files().await;

    let copier = rig.writer(("Room", true), DATE).await;
    let other = "SQLite keeps other SQL for it than the file";
    for (kind, name, sql, reason) in [
        ("table", "t", "CREATE TABLE t(x); CREATE TABLE u(x)", other),
        (
            "table",
            "t",
            "CREATE TABLE t(x); PRAGMA reverse_unordered_selects=ON",
            other,
        ),
        ("table", "t", "CREATE TABLE t AS SELECT 1 AS x", other),
        ("table", "t", "CREATE TABLE t(x) -- kept?", other),
        ("table", "t", "CREATE TABLE IF NOT EXISTS t(x)", other),
        ("table", "t", "CREATE TABLE u(x)", other),
        (
            "table",
            "t",
            "CREATE TEMP TABLE t(x)",
            "doesn't begin as SQLite writes it",
        ),
        (
            "table",
            "t",
            "DROP TABLE t",
            "doesn't begin as SQLite writes it",
        ),
        (
            "view",
            "t",
            "CREATE TABLE t(x)",
            "doesn't begin as SQLite writes it",
        ),
        (
            "pragma",
            "t",
            "PRAGMA foreign_keys=ON",
            "reads back differently",
        ),
        (
            "table",
            "_cf_KV",
            "CREATE TABLE _cf_KV(x)",
            r#"table "_cf_KV": "#,
        ),
        (
            "table",
            "_CF_x",
            "CREATE TABLE _CF_x(x)",
            r#"table "_CF_x": "#,
        ),
        (
            "table",
            "sqlite_x",
            "CREATE TABLE sqlite_x(x)",
            r#"table "sqlite_x": "#,
        ),
        (
            "table",
            "t",
            "CREATE VIRTUAL TABLE t USING csv(x)",
            r#"a virtual table of "csv" can't be read"#,
        ),
        (
            "table",
            "t",
            "CREATE VIRTUAL TABLE t USING fts5(x, content='')",
            "contentless FTS5",
        ),
        (
            "table",
            "t",
            "CREATE TABLE t(x AS (load_extension('x')))",
            r#"table "t": "#,
        ),
    ] {
        let schema = json!([{"type": kind, "name": name, "sql": sql}]);
        rig.refuses(&Made::new("a", schema), reason).await;
    }
    let notes = "CREATE VIRTUAL TABLE notes USING fts5(body)";
    for setting in [
        "delete-all",
        "rebuild",
        "merge",
        "optimize",
        "integrity-check",
        "flush",
    ] {
        let mut schema = json!([table("notes", notes)]);
        schema[0]["settings"] = json!([[setting, ["integer", "1"]]]);
        let reason = format!("setting \"{setting}\" is unknown");
        rig.refuses(&Made::new("a", schema), &reason).await;
    }
    let sizeless = "CREATE VIRTUAL TABLE notes USING fts5(body, columnsize=0)";
    let part = json!([
        table("notes_docsize", "CREATE TABLE notes_docsize(x)"),
        table("notes", sizeless),
    ]);
    rig.refuses(&Made::new("a", part), "makes it a part of")
        .await;
    let counter = Made::new("a", json!([])).sequence(json!([["t", "1"]]));
    rig.refuses(&counter, "its AUTOINCREMENT counters").await;
    // Each statement of a first page fits, and one of a later page doesn't.
    let (a, b) = ("a".repeat(15_000), "b".repeat(15_000));
    let long = format!("CREATE TABLE t({a}, {b}, PRIMARY KEY({a}, {b})) WITHOUT ROWID");
    rig.refuses(
        &Made::new("a", json!([table("t", &long)])),
        r#"table "t": "#,
    )
    .await;
    let outside = json!([
        table("big", "CREATE TABLE big(x)"),
        table(
            "docs",
            "CREATE VIRTUAL TABLE docs USING fts5(x, content='big')"
        ),
    ]);
    let (mut object, lines) = Made::new("a", outside).unchecked();
    let text = 2 << 20;
    for (most, size, reason) in [
        (text, text, None),
        (
            text - 1,
            text,
            Some("for which the App needs 226 MB of memory"),
        ),
        (64 << 20, 64 << 20, None),
        (64 << 20, (64 << 20) + 1, Some("more than the 64 MiB")),
    ] {
        object.text = size;
        let mut steps = Steps::new(COPY, most);
        let body = bodies(steps.rehearse(&object, Cursor::new(&lines)).unwrap()).remove(0);
        let answer = rig.post("/rehearse", body).await;
        match reason {
            Some(reason) => refused_for(answer, reason),
            None => assert_eq!(answer, (StatusCode::OK, json!({}))),
        }
    }
    for (key, document, reason) in [
        (
            "__organismd_import",
            r#"{"v":1,"root":1,"nodes":[]}"#,
            "keeps this key",
        ),
        ("k", r#"{"v":2,"root":1,"nodes":[]}"#, "an unknown version"),
        (
            "k",
            r#"{"v":1,"root":["r",1],"nodes":[["O",[]]]}"#,
            "a bad length",
        ),
        (
            "k",
            r#"{"v":1,"root":["r",0],"nodes":[["Q"]]}"#,
            "unknown kind of object",
        ),
        (
            "k",
            r#"{"v":1,"root":["r",0],"nodes":[["B","!",null]]}"#,
            "damaged value",
        ),
        // Stored, but not as the file has it.
        (
            "k",
            r#"{"v":1,"root":1.0,"nodes":[]}"#,
            "read back differently",
        ),
        (
            "k",
            r#"{"v":1,"root":1,"nodes":[["O",[]]]}"#,
            "reads back differently",
        ),
    ] {
        let made = Made::new("a", json!([])).kv(&[(key, document)]);
        rig.refuses(&made, reason).await;
    }
    // What a rehearsal leaves open must not hinder the next.
    let keys = Made::new("a", json!([])).kv(&[("k", r#"{"v":1,"root":1,"nodes":[]}"#)]);
    let mut schema = documents_schema();
    schema.push(table("other", "CREATE TABLE other(x)"));
    let (mut early, lines) = Made::new("b", json!(schema)).unchecked();
    // Its index is made and dropped again.
    early.large = [false, true].into();
    for (object, lines) in [keys.unchecked(), (early, lines)] {
        let mut steps = Steps::new(COPY, external(None));
        for body in bodies(steps.rehearse(&object, Cursor::new(&lines)).unwrap()) {
            let answer = rig.post("/rehearse", body).await;
            assert_eq!(answer, (StatusCode::OK, json!({})));
        }
    }
    rig.refused("/rehearse", &["{".into()], "no JSON").await;
    rig.refused("/rehearse", &[r#"{"step":"drop"}"#.into()], "unknown step")
        .await;
    assert!(copier.stop().await.unwrap().success());

    let after = rig.files().await;
    for (file, tag) in &before {
        assert_eq!(after.get(file), Some(tag), "{file}");
    }
    // One object of the rehearsal's own namespace leaves the records of its being opened.
    let namespace = |file: &str| file.split('/').nth(3).unwrap().to_owned();
    let used: BTreeSet<_> = before.keys().map(|file| namespace(file)).collect();
    let added: Vec<_> = after
        .keys()
        .filter(|file| !before.contains_key(*file))
        .collect();
    assert!((1..=2).contains(&added.len()), "{added:?}");
    for file in added {
        assert!(!used.contains(&namespace(file)), "{file}");
    }
}

#[tokio::test]
#[ignore = "requires live SeaweedFS and pinned workerd; run explicitly in the Linux test shard"]
async fn a_cleared_object_keeps_nothing_and_its_alarm_never_runs() {
    for date in ["2026-01-01", DATE] {
        let mut rig = Rig::new();
        let app = rig.start(|cluster| app_config(cluster).0).await;
        let (id, _) = rig.call("ROOM", "held", "tables").await;
        let (cut, _) = rig.call("ROOM", "cut", "id").await;
        let due = crate::lease::now_ms() as i64 + 4_000;
        rig.call("ROOM", "held", &format!("setAlarm?time={due}"))
            .await;
        assert!(app.stop().await.unwrap().success());

        let copier = rig.writer(("Room", true), date).await;
        let lines = rig.lines(&id).await;
        while (crate::lease::now_ms() as i64) < due + 3_000 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The handler holds the alarm by now.
        assert_eq!(rig.lines(&id).await.end.alarm, Some(due));
        rig.clear(&id).await;
        // What is written there next has its own alarm.
        let steps = [
            vec![lines.begin(&[])],
            lines.pages(),
            vec![lines.finish(lines.end.rows, Some(due + 3_600_000))],
        ]
        .concat();
        rig.write(&id, &steps).await;
        assert_eq!(rig.lines(&id).await.end.alarm, Some(due + 3_600_000));
        rig.clear(&id).await;

        rig.write(&cut, &[lines.begin(&[])]).await;
        rig.clear(&cut).await;
        rig.write(&cut, &[lines.begin(&[]), lines.pages().remove(0)])
            .await;
        rig.clear(&cut).await;
        assert!(copier.stop().await.unwrap().success());

        let app = rig.start(|cluster| app_config(cluster).0).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        for name in ["held", "cut"] {
            assert_eq!(rig.call("ROOM", name, "made").await.1, json!([]), "{date}");
            let none = json!({"pending": null, "fired": []});
            assert_eq!(rig.call("ROOM", name, "alarms").await.1, none, "{date}");
        }
        assert!(app.stop().await.unwrap().success());
    }
}

/// About `mib` MiB of text in rows of 16 KiB, no two alike; every 64th has the word "needle".
fn documents(mib: usize) -> Vec<Value> {
    (0..mib * 64)
        .map(|id| {
            let word = if id % 64 == 0 { "needle" } else { "hay" };
            let mut body = format!("{word}{}", " ".repeat(usize::from(id % 64 != 0)));
            for i in 0.. {
                if body.len() >= 16 << 10 {
                    break;
                }
                body += &format!(" w{}", (id * 1031 + i * 7919) % 100_003);
            }
            json!([integer(id as i64), text(&body)])
        })
        .collect()
}

fn documents_schema() -> Vec<Value> {
    vec![
        table("big", "CREATE TABLE big(id INTEGER PRIMARY KEY, body)"),
        json!({"type": "index", "name": "by_body", "sql": "CREATE INDEX by_body ON big(body)"}),
    ]
}

#[tokio::test]
#[ignore = "requires live SeaweedFS and pinned workerd; run explicitly in the Linux test shard"]
async fn the_requests_of_a_file_write_all_of_it() {
    let mut rig = Rig::new();
    for (prefix, class, file) in [
        ("room", ("Room", true), ROOM),
        ("plain", ("Plain", false), PLAIN),
    ] {
        rig.prefix = prefix;
        let copier = rig.writer(class, DATE).await;
        let checked = check(file).unwrap();
        let mut steps = Steps::new(COPY, external(None));
        rig.import(&mut steps, &checked.objects, file).await;
        assert!(copier.stop().await.unwrap().success());
    }

    // The longest statement that the check allows: 49 columns and a rowid.
    let names: Vec<_> = (0..49)
        .map(|i| format!("c{i:02}{}", "x".repeat(2011)))
        .collect();
    let wide = format!("CREATE TABLE wide({})", names.join(","));
    let columns: Vec<_> = std::iter::once("_rowid_")
        .chain(names.iter().map(String::as_str))
        .collect();
    let row = |rowid: i64| Value::Array((0..50).map(|i| integer(rowid + i)).collect());
    let value = format!(r#"{{"v":1,"root":"{}","nodes":[]}}"#, "x".repeat(1 << 20));
    let mut schema = documents_schema();
    let docs = "CREATE VIRTUAL TABLE docs USING fts5(body, content='big', content_rowid='id')";
    schema.push(table("docs", docs));
    let large = Made::new("large", json!(schema)).rows("big", &["id", "body"], &documents(20));
    let large_id = large.id.to_string();
    let file = made::file(&[
        Made::new("wide", json!([table("wide", &wide)])).rows("wide", &columns, &[row(1), row(2)]),
        Made::new("two", json!([])).kv(&[("a", &value), ("b", &value), ("c", &value)]),
        large,
    ]);
    let checked = check(&*file).unwrap();
    assert_eq!(*checked.objects[2].large, [true, false]);

    rig.prefix = "made";
    let copier = rig.writer(("Room", true), DATE).await;
    let mut steps = Steps::new(COPY, external(Some(256)));
    let large = &checked.objects[2];
    let tried = bodies(steps.rehearse(large, Cursor::new(&file)).unwrap()).remove(0);
    let needed = 160 + (33 * large.text).div_ceil(1 << 20);
    let reason = format!("for which the App needs {needed} MB of memory");
    refused_for(rig.post("/rehearse", tried).await, &reason);
    let mut steps = Steps::new(COPY, external(Some(needed)));
    rig.import(&mut steps, &checked.objects, &file).await;
    assert!(copier.stop().await.unwrap().success());

    let app = rig.start(|cluster| app_config(cluster).0).await;
    let (id, imported) = rig.call("ROOM", "large", "imported").await;
    assert_eq!(id, large_id);
    // The large table's index came before its rows, and the index of its text after them.
    let made = json!(["big", "by_body", "docs"]);
    assert_eq!(
        imported["made"].as_array().unwrap()[..3],
        made.as_array().unwrap()[..]
    );
    assert_eq!(imported["found"], 20);
    assert!(app.stop().await.unwrap().success());
}

/// What a copier needs without any large value. `ORGANISM_TEST_CGROUP=1` says that the test has a
/// delegated cgroup, and the copier then has the least Ceiling that an import may have.
#[tokio::test]
#[ignore = "requires live SeaweedFS and pinned workerd; run explicitly in the Linux test shard"]
async fn an_import_stays_under_the_least_ceiling() {
    let mut rig = Rig::new();
    let delegated = std::env::var("ORGANISM_TEST_CGROUP").as_deref() == Ok("1");
    rig.ceiling = delegated.then_some(256);
    // As much as a table may have whose index is built after its rows.
    let mut rows = documents(16);
    while json!(rows).to_string().len() > 16 << 20 {
        rows.pop();
    }
    let schema = json!(documents_schema());
    let rows = Made::new("most", schema).rows("big", &["id", "body"], &rows);
    // About as many tables as it may have.
    let tables: Vec<_> = (0..1400)
        .map(|i| {
            table(
                &format!("t{i}"),
                &format!("CREATE TABLE t{i}(a PRIMARY KEY)"),
            )
        })
        .collect();
    for object in [rows, Made::new("tables", json!(tables))] {
        stays_under_the_least_ceiling(&mut rig, &made::file(&[object])).await;
    }
}

async fn stays_under_the_least_ceiling(rig: &mut Rig, file: &[u8]) {
    let checked = check(file).unwrap();
    assert!(checked.objects[0].large.is_empty());
    assert_eq!(checked.memory_mb(), 256);

    let copier = rig.writer(("Room", true), DATE).await;
    let object = &checked.objects[0];
    let mut steps = Steps::new(COPY, external(Some(256)));
    for body in bodies(steps.write(object, Cursor::new(file)).unwrap()) {
        let answer = rig.post(&format!("/write/{}", object.id), body).await;
        assert_eq!(answer, (StatusCode::OK, json!({})));
    }
    let status = fs::read_to_string(format!("/proc/{}/status", copier.pid().unwrap())).unwrap();
    let peak = status.lines().find(|line| line.starts_with("VmHWM:"));
    eprintln!("copier's peak memory: {}", peak.unwrap());
    if let Some(cgroup) = copier.cgroup() {
        let peak = fs::read_to_string(cgroup.path().join("memory.peak")).unwrap();
        let mib = peak.trim().parse::<u64>().unwrap() >> 20;
        eprintln!("its cgroup's: {mib} of 256 MiB");
        assert!(!cgroup.oom_killed().unwrap());
    }
    assert!(copier.stop().await.unwrap().success());
}
