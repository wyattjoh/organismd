//! The copier's modules on real workerd, over objects that a Worker wrote to the same disk.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, Method, Request, StatusCode, header::RETRY_AFTER};
use http_body_util::BodyExt as _;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdout, Command};

use super::modules;
use crate::objects::check::check;
use crate::objects::ids::Ids;
use crate::objects::{End, FORMAT, Header};
use crate::token::sha256_hex;

const DATE: &str = "2026-09-01";
const RUN: &str = "0123456789abcdef0123456789abcdef";
const OTHER_RUN: &str = "fedcba9876543210fedcba9876543210";
const SEED: [u8; 32] = [7; 32];
const KEY: &str = "cloudflare:v1:shop:Room";

#[test]
fn the_main_module_exports_every_class_as_the_copier() {
    let modules = modules(&["Room", "_Lobby$2", "class"]).unwrap();
    let names: Vec<_> = modules.iter().map(|module| module.name).collect();
    assert_eq!(
        names,
        ["worker.js", "cloudflare.js", "copier.js", "codec.js"]
    );
    assert_eq!(
        modules[0].source,
        "export { default, CloudflareCopier as Room, CloudflareCopier as _Lobby$2, \
         CloudflareCopier as class } from \"./cloudflare.js\";\n"
    );
    // Nothing of an import's code, and nothing that logs.
    for module in &modules {
        assert!(!module.source.contains("write.js"), "{}", module.name);
        assert!(!module.source.contains("console."), "{}", module.name);
    }
}

#[test]
fn a_class_name_that_is_no_plain_identifier_is_refused() {
    for name in ["default", "", "2nd", "a-b", "a b", "Zoë", "x }; evil(); {"] {
        let error = modules(&["Room", name]).err().expect(name).to_string();
        assert!(error.contains(&format!("{name:?}")), "{error}");
    }
}

/// The disk that the Worker and then the copier run on.
struct Disk(tempfile::TempDir);

impl Disk {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("storage")).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    /// Writes a service of `modules`, the main one first.
    fn worker(
        &self,
        name: &str,
        modules: &[(&str, &str)],
        date: &str,
        flags: &[&str],
        rest: &str,
    ) -> String {
        std::fs::create_dir_all(self.path().join(name)).unwrap();
        let modules: Vec<_> = modules
            .iter()
            .map(|(module, source)| {
                std::fs::write(self.path().join(name).join(module), source).unwrap();
                format!(r#"(name = "{module}", esModule = embed "{name}/{module}")"#)
            })
            .collect();
        format!(
            r#"(name = "{name}", worker = (modules = [{}], compatibilityDate = "{date}",
            compatibilityFlags = {}, {rest}))"#,
            modules.join(", "),
            json!(flags),
        )
    }

    /// The Worker, which keeps both classes' objects on the disk.
    fn app(&self, date: &str) -> String {
        self.worker(
            "app",
            &[("app.js", include_str!("tests/app.js"))],
            date,
            &[],
            &format!(
                r#"{}, bindings = [(name = "ROOM", durableObjectNamespace = "Room"),
                (name = "LOBBY", durableObjectNamespace = "Lobby")]"#,
                NAMESPACES
            ),
        )
    }

    /// The copier as it is uploaded for `run`, with `objects` as its namespace's binding.
    fn copier(&self, name: &str, run: &str, date: &str, objects: &str) -> String {
        let modules = modules(&["Room", "Lobby"]).unwrap();
        let modules: Vec<_> = modules
            .iter()
            .map(|module| (module.name, module.source.as_ref()))
            .collect();
        // As the client adds it.
        let flags: &[&str] = if date < "2024-04-03" { &["rpc"] } else { &[] };
        let public = crate::token::hex(key(&SEED).public_key().as_ref());
        self.worker(
            name,
            &modules,
            date,
            flags,
            &format!(
                r#"{NAMESPACES}, bindings = [
                (name = "ORGANISM_OBJECTS", durableObjectNamespace = {objects}),
                (name = "ORGANISM_RUN", text = "{run}"),
                (name = "ORGANISM_KEY", text = "{public}")]"#
            ),
        )
    }

    /// Serves `services`, each but the disk on a socket of its own name.
    async fn serve(&self, services: &[(&str, String)]) -> Workerd {
        let sockets: Vec<_> = services
            .iter()
            .map(|(name, _)| {
                format!(
                    r#"(name = "{name}", address = "127.0.0.1:0", http = (), service = "{name}")"#
                )
            })
            .collect();
        let services: Vec<_> = services
            .iter()
            .map(|(_, service)| service.as_str())
            .collect();
        let config = format!(
            r#"using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (v8Flags = {}, services = [{},
  (name = "storage", disk = (path = "{}", writable = true))], sockets = [{}]);
