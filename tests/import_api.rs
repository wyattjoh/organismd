//! The upload of an import of Durable Objects, and every check of it that the App
//! needn't stop for. Each leaves the App's Instance as it was.

mod harness;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use harness::layouts::*;
use harness::{Daemon, DaemonConfig, Harness, TestBucket, http_get, wait_until};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);
const IMPORT: &str = "/apps/shop/durable-objects/Room/import";
/// An export of class Room of an App shop, which has the same key wherever the
/// App was just created.
const ROOM: &str = include_str!("../src/objects/fixtures/room.ndjson");

const STORES: &str = r#"
import { DurableObject } from "cloudflare:workers";
export class Room extends DurableObject {
  async put(value) { await this.ctx.storage.put("k", value); }
}
export class Plain {
  async fetch() { return new Response("plain"); }
}
export default {
  async fetch(request, env) {
    const id = new URL(request.url).searchParams.get("id");
    if (id) await env.ROOM.get(env.ROOM.idFromString(id)).put("held");
    return new Response("ok");
  },
};
"#;

/// Runs shop, and returns its address.
fn shop(daemon: &Daemon) -> String {
    daemon.create_app("shop");
    daemon.commit_artifact(
        "shop",
        json!({
            "module": { "name": "worker.js", "content": STORES },
            "config": {
                "compatibility_date": "2026-09-01",
                "durable_objects": { "bindings": [
                    { "name": "ROOM", "class_name": "Room" },
                    { "name": "PLAIN", "class_name": "Plain" },
                ] },
                "migrations": [{
                    "tag": "v1", "new_sqlite_classes": ["Room"], "new_classes": ["Plain"],
                }],
            },
        }),
    );
    serving(daemon, "shop")
}

trait Connection: Read + Write + Send {}
impl<T: Read + Write + Send> Connection for T {}

/// An answer, read to its end.
#[derive(Debug)]
struct Answer {
    status: u16,
    head: String,
    /// The one error, or each control line.
    lines: Vec<Value>,
}

impl Answer {
    fn of(&self, control: &str) -> Vec<&Value> {
        (self.lines.iter())
            .filter(|line| line["control"] == control)
            .collect()
    }

    /// The reason of an answer that isn't a success, or that holds one error.
    fn error(&self) -> &str {
        let error = self.lines.iter().find_map(|line| match self.status {
            200 => line["message"]
                .as_str()
                .filter(|_| line["control"] == "error"),
            _ => line["error"].as_str(),
        });
        error.unwrap_or_else(|| panic!("no error: {self:?}"))
    }

    /// That of a file that was refused once all of it was read.
    fn assert_refused(&self) {
        assert_eq!(self.status, 200, "{self:?}");
        let done = json!({ "control": "done", "started": true });
        assert_eq!(self.lines.last(), Some(&done), "{self:?}");
    }
}

/// A request whose body is still to be sent.
fn open(daemon: &Daemon, token: Option<&str>, path: &str, length: usize) -> Box<dyn Connection> {
    open_with(daemon, token, path, length, "")
}

/// The same with further `headers`, each ending in CRLF.
fn open_with(
    daemon: &Daemon,
    token: Option<&str>,
    path: &str,
    length: usize,
    headers: &str,
) -> Box<dyn Connection> {
    let auth = token.map(|token| format!("Authorization: Bearer {token}\r\n"));
    let mut stream: Box<dyn Connection> = match token {
        Some(_) => {
            let stream = TcpStream::connect(daemon.remote.unwrap()).unwrap();
            stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            Box::new(stream)
        }
        None => {
            let stream = UnixStream::connect(&daemon.socket).unwrap();
            stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            Box::new(stream)
        }
    };
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\n{}{headers}Content-Length: {length}\r\n\r\n",
        auth.unwrap_or_default()
    )
    .unwrap();
    stream
}

fn answer(mut stream: Box<dyn Connection>) -> Answer {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).expect("read the answer");
    let text = String::from_utf8(bytes).unwrap();
    let (head, mut rest) = text.split_once("\r\n\r\n").expect("a whole head");
    let head = head.to_ascii_lowercase();
    let mut body = String::new();
    if head.contains("transfer-encoding: chunked") {
        while let Some((size, chunk)) = rest.split_once("\r\n") {
            let size = usize::from_str_radix(size, 16).unwrap();
            body.push_str(&chunk[..size]);
            rest = &chunk[size + 2..];
        }
    } else {
        body.push_str(rest);
    }
    Answer {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        lines: (body.lines())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect(),
        head,
    }
}

