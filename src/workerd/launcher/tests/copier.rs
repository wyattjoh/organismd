//! The copier's generated Config on real workerd, over objects a real App wrote.

use std::collections::{BTreeMap, BTreeSet};

use axum::http::{Method, StatusCode, header::RETRY_AFTER};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest as _, Sha256};

use super::*;
use crate::app_config::{ClassId, ClassKeys};
use crate::artifact::Artifact;
use crate::objects::{Kind, Lines, ObjectEnd, Piece};
use crate::workerd::config::copier::{CopierInput, encode_copier_config};
use crate::workerd::config::{
    AppConfigInput, ClusterSettings, SocketBindings, WorkerInput, encode_preflighted_app_config,
    heap_flags, preflight_class_update, prepare_storage_dirs,
};

mod write;

const DATE: &str = "2026-09-01";

/// One App's bucket, and where its Instances run one after the other.
struct Rig {
    bucket: FixtureBucket,
    /// Under which the next Instance keeps its objects.
    prefix: &'static str,
    dir: tempfile::TempDir,
    public: SocketAddr,
    cluster: SocketAddr,
    started: u32,
    /// Of the next Instance, in MB. It takes a delegated cgroup.
    ceiling: Option<u64>,
}

impl Rig {
    fn new() -> Self {
        let (public, cluster) = fixture_ports();
        Self {
            bucket: fixture_bucket(),
            prefix: "shop",
            dir: tempfile::tempdir().unwrap(),
            public,
            cluster,
            started: 0,
            ceiling: None,
        }
    }

    fn operator(&self) -> PathBuf {
        self.dir.path().join("operator/app.sock")
    }

    /// Starts an Instance with an empty disk on the Config `encode` gives.
    async fn start(&mut self, encode: impl FnOnce(&ClusterSettings) -> Vec<u8>) -> Instance {
        self.started += 1;
        let data_dir = self.dir.path().join(format!("node-{}", self.started));
        prepare_storage_dirs(&data_dir).unwrap();
        let credentials = CredentialsFile::new(
            &self.dir.path().join("credentials"),
            &self.bucket.access_key,
            &self.bucket.secret_key,
            None,
        )
        .unwrap();
        let bucket = format!("s3://{}/{}", self.bucket.name, self.prefix);
        let config = encode(&ClusterSettings {
            bucket: bucket.clone(),
            bucket_options: vec![
                format!("aws_endpoint={}", self.bucket.endpoint),
                format!("aws_region={}", self.bucket.region),
                format!("aws_credentials_file={}", credentials.path().display()),
            ],
            storage_root: data_dir.clone(),
            v8_flags: heap_flags(256),
            ..ClusterSettings::default()
        });
        let sockets = InstanceSockets::bind(
            self.public,
            &self.dir.path().join("operator"),
            "app.sock",
            self.cluster,
        )
        .unwrap();
        let cgroup = self.ceiling.map(|ceiling| {
            let parent = crate::workerd::cgroup::delegated_parent().unwrap();
            let name = format!("organism-copier-{}-{}", std::process::id(), self.started);
            InstanceCgroup::create(&parent, &name, ceiling).unwrap()
        });
        let mut instance = Instance::launch(InstanceSpec {
            program: crate::workerd::locate().unwrap(),
            config,
            confidential_config: false,
            data_dir,
            bucket,
            region: self.bucket.region.clone(),
            credentials,
            ca_env: false,
            storage_access: None,
            sockets,
            socket_names: SocketNames {
                public: "public".into(),
                operator: "operator".into(),
            },
            sandbox: None,
            cgroup,
            metrics: None,
        })
        .await
        .unwrap();
        fixture_wait_ready(&mut instance).await;
        instance
    }