"#,
            // Cloudflare bounds the heap, without which V8 collects late.
            json!(["--max-old-space-size=256"]),
            services.join(",\n"),
            self.path().join("storage").display(),
            sockets.join(", "),
        );
        let path = self.path().join("config.capnp");
        std::fs::write(&path, config).unwrap();
        Workerd::start(path, self.path().join("stderr"), services.len()).await
    }
}

const NAMESPACES: &str = r#"durableObjectNamespaces = [
    (className = "Room", uniqueKey = "room-key", enableSql = true),
    (className = "Lobby", uniqueKey = "lobby-key", enableSql = true)],
    durableObjectStorage = (localDisk = "storage")"#;

struct Workerd {
    child: Child,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr: PathBuf,
    ports: Vec<(String, u16)>,
}

/// What a request was answered with.
struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

fn key(seed: &[u8]) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(seed).unwrap()
}

/// The signature the client makes of a request.
fn signature(seed: &[u8], path: &str, body: &[u8]) -> String {
    let signed = format!("{path}\n{}", sha256_hex(body));
    crate::token::hex(key(seed).sign(signed.as_bytes()).as_ref())
}

const SIGNATURE: HeaderName = HeaderName::from_static("organism-signature");

impl Workerd {
    async fn start(config: PathBuf, stderr: PathBuf, sockets: usize) -> Self {
        let mut child = Command::new(crate::workerd::locate().unwrap())
            .args(["serve", "--experimental", "--control-fd=1"])
            .arg(config)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut ports = Vec::new();
        while ports.len() < sockets {
            let line = tokio::time::timeout(Duration::from_secs(30), stdout.next_line())
                .await
                .expect("workerd listens")
                .unwrap()
                .unwrap_or_else(|| {
                    panic!("{}", std::fs::read_to_string(&stderr).unwrap_or_default())
                });
            let event: Value = serde_json::from_str(&line).unwrap();
            if event["event"] == "listen" {
                let port = event["port"].as_u64().unwrap() as u16;
                ports.push((event["socket"].as_str().unwrap().into(), port));
            }
        }
        Self {
            child,
            stdout,
            stderr,
            ports,
        }
    }

    async fn connect(&self, socket: &str) -> TcpStream {
        let (_, port) = self.ports.iter().find(|(name, _)| name == socket).unwrap();
        TcpStream::connect(("127.0.0.1", *port)).await.unwrap()
    }

    async fn send(
        &self,
        socket: &str,
        method: Method,
        path: &str,
        headers: &[(HeaderName, String)],
        body: Vec<u8>,
    ) -> Answer {
        let stream = self.connect(socket).await;
        let answer =
            crate::http::request_with(stream, method, "shop", path, headers, Some(body.into()));
        let (status, headers, body) = tokio::time::timeout(Duration::from_secs(60), answer)
            .await
            .unwrap()
            .unwrap();
        Answer {
            status,
            headers,
            body: body.to_vec(),
        }
    }

    /// Calls the Worker, which answers with what its object did.
    async fn app(&self, path: &str) -> Value {
        let answer = self.send("app", Method::GET, path, &[], Vec::new()).await;
        let body = String::from_utf8_lossy(&answer.body);
        assert_eq!(answer.status, StatusCode::OK, "{path}: {body}");
        answer.json()
    }