fn import(daemon: &Daemon, path: &str, file: &[u8]) -> Answer {
    let mut stream = open(daemon, None, path, file.len());
    stream.write_all(file).unwrap();
    answer(stream)
}

fn pid(daemon: &Daemon) -> Value {
    let pid = app(daemon, "shop")["instances"][0]["pid"].clone();
    assert!(pid.is_u64(), "{pid}");
    pid
}

/// Asserts that no upload has a name, and that the last one's place is free, so
/// that its file is gone too.
fn assert_nothing_staged(daemon: &Daemon) {
    let directory = daemon.data_dir.join("imports");
    let named: Vec<_> = std::fs::read_dir(directory).unwrap().collect();
    assert!(named.is_empty(), "{named:?}");
    wait_until("the place of the last upload", TIMEOUT, || {
        (import(daemon, IMPORT, b"").status != 503).then_some(())
    });
}

/// An upload of [`ROOM`] that organismd reads, and waits for the rest of.
fn begin(daemon: &Daemon, token: Option<&str>) -> Box<dyn Connection> {
    begin_of(daemon, token, ROOM.len())
}

/// The same, which says that it has `length` bytes.
fn begin_of(daemon: &Daemon, token: Option<&str>, length: usize) -> Box<dyn Connection> {
    let expect = "Expect: 100-continue\r\n";
    let mut stream = open_with(daemon, token, IMPORT, length, expect);
    const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
    let mut asked = [0; CONTINUE.len()];
    stream.read_exact(&mut asked).unwrap();
    assert_eq!(asked, CONTINUE, "{}", String::from_utf8_lossy(&asked));
    stream.write_all(&ROOM.as_bytes()[..1000]).unwrap();
    stream
}

fn hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};

    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The digest of an import of all of `file` to the class of `key`, as organismd
/// records it.
fn plan_digest(file: &str, key: &str) -> String {
    let field = |line: &str, name: &str| {
        let (_, rest) = line.split_once(&format!("\"{name}\":\"")).unwrap();
        rest.split_once('"').unwrap().0.to_owned()
    };
    let mut bytes = field(file.lines().last().unwrap(), "sha256").into_bytes();
    bytes.extend((key.len() as u64).to_le_bytes());
    bytes.extend(key.as_bytes());
    bytes.push(0);
    for object in file
        .lines()
        .filter(|line| line.starts_with("{\"kind\":\"object\","))
    {
        let id = field(object, "id");
        bytes.extend((0..32).map(|at| u8::from_str_radix(&id[2 * at..2 * at + 2], 16).unwrap()));
    }
    hex(&bytes)
}