    /// Calls `method` of the App's object `name`, and answers with its ID and the result.
    async fn call(&self, class: &str, name: &str, method: &str) -> (String, Value) {
        let path = format!("/{class}/{name}/{method}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let stream = tokio::net::TcpStream::connect(self.public).await.unwrap();
            let (status, body) = crate::http::request(stream, Method::POST, "shop", &path, None)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&body);
            if status.is_success() {
                let reply: Value = serde_json::from_str(&text).unwrap();
                return (
                    reply["id"].as_str().unwrap().into(),
                    reply["result"].clone(),
                );
            }
            let retry =
                text.contains("Network connection lost") && tokio::time::Instant::now() < deadline;
            assert!(retry, "{path}: {status} {text}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Asks the copier, and answers with its status and body.
    async fn ask(&self, method: Method, path: &str) -> (StatusCode, Vec<u8>) {
        self.send(method, path, None).await
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<bytes::Bytes>,
    ) -> (StatusCode, Vec<u8>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let stream = tokio::net::UnixStream::connect(self.operator())
                .await
                .unwrap();
            let (status, body) = {
                let (method, body) = (method.clone(), body.clone());
                crate::http::request(stream, method, "copier", path, body)
            }
            .await
            .unwrap();
            let lost = String::from_utf8_lossy(&body).contains("Network connection lost");
            if status != StatusCode::SERVICE_UNAVAILABLE
                || !lost
                || tokio::time::Instant::now() > deadline
            {
                return (status, body.to_vec());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn inspect(&self, id: &str) -> (StatusCode, Value) {
        let (status, body) = self.ask(Method::POST, &format!("/inspect/{id}")).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// The names of the files that the Prefix keeps of an object.
    async fn kept(&self, id: &str) -> BTreeSet<String> {
        let files = self.files().await.into_keys();
        files
            .filter_map(|file| Some(file.split_once(id)?.1.to_owned()))
            .collect()
    }

    async fn export(&self, id: &str) -> Export {
        let (status, body) = self.ask(Method::POST, &format!("/export/{id}")).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        Export::read(&body)
    }
}

/// The App's own Config, and its classes' keys.
fn app_config(cluster: &ClusterSettings) -> (Vec<u8>, BTreeMap<ClassId, String>) {
    let artifact: Artifact = serde_json::from_value(json!({
        "module": {"name": "main.js", "content": include_str!("copier.js")},
        "config": {
            "compatibility_date": DATE,
            "durable_objects": {"bindings": [
                {"name": "ROOM", "class_name": "Room"},
                {"name": "PLAIN", "class_name": "Plain"},
            ]},
            "migrations": [
                {"tag": "v1", "new_sqlite_classes": ["Room"], "new_classes": ["Plain"]},
            ],
        },
    }))
    .unwrap();
    let workers = [WorkerInput {
        script: "shop",
        artifact: &artifact,
    }];
    let classes = preflight_class_update(&workers, &ClassKeys::default()).unwrap();
    let keys = classes.assignments.clone();
    let encoded = encode_preflighted_app_config(
        &AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        },
        &SocketBindings::default(),
        cluster,
        classes,
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
    (encoded.bytes, keys)
}

fn copier_config(
    cluster: &ClusterSettings,
    (class, sqlite): (&str, bool),
    date: &str,
    writes: bool,
) -> Vec<u8> {
    let (_, keys) = app_config(cluster);
    let encoded = encode_copier_config(
        &CopierInput {
            unique_key: &keys[&ClassId::new("shop", class)],
            sqlite,
            compatibility_date: date,
            compatibility_flags: &[],
            addresses: &[],
            writes,
        },
        cluster,
    );
    let bytes = encoded.unwrap().bytes;
    let app_code = b"THE-APPS-OWN-CODE";
    let held = bytes.windows(app_code.len()).any(|bytes| bytes == app_code);
    assert!(!held, "the App's code is in the copier's Config");
    bytes
}

/// What an exported object's lines say.
struct Export {
    object: Value,
    /// By table: the columns, and every row.
    tables: BTreeMap<String, (Vec<String>, Vec<Value>)>,
    /// Keys in order, each with the exact text of its value.
    keys: Vec<(String, String)>,
    pages: usize,
    end: ObjectEnd,
}

#[derive(Deserialize)]
struct Page<'a> {
    table: Option<String>,
    columns: Option<Vec<String>>,
    #[serde(borrow, alias = "entries")]
    rows: &'a RawValue,
    sha256: String,
}

impl Export {
    fn read(body: &[u8]) -> Self {
        let mut lines = Lines::default();
        let (mut bytes, mut end) = (Vec::new(), None);
        for mut chunk in body.chunks(7919) {
            while let Some(piece) = lines.next(&mut chunk).unwrap() {
                match piece {
                    Piece::Bytes(piece) => {
                        assert!(end.is_none(), "a line after objectEnd");
                        bytes.extend(piece);
                    }
                    Piece::Record(Kind::ObjectEnd, line) => {
                        end = Some(crate::objects::parse(line).unwrap());
                    }
                    Piece::Record(kind, line) => {
                        panic!("{kind:?}: {}", String::from_utf8_lossy(line));
                    }
                }
            }
        }
        assert!(lines.between_lines());
        let mut lines = bytes.split_inclusive(|byte| *byte == b'\n');
        let mut export = Self {
            object: serde_json::from_slice(lines.next().unwrap()).unwrap(),
            tables: BTreeMap::new(),
            keys: Vec::new(),
            pages: 0,
            end: end.expect("an objectEnd line"),
        };
        for line in lines {
            let page: Page<'_> = serde_json::from_slice(line).unwrap();
            export.pages += 1;
            let digest = Sha256::digest(page.rows.get());
            let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            assert_eq!(digest, page.sha256);
            if let (Some(table), Some(columns)) = (page.table, page.columns) {
                let rows: Vec<Value> = serde_json::from_str(page.rows.get()).unwrap();
                assert!(rows.len() <= 10_000);
                let (known, all) = export
                    .tables
                    .entry(table)
                    .or_insert_with(|| (columns.clone(), Vec::new()));
                assert_eq!(*known, columns);
                all.extend(rows);
            } else {
                let entries: Vec<(String, &RawValue)> =
                    serde_json::from_str(page.rows.get()).unwrap();
                let entries = entries
                    .into_iter()
                    .map(|(key, value)| (key, value.get().into()));
                export.keys.extend(entries);
            }
        }
        let rows: usize = export.tables.values().map(|(_, rows)| rows.len()).sum();
        assert_eq!(export.end.rows, rows as u64);
        assert_eq!(export.end.keys, export.keys.len() as u64);
        export
    }

    fn table(&self, name: &str) -> (Vec<&str>, Value) {
        let (columns, rows) = &self.tables[name];
        let columns = columns.iter().map(String::as_str).collect();
        (columns, Value::Array(rows.clone()))
    }

    fn keys(&self) -> Vec<(&str, &str)> {
        let entries = self.keys.iter();
        entries
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect()
    }
}

fn integer(value: i64) -> Value {
    json!(["integer", value.to_string()])
}

fn text(value: &str) -> Value {
    json!(["text", value])
}

#[tokio::test]
#[ignore = "requires live SeaweedFS and pinned workerd; run explicitly in the Linux test shard"]
async fn the_copier_reads_a_class_and_leaves_it_as_it_was() {
    let mut rig = Rig::new();
    let app = rig.start(|cluster| app_config(cluster).0).await;
    let mut ids = BTreeMap::new();
    for (class, name, method) in [
        ("ROOM", "values", "values"),
        ("ROOM", "tables", "tables"),
        ("ROOM", "entries", "entries"),
        ("ROOM", "large", "large"),
        ("ROOM", "many", "many"),
        ("ROOM", "contentless", "contentless"),
        ("ROOM", "hidden", "hidden"),
        ("ROOM", "drifted", "drifted"),
        ("ROOM", "orphaned", "orphaned"),
        ("ROOM", "surrogate", "surrogate"),
        ("ROOM", "surrogate-sql", "surrogateSql"),
        ("ROOM", "surrogate-name", "surrogateName"),
        ("ROOM", "surrogate-counter", "surrogateCounter"),
        ("ROOM", "request", "request"),
        ("ROOM", "unreadable", "unreadable"),
        ("ROOM", "reserved", "reserved"),
        ("ROOM", "uncounted", "uncounted"),
        ("ROOM", "deleted", "deleted"),
        ("ROOM", "cleared", "cleared"),
        ("ROOM", "read", "alarms"),
        ("ROOM", "unopened", "id"),
        ("PLAIN", "plain", "seed"),
        ("PLAIN", "plain-unreadable", "unreadable"),
        ("PLAIN", "plain-read", "alarms"),
        ("PLAIN", "plain-surrogate", "surrogate"),
    ] {
        ids.insert(name, rig.call(class, name, method).await.0);
    }
    let (_, tables_before) = rig.call("ROOM", "tables", "dump").await;
    let now = crate::lease::now_ms() as i64;
    let (due, future) = (now + 5_000, now + 3_600_000);
    for (class, name, time) in [
        ("ROOM", "future", future),
        ("ROOM", "overdue", due),
        ("PLAIN", "plain", due),
    ] {
        let (id, _) = rig
            .call(class, name, &format!("setAlarm?time={time}"))
            .await;
        ids.insert(name, id);
    }
    assert!(app.stop().await.unwrap().success());
    assert!(
        (crate::lease::now_ms() as i64) < due,
        "the App stopped too late for the alarm to fall due afterwards"
    );

    let copier = rig
        .start(|cluster| copier_config(cluster, ("Room", true), DATE, false))
        .await;
    check_public_socket(rig.public).await;
    check_routes(&rig, &ids).await;
    check_refusals(&rig, &ids).await;
    for name in ["deleted", "cleared", "read", "unopened"] {
        let inspected = rig.inspect(&ids[name]).await;
        assert_eq!(
            inspected,
            (StatusCode::OK, json!({"empty": true})),
            "{name}"
        );
        let (status, body) = rig
            .ask(Method::POST, &format!("/export/{}", ids[name]))
            .await;
        assert_eq!((status, body.len()), (StatusCode::NO_CONTENT, 0), "{name}");
    }
    for name in ["values", "tables", "entries", "future", "overdue"] {
        let inspected = rig.inspect(&ids[name]).await;
        assert_eq!(
            inspected,
            (StatusCode::OK, json!({"empty": false})),
            "{name}"
        );
    }
    check_values(&rig.export(&ids["values"]).await);
    check_tables(&rig.export(&ids["tables"]).await);
    check_entries(&rig.export(&ids["entries"]).await);
    check_backpressure(&rig, &ids["large"], copier.pid().unwrap()).await;
    check_large(&rig.export(&ids["large"]).await);
    check_many(&rig.export(&ids["many"]).await);
    assert_eq!(rig.export(&ids["future"]).await.end.alarm, Some(future));
    while (crate::lease::now_ms() as i64) < due + 3_000 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for _ in 0..2 {
        assert_eq!(rig.export(&ids["overdue"]).await.end.alarm, Some(due));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(copier.stop().await.unwrap().success());
    // SQLite takes FTS5's check of an index against its content for a write. It leaves the same as
    // reading an object that needs none: workerd turns its log into a snapshot.
    let only_read = rig.kept(&ids["values"]).await;
    assert!(!only_read.is_empty());
    for name in ["tables", "drifted"] {
        assert_eq!(rig.kept(&ids[name]).await, only_read, "{name}");
    }

    // A Worker's date can be as old as it likes.
    let copier = rig
        .start(|cluster| copier_config(cluster, ("Plain", false), "2021-11-10", false))
        .await;
    check_without_sqlite(&rig, &ids, due).await;
    assert!(copier.stop().await.unwrap().success());

    let app = rig.start(|cluster| app_config(cluster).0).await;
    let fired = json!({"pending": null, "fired": [due]});
    for (class, name) in [("ROOM", "overdue"), ("PLAIN", "plain")] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        let alarms = loop {
            let (_, alarms) = rig.call(class, name, "alarms").await;
            if alarms["fired"] != json!([]) || tokio::time::Instant::now() > deadline {
                break alarms;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        assert_eq!(alarms, fired, "{name}");
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(rig.call("ROOM", "overdue", "alarms").await.1, fired);
    let (_, waiting) = rig.call("ROOM", "future", "alarms").await;
    assert_eq!(waiting, json!({"pending": future, "fired": []}));
    assert_eq!(rig.call("ROOM", "tables", "dump").await.1, tables_before);
    assert_eq!(rig.call("ROOM", "many", "keys").await.1, json!(10_001));
    assert!(app.stop().await.unwrap().success());
}

/// Whoever calls the App is told it is away.
async fn check_public_socket(public: SocketAddr) {
    for (method, host, path) in [
        (Method::GET, "shop", "/"),
        (Method::POST, "copier", "/export/00"),
        (Method::DELETE, "mail.example", "/ROOM/values/values?time=1"),
    ] {
        let stream = tokio::net::TcpStream::connect(public).await.unwrap();
        let (status, headers, _) = crate::http::request_with(stream, method, host, path, &[], None)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{host}{path}");
        assert!(headers.contains_key(RETRY_AFTER), "{host}{path}");
    }
}

async fn check_routes(rig: &Rig, ids: &BTreeMap<&str, String>) {
    let id = &ids["values"];
    let missing = StatusCode::NOT_FOUND;
    for (method, path, expected) in [
        (Method::GET, format!("/export/{id}"), missing),
        // Only an import's copier writes.
        (Method::POST, "/rehearse".into(), missing),
        (Method::POST, format!("/clear/{id}"), missing),
        (Method::POST, format!("/write/{id}"), missing),
        (Method::POST, format!("/export/{id}0"), missing),
        // Another class's object.
        (
            Method::POST,
            format!("/export/{}", ids["plain"]),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        assert_eq!(rig.ask(method, &path).await.0, expected, "{path}");
    }
}

async fn check_refusals(rig: &Rig, ids: &BTreeMap<&str, String>) {
    for (name, reason) in [
        (
            "contentless",
            r#"table "secret": a contentless FTS5 table can't be read back"#,
        ),
        (
            "reserved",
            r#"key "__organismd_import": organismd keeps this key for its imports"#,
        ),
        (
            "uncounted",
            r#"table "counted": its AUTOINCREMENT counter is no integer"#,
        ),
        (
            "hidden",
            r#"table "masks": its columns hide the rowid under all three of its names"#,
        ),
        (
            "drifted",
            "table \"docs\": its index differs from its content, from which an import would build it \
             again",
        ),
        (
            "surrogate-sql",
            "table \"odd\": its name or SQL is no UTF-8, as with an unpaired surrogate (shown as \
             U+FFFD)",
        ),
        (
            "surrogate-name",
            "view \"odd\u{fffd}\u{fffd}\u{fffd}\": its name or SQL is no UTF-8, as with an unpaired \
             surrogate (shown as U+FFFD)",
        ),
        (
            "surrogate-counter",
            "AUTOINCREMENT counter of \"\u{fffd}\u{fffd}\u{fffd}\": its name or SQL is no UTF-8, \
             as with an unpaired surrogate (shown as U+FFFD)",
        ),
    ] {
        let error = json!({"error": format!("object {}: {reason}", ids[name])});
        let expected = (StatusCode::UNPROCESSABLE_ENTITY, error);
        assert_eq!(rig.inspect(&ids[name]).await, expected);
        let (status, body) = rig
            .ask(Method::POST, &format!("/export/{}", ids[name]))
            .await;
        assert_eq!((status, serde_json::from_slice(&body).unwrap()), expected);
    }
    let (status, body) = rig.inspect(&ids["orphaned"]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let error = body["error"].as_str().unwrap();
    let reason = r#"table "docs": its index can't be compared with its content: no such table"#;
    assert!(error.contains(reason), "{error}");
    for (name, reason) in [
        ("request", r#"key "request": unsupported type Request"#),
        ("unreadable", UNREADABLE),
        ("surrogate", SURROGATE),
    ] {
        check_late_refusal(rig, &ids[name], reason).await;
    }
}

const SURROGATE: &str = "key \"\u{fffd}\u{fffd}\u{fffd}x\": it has an unpaired surrogate, \
                         shown here as U+FFFD";
const UNREADABLE: &str = "key \"né\u{1f600}xt\": its value can't be read: ";

/// A value is read only when it is its turn, so the object's lines end in the refusal.
async fn check_late_refusal(rig: &Rig, id: &str, reason: &str) {
    let (status, body) = rig.ask(Method::POST, &format!("/export/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    let last = body.split_inclusive(|byte| *byte == b'\n').next_back();
    let last: Value = serde_json::from_slice(last.unwrap()).unwrap();
    assert_eq!(last["control"], "error");
    let message = last["message"].as_str().unwrap();
    let expected = format!("object {id}: {reason}");
    assert!(message.starts_with(&expected), "{message}");
}

fn check_values(export: &Export) {
    let (columns, rows) = export.table("vals");
    assert_eq!(columns, ["id", "v"]);
    let values: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row[1].clone())
        .collect();
    let expected = json!([
        ["integer", "9007199254740993"],
        ["integer", "-9223372036854775808"],
        ["real", "Infinity"],
        ["real", "-Infinity"],
        ["real", "0.1"],
        ["real", "3"],
        ["text", "a\0b"],
        ["textBytes", "/0E="],
        ["text", "\u{feff}bom"],
        ["text", ""],
        ["blob", "AP8="],
        ["blob", ""],
        null,
        ["text", "5"],
        ["real", "-0"],
    ]);
    assert_eq!(Value::Array(values), expected);
    assert_eq!(export.end.alarm, None);
}

fn check_tables(export: &Export) {
    let (columns, rows) = export.table("wide");
    assert_eq!(columns.len(), 101);
    assert_eq!((columns[0], columns[100]), ("_rowid_", "c99"));
    let wide = |rowid: i64, base: i64| {
        let values = std::iter::once(rowid).chain((0..100).map(|i| base + i));
        Value::Array(values.map(integer).collect())
    };
    assert_eq!(rows, json!([wide(1, 0), wide(3, 2000)]));

    let (one, two) = (integer(1), integer(2));
    for (table, columns, rows) in [
        (
            "plain",
            vec!["_rowid_", "x"],
            json!([
                [integer(-3), text("minus three")],
                [integer(7), text("seven")]
            ]),
        ),
        (
            "named",
            vec!["_rowid_", "rowid", "quo\"te"],
            json!([[one, text("not the rowid"), one]]),
        ),
        (
            "owned",
            vec!["RowId", "oid", "_rowid_"],
            json!([[integer(4), integer(5), integer(6)]]),
        ),
        (
            "backwards",
            vec!["_rowid_", "id", "x"],
            json!([[integer(9), one, text("nine")]]),
        ),
        ("made", vec!["_rowid_", "a"], json!([[one, integer(21)]])),
        (
            "counted",
            vec!["id", "v"],
            json!([[one, text("one")], [two, text("two")]]),
        ),
        (
            "notes",
            vec!["_rowid_", "title", "body"],
            json!([[integer(3), text("hello"), text("a world")]]),
        ),
        (
            "docs_content",
            vec!["id", "body"],
            json!([[one, text("outside")]]),
        ),
        (
            "boxes",
            vec!["id", "low", "high", "label"],
            json!([
                [two, ["real", "0.5"], ["real", "1.5"], text("box")],
                [integer(7), ["real", "2"], ["real", "3"], text("last")]
            ]),
        ),
        ("ä_data", vec!["_rowid_", "x"], json!([[one, text("kept")]])),
        // The column's own collation takes "a" and "A" for one.
        (
            "pairs",
            vec!["a", "b"],
            json!([
                [text("A"), one],
                [text("a"), two],
                [text("a"), one],
                [text("b"), one]
            ]),
        ),
    ] {
        assert_eq!(export.table(table), (columns, rows), "{table}");
    }
    assert_eq!(export.tables.len(), 12);

    let schema = export.object["schema"].as_array().unwrap();
    let names: Vec<_> = schema
        .iter()
        .map(|entry| {
            let field = |name: &str| entry[name].as_str().unwrap();
            (field("type"), field("name"))
        })
        .collect();
    let expected = [
        ("table", "wide"),
        ("table", "pairs"),
        ("table", "plain"),
        ("table", "named"),
        ("table", "owned"),
        ("table", "backwards"),
        ("table", "made"),
        ("table", "counted"),
        ("index", "by_v"),
        ("view", "seen"),
        ("trigger", "bump"),
        ("table", "empty"),
        ("table", "notes"),
        ("table", "words"),
        ("table", "docs_content"),
        ("table", "docs"),
        ("table", "boxes"),
        ("table", "Ä"),
        ("table", "ä_data"),
    ];
    assert_eq!(names, expected);
    let made = "CREATE TABLE made(a, b AS (a * 2) STORED, c AS (a + 1))";
    assert_eq!(schema[6]["sql"], made);
    let settings = |name| {
        let entry = schema.iter().find(|entry| entry["name"] == name);
        entry.unwrap().get("settings")
    };
    let rank = json!([["rank", ["text", "bm25(10.0, 1.0)"]]]);
    assert_eq!(settings("notes"), Some(&rank));
    assert_eq!(settings("docs"), None);
    assert_eq!(export.object["sequence"], json!([["counted", "3"]]));
}

fn check_entries(export: &Export) {
    let expected = [
        (
            "bytes",
            r#"{"v":1,"root":["r",0],"nodes":[["V","Uint8Array",["r",1],0,2],["B","AQI=",null]]}"#,
        ),
        (
            "full fixed",
            r#"{"v":1,"root":["r",0],"nodes":[["V","DataView",["r",1],0,1],["B","AA==",1]]}"#,
        ),
        (
            "full tracking",
            r#"{"v":1,"root":["r",0],"nodes":[["V","Uint8Array",["r",1],0,null],["B","AA==",1]]}"#,
        ),
        (
            "loop",
            r#"{"v":1,"root":["r",0],"nodes":[["O",[["self",["r",0]]]]]}"#,
        ),
        (
            "map",
            r#"{"v":1,"root":["r",0],"nodes":[["M",[["when",["r",1]]]],["D",1767225600000]]}"#,
        ),
        ("nothing", r#"{"v":1,"root":["u"],"nodes":[]}"#),
        ("surrogate", r#"{"v":1,"root":"\ud800","nodes":[]}"#),
        // Keys that hold what a surrogate is replaced with.
        ("\u{fffd}", r#"{"v":1,"root":"replaced","nodes":[]}"#),
        (
            "\u{fffd}\u{fffd}\u{fffd}",
            r#"{"v":1,"root":"thrice","nodes":[]}"#,
        ),
    ];
    assert_eq!(export.keys(), expected);
}

/// A reader that stops holds the copier to the page it is at, not the object's 212 MiB.
async fn check_backpressure(rig: &Rig, id: &str, pid: u32) {
    let peak = || {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
        let kib = line.unwrap().trim().trim_end_matches(" kB");
        kib.parse::<u64>().unwrap() / 1024
    };
    // Opening the object reads its database back from the bucket.
    let inspected = rig.inspect(id).await;
    assert_eq!(inspected, (StatusCode::OK, json!({"empty": false})));
    let before = peak();
    let stream = tokio::net::UnixStream::connect(rig.operator())
        .await
        .unwrap();
    let request = axum::http::Request::post(format!("/export/{id}"))
        .header("host", "copier")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = crate::http::send_request(stream, request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let stalled = peak();
    drop(response);
    eprintln!("copier's peak memory: {before} MiB before, {stalled} MiB with a stalled reader");
    assert!(stalled < before + 100, "{before} MiB, then {stalled} MiB");
}

/// A page ends at every one of these keys.
fn check_large(export: &Export) {
    let (_, rows) = &export.tables["large"];
    let keys: Vec<_> = rows.iter().map(|row| json!([row[0], row[1]])).collect();
    let in_order = [
        json!(["real", "-Infinity"]),
        integer(5),
        json!(["real", "7.5"]),
        integer(9_007_199_254_740_993),
        text(""),
        text("5"),
        text("a"),
        text("a\0"),
        json!(["textBytes", "/w=="]),
        json!(["blob", ""]),
        json!(["blob", "NQ=="]),
    ];
    let expected: Vec<_> = in_order
        .iter()
        .flat_map(|key| [json!([key, integer(0)]), json!([key, integer(1)])])
        .collect();
    assert_eq!(keys, expected);
    let (_, newest) = &export.tables["newest"];
    let times: Vec<_> = newest.iter().map(|row| row[1].clone()).collect();
    assert_eq!(times, [3, 2, 1].map(integer));
    let (_, deep) = &export.tables["deep"];
    let last: Vec<_> = deep.iter().map(|row| row[98].clone()).collect();
    assert_eq!(last, [1, 2, 3].map(integer));
    assert_eq!(export.pages, rows.len() + newest.len() + 2);
}

fn check_many(export: &Export) {
    let (_, many) = &export.tables["many"];
    assert_eq!(many.len(), 25_000);
    let distinct: BTreeSet<_> = many.iter().map(Value::to_string).collect();
    assert_eq!(distinct.len(), 25_000);
    let (_, gaps) = &export.tables["gaps"];
    let rowids: Vec<_> = gaps.iter().map(|row| row[0].clone()).collect();
    let expected: Vec<_> = (1..=12_500).map(|i| integer(i * 6)).collect();
    assert_eq!(rowids, expected);
    let keys: BTreeSet<_> = export.keys.iter().collect();
    assert_eq!(keys.len(), 10_001);
}

async fn check_without_sqlite(rig: &Rig, ids: &BTreeMap<&str, String>, due: i64) {
    let plain = rig.export(&ids["plain"]).await;
    assert_eq!(plain.object["schema"], json!([]));
    let map = r#"{"v":1,"root":["r",0],"nodes":[["M",[["k",["i","1"]]]]]}"#;
    let first = r#"{"v":1,"root":"first","nodes":[]}"#;
    let one = r#"{"v":1,"root":1,"nodes":[]}"#;
    assert_eq!(plain.keys(), [("a", first), ("b", map), ("\u{fffd}", one)]);
    assert_eq!(plain.end.alarm, Some(due));
    let inspected = rig.inspect(&ids["plain-read"]).await;
    assert_eq!(inspected, (StatusCode::OK, json!({"empty": true})));
    check_late_refusal(rig, &ids["plain-unreadable"], UNREADABLE).await;
    check_late_refusal(rig, &ids["plain-surrogate"], SURROGATE).await;
}