    /// Asks the copier as the client does.
    async fn ask(&self, operation: &str, body: Value) -> Answer {
        let path = format!("/__organism/{RUN}/{operation}");
        let body = body.to_string().into_bytes();
        let headers = [(SIGNATURE, signature(&SEED, &path, &body))];
        let answer = self
            .send("copier", Method::POST, &path, &headers, body)
            .await;
        assert_eq!(answer.headers["organism-copier"], RUN);
        answer
    }

    /// The copier's IDs of the objects of `names`.
    async fn ids(&self, names: &[&str]) -> Vec<String> {
        let answer = self.ask("ids", json!({"names": names})).await;
        assert_eq!(answer.status, StatusCode::OK);
        serde_json::from_value(answer.json()["ids"].clone()).unwrap()
    }

    /// The lines of the object `name`, whose ID on Cloudflare is `id`.
    async fn export(&self, id: &str, name: &str) -> Vec<u8> {
        let as_id = Ids::new(KEY).of_name(name).to_string();
        let answer = self.ask("export", json!({"id": id, "as": as_id})).await;
        let body = String::from_utf8_lossy(&answer.body);
        assert_eq!(answer.status, StatusCode::OK, "{body}");
        answer.body
    }

    /// Stops it, and answers with all it wrote besides its control messages.
    async fn stop(mut self) -> String {
        let pid = self.child.id().unwrap() as libc::pid_t;
        // SAFETY: the child is ours and hasn't been waited for.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let mut output = String::new();
        let mut rest = self.stdout.into_inner();
        let ended = async {
            rest.read_to_string(&mut output).await.unwrap();
            self.child.wait().await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(30), ended)
            .await
            .expect("workerd stops");
        output.push_str(&std::fs::read_to_string(self.stderr).unwrap());
        output
    }
}

/// The export of `objects`, each by name, as the client puts it in a file.
fn file(objects: &[(&str, Vec<u8>)], date: &str) -> Vec<u8> {
    let header = Header {
        format: FORMAT,
        class: "Room".into(),
        unique_key: KEY.into(),
        sqlite: true,
        compatibility_date: date.into(),
        compatibility_flags: Vec::new(),
        workerd: "cloudflare".into(),
        objects: objects.len() as u64,
    };
    let mut file = crate::objects::line(&header).unwrap();
    let (mut rows, mut keys) = (0, 0);
    for (_, lines) in objects {
        let last = lines.split_inclusive(|byte| *byte == b'\n').next_back();
        let end: Value = serde_json::from_slice(last.unwrap()).unwrap();
        assert_eq!(end["kind"], "objectEnd", "{end}");
        rows += end["rows"].as_u64().unwrap();
        keys += end["keys"].as_u64().unwrap();
        file.extend_from_slice(lines);
    }
    let end = End {
        objects: objects.len() as u64,
        rows,
        keys,
        sha256: sha256_hex(&file),
    };
    file.extend(crate::objects::line(&end).unwrap());
    file
}