/// A whole export of one object of Room, with one value of so many bytes.
fn with_value(bytes: usize) -> Vec<u8> {
    let lines: Vec<&str> = ROOM.split_inclusive('\n').collect();
    let object: Value = serde_json::from_str(lines[1]).unwrap();
    let id = object["id"].as_str().unwrap();
    let value = "x".repeat(bytes);
    let entries = format!(r#"[["k",{{"v":1,"root":"{value}","nodes":[]}}]]"#);
    let sha256 = hex(entries.as_bytes());
    let file = [
        lines[0].replace(r#""objects":4"#, r#""objects":1"#),
        format!("{{\"kind\":\"object\",\"id\":\"{id}\",\"schema\":[],\"sequence\":[]}}\n"),
        format!("{{\"kind\":\"kv\",\"entries\":{entries},\"sha256\":\"{sha256}\"}}\n"),
        format!(
            "{{\"kind\":\"objectEnd\",\"id\":\"{id}\",\"rows\":0,\"keys\":1,\"alarm\":null}}\n"
        ),
    ]
    .concat();
    let sha256 = hex(file.as_bytes());
    let end = format!(
        "{{\"kind\":\"end\",\"objects\":1,\"rows\":0,\"keys\":1,\"sha256\":\"{sha256}\"}}\n"
    );
    [file, end].concat().into_bytes()
}

#[test]
fn a_cut_damaged_or_unknown_file_never_stops_the_app() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    shop(&daemon);
    let before = pid(&daemon);

    let last_line = ROOM.trim_end().rfind('\n').unwrap() + 1;
    let damaged = ROOM.replacen("9007199254740993", "9007199254740992", 1);
    for (what, file, reason) in [
        (
            "cut in a line",
            &ROOM[..ROOM.len() / 2],
            "isn't the whole export",
        ),
        (
            "cut between two lines",
            &ROOM[..last_line],
            "isn't the whole export",
        ),
        ("damaged", &damaged, "damaged"),
        (
            "more after its end",
            &format!("{ROOM}x"),
            "goes on after its end",
        ),
    ] {
        for query in ["", "?check=true"] {
            let answer = import(&daemon, &format!("{IMPORT}{query}"), file.as_bytes());
            answer.assert_refused();
            assert!(answer.error().contains(reason), "{what}: {answer:?}");
            assert!(answer.of("plan").is_empty(), "{what}: {answer:?}");
        }
    }
    let other_format = ROOM.replacen("\"format\":1", "\"format\":2", 1);
    let other_key = ROOM.replacen("cells:v1:4:shop:Room", "cells:v1:4:blog:Room", 1);
    let names = "{\"control\":\"name\",\"name\":\"a\"}\n";
    for (file, status, reason) in [
        ("", 400, "before the first line"),
        ("hello\n", 400, "isn't the header"),
        (names, 400, "isn't the header"),
        (&other_format, 400, "format 2"),
        (&other_key, 409, "cells:v1:4:blog:Room"),
    ] {
        let answer = import(&daemon, IMPORT, file.as_bytes());
        assert_eq!(answer.status, status, "{answer:?}");
        assert!(answer.error().contains(reason), "{answer:?}");
    }
    let plain = "/apps/shop/durable-objects/Plain/import";
    for (path, status, reason) in [
        ("/apps/blog/durable-objects/Room/import", 404, "blog"),
        ("/apps/shop/durable-objects/Hall/import", 404, "Hall"),
        (plain, 409, "SQLite"),
        (&format!("{IMPORT}?worker=web"), 404, "web"),
        (&format!("{IMPORT}?force=true"), 400, "query"),
    ] {
        let answer = import(&daemon, path, ROOM.as_bytes());
        assert_eq!(answer.status, status, "{path}: {answer:?}");
        assert!(answer.error().contains(reason), "{path}: {answer:?}");
    }
    let mut stream = UnixStream::connect(&daemon.socket).unwrap();
    write!(
        stream,
        "POST {IMPORT} HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
    )
    .unwrap();
    assert_eq!(answer(Box::new(stream)).status, 411);

    assert_nothing_staged(&daemon);
    assert_eq!(pid(&daemon), before);
    assert!(record(&bucket, "shop").get("copying").is_none());
}

/// What an import may change: the objects' files and the App's record.
fn stored_objects(bucket: &TestBucket) -> (Vec<String>, Value) {
    (bucket.keys("shop/v1/do/"), record(bucket, "shop"))
}

#[test]
fn check_writes_nothing_and_never_stops_the_app() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = shop(&daemon);
    let ids: Vec<Value> = (ROOM.lines())
        .filter(|line| line.starts_with("{\"kind\":\"object\""))
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].clone())
        .collect();
    let id = ids[1].as_str().unwrap();
    let path = format!("{IMPORT}?check=true");
    let answer = import(&daemon, &path, ROOM.as_bytes());
    answer.assert_refused();
    assert_eq!(answer.of("plan")[0]["mayHoldData"], 0, "{answer:?}");
    assert!(answer.of("refusal").is_empty(), "{answer:?}");
    assert!(answer.of("error").is_empty(), "{answer:?}");

    assert_eq!(http_get(&address, &format!("/?id={id}")).0, 200);
    wait_until("the object's files", TIMEOUT, || {
        let keys = bucket.keys("shop/v1/do/");
        keys.iter().any(|key| key.contains(id)).then_some(())
    });
    let (before, objects) = (pid(&daemon), stored_objects(&bucket));
    let answer = import(&daemon, &path, ROOM.as_bytes());
    answer.assert_refused();
    assert_eq!(answer.lines[0]["phase"], "checking", "{answer:?}");
    let plan = answer.of("plan")[0];
    let counts = ["objects", "rows", "keys", "mayHoldData"].map(|field| plan[field].clone());
    assert_eq!(counts, [4, 34, 6, 1].map(Value::from), "{plan}");
    let refusals = answer.of("refusal");
    assert_eq!(refusals.len(), 1, "{answer:?}");
    assert_eq!(refusals[0]["reason"], "holdsData");
    assert_eq!(refusals[0]["id"], id);

    let answer = import(&daemon, &format!("{path}&replace=true"), ROOM.as_bytes());
    answer.assert_refused();
    assert!(answer.of("refusal").is_empty(), "{answer:?}");
    let plan = answer.of("plan")[0];
    assert_eq!(plan["mayHoldData"], 1, "{plan}");
    assert!(plan["notices"].to_string().contains(id), "{plan}");

    // Names lead to objects of the file, or are refused.
    let named = format!("{{\"control\":\"name\",\"name\":\"nobody\"}}\n{ROOM}");
    let answer = import(&daemon, &format!("{path}&names=true"), named.as_bytes());
    answer.assert_refused();
    let refusals = answer.of("refusal");
    let has = |reason: &str| refusals.iter().any(|line| line["reason"] == reason);
    assert!(has("unknownName") && has("unnamed"), "{answer:?}");

    assert_eq!(stored_objects(&bucket), objects);
    assert_eq!(pid(&daemon), before);
    assert_nothing_staged(&daemon);
}

#[test]
fn a_check_of_an_app_that_an_import_left_stopped_says_so() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    shop(&daemon);
    daemon.stop();
    let mut marked = record(&bucket, "shop");
    marked["copying"] = json!({
        "id": "0a",
        "class": { "script": "shop", "className": "Room" },
        "operation": "import",
        "writing": { "plan": "0b", "objects": 4, "done": 1 },
    });
    bucket.put("_organism/apps/shop.json", &marked.to_string());
    let held = |daemon: &Daemon| {
        wait_for_app(daemon, "shop", "held", TIMEOUT, |app| {
            let reason = app["startError"].as_str()?;
            reason.contains("at least 1 of 4").then_some(())
        });
    };
    let check = |daemon: &Daemon, query: &str| {
        let answer = import(
            daemon,
            &format!("{IMPORT}?check=true{query}"),
            ROOM.as_bytes(),
        );
        assert_eq!(answer.of("plan").len(), 1, "{answer:?}");
        let done = answer.of("done")[0];
        assert_eq!(done["started"], false, "{answer:?}");
        let held = done["held"].as_str().unwrap();
        assert!(held.contains("at least 1 of 4"), "{held}");
        assert_no_instance(daemon, "shop");
        answer
    };
    let mut daemon = harness.daemon(&bucket);
    held(&daemon);
    let other = check(&daemon, "");
    assert!(other.error().contains("another import"), "{other:?}");
    daemon.stop();

    marked["copying"]["writing"]["plan"] = json!(plan_digest(ROOM, "cells:v1:4:shop:Room"));
    bucket.put("_organism/apps/shop.json", &marked.to_string());
    let daemon = harness.daemon(&bucket);
    held(&daemon);
    let same = check(&daemon, "");
    assert!(same.of("error").is_empty(), "{same:?}");
    assert!(same.of("refusal").is_empty(), "{same:?}");
    let other = check(&daemon, "&replace=true");
    assert!(other.error().contains("other options"), "{other:?}");
}

#[test]
fn one_upload_at_a_time_and_none_without_disk_space() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    shop(&daemon);
    let before = pid(&daemon);
    let first = begin(&daemon, None);
    let second = import(&daemon, IMPORT, ROOM.as_bytes());
    assert_eq!(second.status, 503, "{second:?}");
    assert!(second.head.contains("\r\nretry-after: "), "{second:?}");
    // A client that leaves makes room.
    drop(first);
    assert_nothing_staged(&daemon);
    let check = import(&daemon, &format!("{IMPORT}?check=true"), ROOM.as_bytes());
    check.assert_refused();
    assert_eq!(pid(&daemon), before);
    daemon.stop();

    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            env: vec![("ORGANISM_TEST_FREE_BYTES".into(), (1 << 30).to_string())],
            ..DaemonConfig::default()
        },
    );
    serving(&daemon, "shop");
    let before = pid(&daemon);
    let refused = import(&daemon, IMPORT, ROOM.as_bytes());
    assert_eq!(refused.status, 507, "{refused:?}");
    assert!(refused.error().contains("1024 MiB"), "{refused:?}");
    assert_eq!(pid(&daemon), before);
    assert_nothing_staged(&daemon);
}