fn records(lines: &[u8]) -> Vec<Value> {
    let lines = lines.split_inclusive(|byte| *byte == b'\n');
    lines
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

/// What `seed` wrote, as the file has it.
fn assert_seeded(lines: &[u8], name: &str, alarm: i64) {
    let id = Ids::new(KEY).of_name(name).to_string();
    let records = records(lines);
    let [object, rows, kv, end] = &records[..] else {
        panic!("{records:?}");
    };
    assert_eq!(
        (&object["kind"], &object["id"]),
        (&json!("object"), &json!(id))
    );
    assert_eq!(
        object["schema"],
        json!([
            {"type": "table", "name": "notes", "sql":
                "CREATE TABLE notes(id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT, raw BLOB)"},
            {"type": "index", "name": "notes_body",
                "sql": "CREATE INDEX notes_body ON notes(body)"},
        ])
    );
    assert_eq!(object["sequence"], json!([["notes", "2"]]));
    assert_eq!(rows["columns"], json!(["id", "body", "raw"]));
    assert_eq!(
        rows["rows"],
        json!([
            [["integer", "1"], ["text", "first"], ["blob", "AP8="]],
            [["integer", "2"], null, ["blob", ""]],
        ])
    );
    assert_eq!(
        kv["entries"],
        json!([
            ["count", {"v": 1, "root": 3, "nodes": []}],
            ["greeting", {"v": 1, "root": "hi", "nodes": []}],
            ["map", {"v": 1, "root": ["r", 0], "nodes": [["M", [["k", ["i", "1"]]]]]}],
        ])
    );
    assert_eq!(
        *end,
        json!({"kind": "objectEnd", "id": id, "rows": 2, "keys": 3, "alarm": alarm})
    );
}

#[tokio::test]
#[ignore = "requires pinned workerd; run explicitly in the Linux test shard"]
async fn the_copier_exports_a_class_and_leaves_every_object_and_alarm_to_the_app() {
    let disk = Disk::new();
    let app = disk.serve(&[("app", disk.app(DATE))]).await;
    app.app("/ROOM/seeded/seed").await;
    app.app("/ROOM/due/seed").await;
    let mut ids = Vec::new();
    for name in ["seeded", "due", "untouched"] {
        ids.push(app.app(&format!("/ROOM/{name}/id")).await);
    }
    let now = crate::lease::now_ms() as i64;
    let (due, later) = (now + 4_000, now + 3_600_000);
    app.app(&format!("/ROOM/seeded/setAlarm?time={later}"))
        .await;
    app.app(&format!("/ROOM/due/setAlarm?time={due}")).await;
    app.app(&format!("/LOBBY/due/setAlarm?time={due}")).await;
    let before = app.app("/ROOM/seeded/dump").await;
    // So that a silent copier below means something.
    app.app("/log").await;
    assert!(app.stop().await.contains("THE-APP-LOGS"));

    let jobs = disk.worker(
        "jobs",
        &[("jobs.js", include_str!("tests/jobs.js"))],
        DATE,
        &["experimental", "service_binding_extra_handlers"],
        r#"bindings = [(name = "COPIER", service = "copier")]"#,
    );
    let copier = disk.copier("copier", RUN, DATE, r#""Room""#);
    let copier = disk.serve(&[("copier", copier), ("jobs", jobs)]).await;
    assert_eq!(
        json!(copier.ids(&["seeded", "due", "untouched"]).await),
        json!(ids)
    );
    let ids: Vec<_> = ids.iter().map(|id| id.as_str().unwrap()).collect();

    let delivered = copier
        .send("jobs", Method::GET, "/", &[], Vec::new())
        .await
        .json();
    assert_eq!(
        delivered["queued"]["retryBatch"],
        json!({"retry": true, "delaySeconds": 300})
    );
    assert_eq!(delivered["scheduled"]["outcome"], "ok", "{delivered}");

    for (id, empty) in [(ids[0], false), (ids[1], false), (ids[2], true)] {
        let answer = copier.ask("inspect", json!({"id": id})).await;
        assert_eq!(answer.json(), json!({"empty": empty}), "{id}");
    }
    let as_id = Ids::new(KEY).of_name("untouched").to_string();
    let answer = copier
        .ask("export", json!({"id": ids[2], "as": as_id}))
        .await;
    assert_eq!(
        (answer.status, answer.body.len()),
        (StatusCode::NO_CONTENT, 0)
    );
    for (operation, body) in [
        ("export", json!({"id": ids[0], "as": "x"})),
        ("export", json!({"id": ids[0], "as": ["0".repeat(64)]})),
        ("inspect", json!({"id": "00"})),
        ("ids", json!({"names": vec!["x"; 1001]})),
        ("ids", json!({"names": [1]})),
        ("write", json!({"id": ids[0]})),
    ] {
        let answer = copier.ask(operation, body).await;
        assert_eq!(
            answer.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{operation}"
        );
        assert!(answer.json()["error"].is_string());
    }

    // The copier's alarm handler runs, and the time it ran for is kept.
    while (crate::lease::now_ms() as i64) < due + 2_000 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let seeded = copier.export(ids[0], "seeded").await;
    assert_seeded(&seeded, "seeded", later);
    let overdue = copier.export(ids[1], "due").await;
    assert_seeded(&overdue, "due", due);
    let file = file(&[("seeded", seeded), ("due", overdue)], DATE);
    let checked = check(Cursor::new(file)).unwrap();
    assert_eq!(
        (checked.end.objects, checked.end.rows, checked.end.keys),
        (2, 4, 6)
    );
    assert_eq!(copier.stop().await, "");

    let app = disk.serve(&[("app", disk.app(DATE))]).await;
    assert_eq!(app.app("/ROOM/seeded/dump").await, before);
    for path in ["/ROOM/due/dump", "/LOBBY/due/dump"] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        let dump = loop {
            let dump = app.app(path).await;
            if dump["fired"] != json!([]) || tokio::time::Instant::now() > deadline {
                break dump;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        assert_eq!(dump["alarm"], Value::Null, "{path}");
        let fired = dump["fired"].as_array().unwrap();
        assert_eq!(fired.len(), 1, "{path}");
        assert!(fired[0].as_i64().unwrap() > due, "{path}: {dump}");
    }
    app.stop().await;
}

#[tokio::test]
#[ignore = "requires pinned workerd; run explicitly in the Linux test shard"]
async fn only_a_signed_request_reaches_an_object_and_only_one_that_runs_this_copier() {
    let disk = Disk::new();
    let app = disk.serve(&[("app", disk.app(DATE))]).await;
    let mut ids = Vec::new();
    for class in ["ROOM", "LOBBY"] {
        let id = app.app(&format!("/{class}/here/id")).await;
        ids.push(id.as_str().unwrap().to_owned());
    }
    app.stop().await;

    // A copier whose objects still run the Worker's classes, and one whose run another copier's do.
    for (objects, reason) in [
        (
            r#"(className = "Room", serviceName = "app")"#,
            "can't be reached",
        ),
        (
            r#"(className = "Lobby", serviceName = "app")"#,
            "can't be reached",
        ),
        (
            r#"(className = "Room", serviceName = "other")"#,
            "doesn't run this copier yet",
        ),
    ] {
        let copier = disk.copier("copier", RUN, DATE, objects);
        let other = disk.copier("other", OTHER_RUN, DATE, r#""Room""#);
        let services = [
            ("copier", copier),
            ("app", disk.app(DATE)),
            ("other", other),
        ];
        let workerd = disk.serve(&services).await;
        let id = &ids[usize::from(objects.contains("Lobby"))];

        let path = format!("/__organism/{RUN}/inspect");
        let body = json!({"id": id}).to_string().into_bytes();
        let good = signature(&SEED, &path, &body);
        let other_path = format!("/__organism/{OTHER_RUN}/inspect");
        let mut oversized = body.clone();
        oversized.resize((1 << 20) + 1, b' ');
        for (method, path, signed, body) in [
            (Method::GET, "/", None, Vec::new()),
            (Method::GET, path.as_str(), Some(good.clone()), Vec::new()),
            (Method::POST, &path, None, body.clone()),
            (Method::POST, &path, Some("00".repeat(64)), body.clone()),
            (Method::POST, &path, Some("zz".into()), body.clone()),
            (
                Method::POST,
                &path,
                Some(signature(&[8; 32], &path, &body)),
                body.clone(),
            ),
            // Signed for another body, and for another path.
            (Method::POST, &path, Some(good.clone()), b"{}".to_vec()),
            (
                Method::POST,
                &format!("/__organism/{RUN}/export"),
                Some(good.clone()),
                body.clone(),
            ),
            (
                Method::POST,
                &other_path,
                Some(signature(&SEED, &other_path, &body)),
                body.clone(),
            ),
            (
                Method::POST,
                &path,
                Some(signature(&SEED, &path, &oversized)),
                oversized.clone(),
            ),
        ] {
            let headers: Vec<_> = signed
                .map(|signed| (SIGNATURE, signed))
                .into_iter()
                .collect();
            let size = body.len();
            let answer = workerd.send("copier", method, path, &headers, body).await;
            assert_eq!(
                answer.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{path} {size}"
            );
            assert_eq!(answer.headers["organism-copier"], RUN);
            assert!(answer.headers.contains_key(RETRY_AFTER));
            assert_eq!(answer.body, b"down for a copy\n");
        }
        let untouched = json!({"constructed": 0, "handled": 0});
        assert_eq!(workerd.app("/count").await, untouched);

        for operation in ["inspect", "export"] {
            let answer = workerd
                .ask(operation, json!({"id": id, "as": "0".repeat(64)}))
                .await;
            assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE, "{objects}");
            let error = answer.json()["error"].as_str().unwrap().to_owned();
            assert!(error.contains(reason), "{objects}: {error}");
        }
        assert_eq!(workerd.app("/count").await["handled"], 0, "{objects}");
        assert_eq!(workerd.stop().await, "", "{objects}");
    }
}

#[tokio::test]
#[ignore = "requires pinned workerd; run explicitly in the Linux test shard"]
async fn another_worker_bound_to_the_class_reads_no_object_without_a_signature() {
    let disk = Disk::new();
    let app = disk.serve(&[("app", disk.app(DATE))]).await;
    app.app("/ROOM/here/seed").await;
    let mut ids = Vec::new();
    for name in ["here", "there"] {
        let id = app.app(&format!("/ROOM/{name}/id")).await;
        ids.push(id.as_str().unwrap().to_owned());
    }
    app.stop().await;

    let direct = disk.worker(
        "direct",
        &[("direct.js", include_str!("tests/direct.js"))],
        DATE,
        &[],
        r#"bindings = [(name = "ROOM",
            durableObjectNamespace = (className = "Room", serviceName = "copier"))]"#,
    );
    let copier = disk.copier("copier", RUN, DATE, r#""Room""#);
    let workerd = disk.serve(&[("copier", copier), ("direct", direct)]).await;
    let call = async |call: Value| {
        let body = call.to_string().into_bytes();
        let answer = workerd
            .send("direct", Method::POST, "/", &[], body)
            .await
            .json();
        (answer["status"].as_u64(), answer)
    };
    let as_id = "0".repeat(64);
    let path = format!("/__organism/{RUN}/export");
    let body = json!({"id": ids[0], "as": as_id}).to_string();
    let good = signature(&SEED, &path, body.as_bytes());
    let others = signature(&[8; 32], &path, body.as_bytes());
    let signed = |id: &str, path: &str, signature: &str| json!({"id": id, "method": "__organismCopy", "args": [path, signature], "signed": body});

    // What the command signed reaches the object it is for.
    let (status, answer) = call(signed(&ids[0], &path, &good)).await;
    assert_eq!(status, Some(200), "{answer}");
    assert!(answer["body"].as_str().unwrap().contains("first"));

    let inspect = format!("/__organism/{RUN}/inspect");
    for (args, expected) in [
        (signed(&ids[0], &path, &others), 403),
        (signed(&ids[0], &path, ""), 403),
        (signed(&ids[0], &inspect, &good), 403),
        (signed(&ids[1], &path, &good), 422),
        (
            json!({"id": ids[0], "method": "__organismCopy", "args": [path, good, body]}),
            403,
        ),
        (
            json!({"id": ids[0], "method": "__organismCopy", "args": [path]}),
            403,
        ),
    ] {
        let (status, answer) = call(args).await;
        assert_eq!(status, Some(expected), "{answer}");
        assert!(!answer.to_string().contains("first"), "{answer}");
    }
    // The run alone, which every answer of the Worker shows.
    let run = json!({"id": ids[0], "method": "__organismCopy", "args": [RUN, "export", as_id]});
    let (status, answer) = call(run).await;
    assert_eq!((status, &answer["run"]), (None, &json!(RUN)), "{answer}");
    // Nor anything else of the object.
    for (method, args) in [("copier", json!([])), ("alarm", json!([{}]))] {
        let (_, answer) = call(json!({"id": ids[0], "method": method, "args": args})).await;
        assert!(answer["error"].is_string(), "{method}: {answer}");
    }
    assert_eq!(workerd.stop().await, "");
}

#[tokio::test]
#[ignore = "requires pinned workerd; run explicitly in the Linux test shard"]
async fn a_large_object_is_streamed_as_fast_as_it_is_read() {
    let disk = Disk::new();
    let app = disk.serve(&[("app", disk.app(DATE))]).await;
    app.app("/ROOM/large/large").await;
    app.stop().await;
    let copier = disk.copier("copier", RUN, DATE, r#""Room""#);
    let copier = disk.serve(&[("copier", copier)]).await;
    let id = copier.ids(&["large"]).await.remove(0);
    let answer = copier.ask("inspect", json!({"id": id})).await;
    assert_eq!(answer.json(), json!({"empty": false}));

    let pid = copier.child.id().unwrap();
    let peak = || {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
        let kib = line.unwrap().trim().trim_end_matches(" kB");
        kib.parse::<u64>().unwrap() / 1024
    };
    let before = peak();
    let as_id = Ids::new(KEY).of_name("large").to_string();
    let path = format!("/__organism/{RUN}/export");
    let body = json!({"id": id, "as": as_id}).to_string();
    let request = Request::post(&path)
        .header("host", "shop")
        .header(SIGNATURE, signature(&SEED, &path, body.as_bytes()))
        .body(Body::from(body))
        .unwrap();
    let response = crate::http::send_request(copier.connect("copier").await, request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let stalled = peak();
    eprintln!("copier's peak memory: {before} MiB before, {stalled} MiB with a stalled reader");
    assert!(stalled < before + 100, "{before} MiB, then {stalled} MiB");

    let lines = tokio::time::timeout(Duration::from_secs(60), response.into_body().collect())
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    // Over 640 MiB of blobs, each a third longer as base64.
    assert!(lines.len() > 800 << 20, "{} bytes", lines.len());
    let after = peak();
    eprintln!("copier's peak memory: {after} MiB once all was read");
    // However large the object: kept whole, its lines alone would be over 800 MiB.
    assert!(after < before + 500, "{before} MiB, then {after} MiB");
    let checked = check(Cursor::new(file(&[("large", lines.to_vec())], DATE))).unwrap();
    assert_eq!(checked.end.rows, 640);
    assert_eq!(copier.stop().await, "");
}

#[tokio::test]
#[ignore = "requires pinned workerd; run explicitly in the Linux test shard"]
async fn a_worker_with_an_old_compatibility_date_is_copied_too() {
    // A Worker's date can be as old as it likes.
    const OLD: &str = "2021-11-10";
    let disk = Disk::new();
    let app = disk.serve(&[("app", disk.app(OLD))]).await;
    app.app("/ROOM/seeded/seed").await;
    let later = crate::lease::now_ms() as i64 + 3_600_000;
    app.app(&format!("/ROOM/seeded/setAlarm?time={later}"))
        .await;
    let before = app.app("/ROOM/seeded/dump").await;
    app.stop().await;

    let copier = disk.copier("copier", RUN, OLD, r#""Room""#);
    let copier = disk.serve(&[("copier", copier)]).await;
    let id = copier.ids(&["seeded"]).await.remove(0);
    let seeded = copier.export(&id, "seeded").await;
    assert_seeded(&seeded, "seeded", later);
    check(Cursor::new(file(&[("seeded", seeded)], OLD))).unwrap();
    assert_eq!(copier.stop().await, "");

    let app = disk.serve(&[("app", disk.app(OLD))]).await;
    assert_eq!(app.app("/ROOM/seeded/dump").await, before);
    app.stop().await;
}