/// There is one place, which a client that always sends a little would keep.
#[test]
fn an_upload_that_takes_too_long_loses_its_place() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let config = DaemonConfig {
        env: vec![("ORGANISM_TEST_UPLOAD_MS".into(), "2000".into())],
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    shop(&daemon);
    // The second is given 17 minutes, had it the bytes that it declares.
    for length in [ROOM.len(), 64 << 20] {
        let began = Instant::now();
        let mut stream = begin_of(&daemon, None, length);
        for byte in &ROOM.as_bytes()[1000..1025] {
            // organismd may have hung up already.
            let _ = stream.write_all(&[*byte]);
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(answer(stream).status, 408, "{length}");
        // Long before the 30 seconds that it may pause for.
        assert!(began.elapsed() < Duration::from_secs(15), "{length}");
        assert_nothing_staged(&daemon);
    }
}

#[test]
fn an_app_made_anew_during_its_upload_is_not_told_of() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    shop(&daemon);
    let mut stream = begin(&daemon, None);
    assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 204);
    daemon.create_app("shop");
    stream.write_all(&ROOM.as_bytes()[1000..]).unwrap();
    let answer = answer(stream);
    answer.assert_refused();
    assert!(answer.error().contains("App shop"), "{answer:?}");
    assert!(answer.of("plan").is_empty(), "{answer:?}");
}

/// Each client reads only once it has sent everything.
#[test]
fn a_refusal_reaches_a_client_that_still_uploads() {
    const TOKEN: &str = "test-import-token";
    let harness = Harness::start();
    let bucket = harness.bucket();
    let config = DaemonConfig {
        api_token: Some(TOKEN.into()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    shop(&daemon);
    let other_key = ROOM.replacen("cells:v1:4:shop:Room", "cells:v1:4:blog:Room", 1);
    let chunk = vec![b'x'; 1 << 20];
    const MISSING: &str = "/apps/blog/durable-objects/Room/import";
    for (token, path, status) in [
        (None, IMPORT, 409),
        (None, MISSING, 404),
        (Some(TOKEN), IMPORT, 409),
        (Some(TOKEN), MISSING, 404),
        (Some("no-such-token"), IMPORT, 401),
    ] {
        let mut stream = open(&daemon, token, path, other_key.len() + 64 * chunk.len());
        stream.write_all(other_key.as_bytes()).unwrap();
        for _ in 0..64 {
            stream.write_all(&chunk).expect("it is still read");
        }
        assert_eq!(answer(stream).status, status, "{path}");
    }
    assert_nothing_staged(&daemon);
}

#[test]
fn the_end_of_its_token_or_of_organismd_ends_an_upload() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let config = DaemonConfig {
        api_token: Some(String::new()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config);
    shop(&daemon);
    let token = daemon.mint(json!({ "name": "admin", "role": "admin" }));
    let stream = begin(&daemon, Some(&token.value));
    let path = format!("/api-tokens/{}", token.id);
    assert_eq!(daemon.request("DELETE", &path, None).0, 204);
    assert_eq!(answer(stream).status, 401);
    assert_nothing_staged(&daemon);

    let stream = begin(&daemon, None);
    let began = Instant::now();
    daemon.stop();
    // It doesn't wait for the rest.
    let took = began.elapsed();
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(answer(stream).status, 503);
}

/// Needs a delegated cgroup v2 subtree, so it runs only where an operator
/// provides one (`ORGANISM_TEST_CGROUP=1`).
#[test]
fn a_ceiling_too_small_for_the_file_is_refused_with_the_one_to_set() {
    if std::env::var("ORGANISM_TEST_CGROUP").as_deref() != Ok("1") {
        eprintln!("SKIPPED: set ORGANISM_TEST_CGROUP=1 with a delegated cgroup v2 subtree");
        return;
    }
    let harness = Harness::start();
    let bucket = harness.bucket();
    let config = DaemonConfig {
        limits_mode: Some("cgroup".into()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    shop(&daemon);
    let patch = |memory: u64| {
        let (status, body) =
            daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": memory })));
        assert_eq!(status, 200, "{body}");
        serving(&daemon, "shop");
    };
    patch(256);
    let before = pid(&daemon);
    // 160 MB, and 19 for each MiB of the value with what is around it.
    let file = with_value(8 << 20);
    for query in ["", "?check=true"] {
        let answer = import(&daemon, &format!("{IMPORT}{query}"), &file);
        answer.assert_refused();
        assert!(answer.error().contains("--memory-mb 313"), "{answer:?}");
    }
    assert_eq!(pid(&daemon), before);
    patch(313);
    let answer = import(&daemon, &format!("{IMPORT}?check=true"), &file);
    answer.assert_refused();
    assert!(answer.of("error").is_empty(), "{answer:?}");
}
