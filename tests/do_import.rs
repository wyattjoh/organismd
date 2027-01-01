//! The import of a class's Durable Objects: what the App finds of them, what is
//! refused, and what an import that was cut short leaves: a mark in its App's
//! record, which decides whether the next organismd starts the App or holds it
//! until the same import has completed it.

mod harness;

use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::layouts::*;
use harness::stores::*;
use harness::{
    Daemon, DaemonConfig, Harness, Ndjson, TestBucket, counter, http_get, now_ms, only_worker,
    signal, wait_until,
};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);
const REASON: &str = "App shop stays stopped: an import of its Counter objects ended after at least 12 of 40: organismd stopped meanwhile. Run the same import again, or `organismctl do shop discard`.";

/// Runs App shop, asked once, and marks it as an organismd does that is killed
/// during an import, before its first write or with `writing` after it.
fn interrupted(harness: &Harness, bucket: &TestBucket, writing: Option<Value>) {
    let mut daemon = harness.daemon(bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "1".into()));
    daemon.stop();
    let mut record = record(bucket, "shop");
    record["copying"] = json!({
        "id": "0a",
        "class": { "script": "shop", "className": "Counter" },
        "operation": "import",
    });
    if let Some(writing) = writing {
        record["copying"]["writing"] = writing;
    }
    bucket.put("_organism/apps/shop.json", &record.to_string());
}

fn writing() -> Value {
    json!({ "plan": "0b", "objects": 40, "done": 12 })
}

/// Waits until shop is held for good, and not for a lease.
fn wait_held(daemon: &harness::Daemon) {
    wait_for_app(daemon, "shop", "held", TIMEOUT, |app| {
        (app["startError"] == REASON).then_some(())
    });
    assert_no_instance(daemon, "shop");
}

#[test]
fn an_import_that_wrote_nothing_is_cleared_and_the_app_serves() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    interrupted(&harness, &bucket, None);
    let daemon = harness.daemon(&bucket);
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "2".into()));
    let record = record(&bucket, "shop");
    assert!(record.get("copying").is_none(), "{record}");
    let view = app(&daemon, "shop");
    assert!(view.get("copying").is_none(), "{view}");
    assert!(view.get("startError").is_none(), "{view}");
}

#[test]
fn a_held_app_says_why_and_refuses_changes_but_not_a_delete() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    interrupted(&harness, &bucket, Some(writing()));
    // Only Apps with credentials of their own rotate any.
    let identity = age::x25519::Identity::generate().to_string();
    let config = || DaemonConfig {
        storage_credentials: Some(json!({ "mode": "prefix", "backend": "seaweedfs" })),
        secrets_identity: Some(identity.expose_secret().to_owned()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    wait_held(&daemon);
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config());
    wait_held(&daemon);

    let view = app(&daemon, "shop");
    let copying = json!({
        "class": { "script": "shop", "className": "Counter" },
        "operation": "import",
        "failed": "organismd stopped meanwhile",
        "objects": 40,
        "objectsDone": 12,
    });
    assert_eq!(view["copying"], copying);
    let commit = only_worker("shop", view["artifact"].as_str().unwrap());
    for (method, path, body) in [
        ("POST", "/apps/shop/commit", Some(commit)),
        (
            "PATCH",
            "/apps/shop",
            Some(json!({ "recordRequests": false })),
        ),
        (
            "PATCH",
            "/apps/shop",
            Some(json!({ "protect": false, "storageWarnAtMb": 1 })),
        ),
        (
            "PATCH",
            "/apps/shop",
            Some(json!({ "memoryMb": 256, "env": {} })),
        ),
        ("POST", "/apps/shop/storage-credentials/rotate", None),
        (
            "POST",
            "/apps/shop/durable-objects/Counter/export?worker=shop",
            None,
        ),
        (
            "POST",
            "/apps/shop/d1/main/query",
            Some(json!({ "sql": "SELECT 1" })),
        ),
    ] {
        let (status, response) = daemon.request(method, path, body);
        assert_eq!(status, 409, "{method} {path}: {response}");
        assert_eq!(response["error"], REASON, "{method} {path}");
    }
    let summary = "import of Counter in Worker shop (failed, at least 12 of 40 objects written)";
    let stopped = format!("shop: stopped for the {summary}");
    for (args, expected) in [
        (vec!["status"], stopped.as_str()),
        (vec!["app", "show", "shop"], summary),
    ] {
        let output = daemon.organismctl(&args);
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains(expected), "{args:?}: {text}");
        assert!(text.contains(REASON), "{args:?}: {text}");
    }
    assert_eq!(record(&bucket, "shop")["copying"]["writing"], writing());
    assert_no_instance(&daemon, "shop");

    // Protection holds there too, and can still be turned off.
    let protect = |on: bool| {
        let (status, view) = daemon.request("PATCH", "/apps/shop", Some(json!({ "protect": on })));
        assert_eq!(status, 200, "{view}");
        assert_eq!(view["startError"], REASON, "{view}");
    };
    protect(true);
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 409, "{response}");
    let error = response["error"].as_str().unwrap();
    assert!(error.contains("--protect off"), "{response}");
    assert_eq!(record(&bucket, "shop")["copying"]["writing"], writing());
    protect(false);
    assert_no_instance(&daemon, "shop");

    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}");
    assert_eq!(bucket.keys("shop/"), Vec::<String>::new());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "1".into()));
}

#[test]
fn a_delete_whose_tombstone_is_refused_leaves_the_app_held() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    interrupted(&harness, &bucket, Some(writing()));
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    wait_held(&daemon);
    let write = format!("PUT /{}/_organism/apps/shop.json", bucket.name);
    proxy.refuse_first_matching(&write);
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{response}");
    wait_held(&daemon);
    let view = app(&daemon, "shop");
    assert_eq!(view["deleting"], false, "{view}");
    let stored = record(&bucket, "shop");
    assert_eq!(stored["copying"]["writing"], writing(), "{stored}");
    assert!(stored.get("deleting").is_none(), "{stored}");

    // Nor does one whose every repair is refused too.
    proxy.refuse_matching(Some(&write));
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{response}");
    assert_no_instance(&daemon, "shop");
    assert_eq!(app(&daemon, "shop")["startError"], REASON);
    assert_eq!(record(&bucket, "shop")["copying"]["writing"], writing());
    daemon.stop();
    proxy.refuse_matching(None);
    let daemon = harness.daemon_with(&bucket, config());
    wait_held(&daemon);
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}");
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 404);
}

#[test]
fn a_held_app_takes_a_new_memory_limit_and_stays_held() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    interrupted(&harness, &bucket, Some(writing()));
    let mut daemon = harness.daemon(&bucket);
    wait_held(&daemon);
    let before = record(&bucket, "shop");
    let change = Some(json!({ "memoryMb": 256 }));
    let (status, view) = daemon.request("PATCH", "/apps/shop", change);
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["memoryMb"], 256, "{view}");
    assert_eq!(view["startError"], REASON, "{view}");
    assert_no_instance(&daemon, "shop");

    daemon.stop();
    let daemon = harness.daemon(&bucket);
    wait_held(&daemon);
    assert_eq!(app(&daemon, "shop")["memoryMb"], 256);
    let after = record(&bucket, "shop");
    assert_eq!(after["app"]["memoryMb"], 256, "{after}");
    for field in ["copying", "generation", "version", "deployed"] {
        assert_eq!(after[field], before[field], "{field}");
    }
}

const IMPORT: &str = "/apps/shop/durable-objects/Room/import";

/// The lines of an export of class `class` of an App that `fill` was given,
/// in an Organism of its own.
fn exported(harness: &Harness, class: &str, fill: impl Fn(&str)) -> Vec<Vec<u8>> {
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    fill(&store_app(&daemon));
    let path = format!("/apps/shop/durable-objects/{class}/export");
    let (file, control) = rest(&mut open(&daemon, &path));
    assert_eq!(control.last().unwrap()["started"], true, "{control:?}");
    checked(&file);
    file
}

/// Rooms a to d with little, and one of `mib` MiB.
fn some_rooms(harness: &Harness, mib: usize) -> Vec<Vec<u8>> {
    exported(harness, "Room", |address| {
        for name in ["a", "b", "c", "d"] {
            ask(address, &format!("/put?name={name}&key=k&value={name}"));
        }
        grow(address, "big", mib);
    })
}

/// The file with each line that `change` changed, and its digests right again.
fn changed(file: &[Vec<u8>], change: impl Fn(&mut Value)) -> Vec<Vec<u8>> {
    let (end, lines) = file.split_last().unwrap();
    let mut lines: Vec<Vec<u8>> = (lines.iter())
        .map(|line| {
            let value: Value = serde_json::from_slice(line).unwrap();
            let mut new = value.clone();
            change(&mut new);
            if new == value {
                return line.clone();
            }
            // Its first bytes say what a line is.
            let kind = new.as_object_mut().unwrap().remove("kind").unwrap();
            let rest = new.to_string();
            format!("{{\"kind\":{kind},{}\n", &rest[1..]).into_bytes()
        })
        .collect();
    let digest = <sha2::Sha256 as sha2::Digest>::digest(lines.concat());
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let end: Value = serde_json::from_slice(end).unwrap();
    let end = format!(
        "{{\"kind\":\"end\",\"objects\":{},\"rows\":{},\"keys\":{},\"sha256\":\"{digest}\"}}\n",
        end["objects"], end["rows"], end["keys"]
    );
    lines.push(end.into_bytes());
    lines
}

fn send(daemon: &Daemon, path: &str, file: &[Vec<u8>]) -> Ndjson {
    Ndjson::send_local(&daemon.socket, path, &file.concat(), EXPORT_TIMEOUT)
}

fn lines(stream: &mut Ndjson) -> Vec<Value> {
    std::iter::from_fn(|| stream.next_value()).collect()
}

/// Imports the file whole, after which the App has started, and returns
/// what `imported` says.
fn import(daemon: &Daemon, path: &str, file: &[Vec<u8>]) -> Value {
    let control = lines(&mut send(daemon, path, file));
    let [.., imported, done] = &control[..] else {
        panic!("{control:?}");
    };
    let started = json!({ "control": "done", "started": true });
    assert_eq!(*done, started, "{control:?}\n{}", daemon.logs());
    assert_eq!(imported["control"], "imported", "{control:?}");
    imported.clone()
}

/// The reasons and messages of an import that is refused, after which the App
/// serves again.
fn refused_import(daemon: &Daemon, path: &str, file: &[Vec<u8>]) -> Vec<(String, String)> {
    let control = lines(&mut send(daemon, path, file));
    let done = control.last().unwrap();
    assert_eq!(
        *done,
        json!({ "control": "done", "started": true }),
        "{control:?}"
    );
    assert!(
        control.iter().all(|line| line["phase"] != "writing"),
        "{control:?}"
    );
    (control.iter())
        .filter(|line| line["control"] == "refusal")
        .map(|line| {
            let text = |field: &str| line[field].as_str().unwrap().to_owned();
            (text("reason"), text("message"))
        })
        .collect()
}

/// Checks that shop's rooms are those of the file, line for line.
fn assert_same(daemon: &Daemon, path: &str, file: &[Vec<u8>]) {
    let (now, control) = rest(&mut open(daemon, path));
    assert_eq!(control.last().unwrap()["started"], true, "{control:?}");
    assert!(now == file, "another export differs");
}

/// The namespaces that shop's Prefix has objects of.
fn namespaces(bucket: &TestBucket) -> std::collections::BTreeSet<String> {
    (bucket.keys("shop/v1/do/").iter())
        .map(|key| key.split('/').nth(3).unwrap().to_owned())
        .collect()
}

fn copying(daemon: &Daemon) -> Value {
    app(daemon, "shop")["copying"].clone()
}

/// Waits until the import has sent `more` MiB further to the copier, which is
/// then within the big room.
fn wait_within(daemon: &Daemon, more: u64) {
    let from = copying(daemon)["bytes"].as_u64().unwrap_or(0);
    wait_until("the big room to be half written", TIMEOUT, || {
        let now = copying(daemon);
        assert_ne!(now["phase"], "finishing", "{now}");
        let bytes = now["bytes"].as_u64()?;
        (now["phase"] == "writing" && bytes >= from + (more << 20)).then_some(())
    });
}

#[test]
fn an_import_into_another_organism_is_read_by_the_apps_own_class() {
    let harness = Harness::start();
    let at = now_ms() + 3_600_000;
    let fresh = std::cell::RefCell::new(String::new());
    let file = exported(&harness, "Room", |address| {
        let columns: Vec<String> = (0..100).map(|index| format!("c{index}")).collect();
        let numbers: Vec<String> = (0..100).map(|index| index.to_string()).collect();
        for statement in [
            format!("CREATE TABLE wide ({})", columns.join(",")),
            format!("INSERT INTO wide VALUES ({})", numbers.join(",")),
            "CREATE TABLE keyed (a TEXT PRIMARY KEY, b) WITHOUT ROWID".into(),
            "INSERT INTO keyed VALUES ('x', 9007199254740993), ('y', x'00ff'), ('z', 1e999)".into(),
            "CREATE TABLE counted (id INTEGER PRIMARY KEY AUTOINCREMENT, body)".into(),
            "INSERT INTO counted (id, body) VALUES (41, 'kept'), (42, 'gone')".into(),
            "DELETE FROM counted WHERE id = 42".into(),
            "CREATE INDEX bodies ON counted (body)".into(),
            "CREATE VIEW kept AS SELECT body FROM counted".into(),
            "CREATE TRIGGER twice AFTER INSERT ON counted WHEN new.body <> 'twice' BEGIN INSERT INTO counted (body) VALUES ('twice'); END".into(),
            "CREATE VIRTUAL TABLE words USING fts5(body)".into(),
            "INSERT INTO words VALUES ('red lamp')".into(),
            "CREATE TABLE hen (id INTEGER PRIMARY KEY, egg REFERENCES egg(id))".into(),
            "CREATE TABLE egg (id INTEGER PRIMARY KEY, hen REFERENCES hen(id))".into(),
            "INSERT INTO hen VALUES (1, NULL)".into(),
            "INSERT INTO egg VALUES (1, 1)".into(),
            "UPDATE hen SET egg = 1".into(),
        ] {
            sql(address, "first", &statement);
        }
        ask(address, "/put?name=first&key=k&value=v");
        ask(address, &format!("/arm?name=first&at={at}"));
        let id = ask(address, "/fresh").as_str().unwrap().to_owned();
        ask(address, &format!("/put?id={id}&key=k&value=fresh"));
        fresh.replace(id);
    });
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    ask(&address, "/put?name=other&key=k&value=kept");
    let before = namespaces(&bucket);

    let imported = import(&daemon, IMPORT, &file);
    assert_eq!(imported["objects"], 2, "{imported}");
    assert_eq!(
        (&imported["keys"], &imported["skipped"]),
        (&json!(2), &json!(0))
    );
    // Nothing is left of the object that it was tried in.
    assert_eq!(namespaces(&bucket), before);
    let check = |daemon: &Daemon| {
        let address = serving(daemon, "shop");
        let count = |table: &str| {
            let rows = sql(
                &address,
                "first",
                &format!("SELECT count(*) AS n FROM {table}"),
            );
            rows[0]["n"].as_u64().unwrap()
        };
        assert_eq!(count("words('red')"), 1);
        assert_eq!(count("keyed"), 3);
        // The trigger didn't run, and now does.
        let counted = count("counted");
        sql(
            &address,
            "first",
            "INSERT INTO counted (body) VALUES ('new')",
        );
        assert_eq!(count("counted"), counted + 2);
        let id = fresh.borrow();
        assert_eq!(ask(&address, &format!("/get?id={id}&key=k")), "fresh");
        assert_eq!(ask(&address, "/get?name=first&key=k"), "v");
        assert_eq!(ask(&address, "/get?name=other&key=k"), "kept");
        assert_eq!(ask(&address, "/armed?name=first"), at);
        counted
    };
    assert_eq!(check(&daemon), 1);
    let record = record(&bucket, "shop");
    assert!(record.get("copying").is_none(), "{record}");
    // On another disk, which has none of it.
    daemon.stop();
    let daemon = harness.daemon(&bucket);
    assert_eq!(check(&daemon), 3);
}

#[test]
fn a_class_without_sqlite_is_imported() {
    let harness = Harness::start();
    let file = exported(&harness, "Plain", |address| {
        ask(address, "/plain?name=a&key=k&value=v");
    });
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    store_app(&daemon);
    let imported = import(&daemon, "/apps/shop/durable-objects/Plain/import", &file);
    assert_eq!(imported["keys"], 1);
    let address = serving(&daemon, "shop");
    assert_eq!(ask(&address, "/plain?name=a&key=k")["text"], "v");
    assert_same(&daemon, "/apps/shop/durable-objects/Plain/export", &file);
}

#[test]
fn no_app_code_runs_and_alarms_fire_once_afterwards() {
    let harness = Harness::start();
    let file = exported(&harness, "Room", |address| {
        for (name, at) in [("a", 1), ("b", 2), ("c", 3)] {
            let at = now_ms() + at * 3_600_000;
            ask(address, &format!("/arm?name={name}&at={at}"));
        }
        grow(address, "big", 48);
    });
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    store_app(&daemon);
    // In the order of the file, so the first is written before it is due, and
    // falls due while the big room is.
    let alarms: Vec<u64> = (file.iter())
        .filter_map(|line| serde_json::from_slice::<Value>(line).unwrap()["alarm"].as_u64())
        .collect();
    let (soon, late, overdue) = (now_ms() + 15_000, now_ms() + 3_600_000, now_ms() - 60_000);
    let file = changed(&file, |line| {
        for (was, at) in alarms.iter().zip([soon, late, overdue]) {
            if line["alarm"] == *was {
                line["alarm"] = json!(at);
            }
        }
    });
    let mut stream = send(&daemon, IMPORT, &file);
    stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "opening");
    let stopped = now_ms();
    stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "writing");
    proxy.response_delay(Duration::from_millis(500));
    stream.until(Duration::from_secs(120), |line| {
        line["phase"] == "finishing"
    });
    proxy.response_delay(Duration::ZERO);
    let written = now_ms();
    assert!(
        soon < written,
        "the alarm wasn't due while the App was stopped"
    );
    assert_eq!(lines(&mut stream).last().unwrap()["started"], true);
    let early: Vec<_> = (runs(&bucket).into_iter())
        .filter(|(_, at)| (stopped..written).contains(at))
        .collect();
    assert!(early.is_empty(), "{early:?}");
    let address = serving(&daemon, "shop");
    // For what time each alarm ran.
    let ran = || {
        let keys = bucket.keys("shop/buckets/files/fired/").into_iter();
        let mut times: Vec<u64> = keys
            .map(|key| bucket.get(&key).unwrap().parse().unwrap())
            .collect();
        times.sort();
        times
    };
    wait_until("both alarms", TIMEOUT, || (ran().len() >= 2).then_some(()));
    // Long enough for a second run.
    std::thread::sleep(Duration::from_secs(5));
    let ran = ran();
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(ran.contains(&soon), "{ran:?}, not {soon}");
    // workerd sets none in the past.
    let other = ran.iter().find(|at| **at != soon).unwrap();
    assert!((stopped..written).contains(other), "{ran:?}");
    let armed = ["a", "b", "c"].map(|name| ask(&address, &format!("/armed?name={name}")));
    assert!(armed.contains(&json!(late)), "{armed:?}");
}

#[test]
fn what_the_app_cannot_take_is_refused_before_any_write() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let file = exported(&harness, "Room", |address| {
        for name in ["a", "b", "c"] {
            sql(address, name, &format!("CREATE TABLE {name} (x)"));
        }
        ask(address, "/put?name=d&key=k&value=theirs");
    });
    let address = store_app(&daemon);
    ask(&address, "/put?name=d&key=k&value=ours");
    let before = namespaces(&bucket);
    let objects = || {
        let keys = bucket.keys("shop/v1/do/").into_iter();
        let objects = keys.map(|key| key.split('/').take(5).collect::<Vec<_>>().join("/"));
        objects.collect::<std::collections::BTreeSet<_>>()
    };
    let held = objects();
    let file = changed(&file, |line| {
        let Some(entry) = line.get_mut("schema").and_then(|schema| schema.get_mut(0)) else {
            return;
        };
        entry["sql"] = json!(match entry["name"].as_str().unwrap() {
            "a" => "CREATE TABLE a (x); DROP TABLE a",
            "b" => "CREATE TABLE b AS SELECT 1 AS x",
            _ => return,
        });
    });
    let mut refusals = refused_import(&daemon, IMPORT, &file);
    refusals.sort();
    let [data, a, b] = &refusals[..] else {
        panic!("{refusals:?}");
    };
    assert!(
        data.0 == "holdsData" && data.1.contains("holds data"),
        "{data:?}"
    );
    assert!(a.0 == "schema" && b.0 == "schema", "{refusals:?}");
    let both = format!("{} {}", a.1, b.1);
    assert!(
        both.contains(r#"table "a""#) && both.contains(r#"table "b""#),
        "{both}"
    );
    let logs = daemon.logs();
    assert!(
        logs.contains("failed: the import was refused for 3 reasons"),
        "{logs}"
    );
    assert!(!logs.contains(r#"table "a""#), "{logs}");

    assert_eq!(namespaces(&bucket), before);
    assert_eq!(objects(), held);
    let record = record(&bucket, "shop");
    assert!(record.get("copying").is_none(), "{record}");
    let address = serving(&daemon, "shop");
    assert_eq!(ask(&address, "/get?name=d&key=k"), "ours");

    // With `replace` the object in the way is emptied.
    let good = some_rooms(&harness, 8);
    sql(&address, "d", "CREATE TABLE gone (x)");
    import(&daemon, &format!("{IMPORT}?replace=true"), &good);
    assert_same(&daemon, EXPORT, &good);
}

/// Hall has another unique key than Room, so only its name leads to an object.
#[test]
fn objects_move_to_another_class_by_their_names() {
    let harness = Harness::start();
    let later = now_ms() + 3_600_000;
    let file = exported(&harness, "Room", |address| {
        ask(address, "/put?name=lamp&key=k&value=theirs");
        sql(address, "lamp", "CREATE TABLE notes (body)");
        sql(address, "lamp", "INSERT INTO notes VALUES ('red')");
        ask(address, "/put?name=caf%C3%A9%20%22x%22&key=k&value=quoted");
        ask(
            address,
            &format!("/arm?name=caf%C3%A9%20%22x%22&at={later}"),
        );
        let id = ask(address, "/fresh").as_str().unwrap().to_owned();
        ask(address, &format!("/put?id={id}&key=k&value=nameless"));
    });
    let named = |names: &[&str]| -> Vec<Vec<u8>> {
        let lines = (names.iter()).map(|name| {
            format!("{{\"control\":\"name\",\"name\":{}}}\n", json!(name)).into_bytes()
        });
        lines.chain(file.iter().cloned()).collect()
    };
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    ask(&address, "/hall/put?name=other&key=k&value=kept");
    ask(&address, "/hall/put?name=lamp&key=old&value=ours");
    ask(&address, &format!("/hall/arm?name=lamp&at={later}"));
    ask(
        &address,
        "/hall/sql?name=lamp&q=CREATE%20TABLE%20gone%20(x)",
    );
    let path = "/apps/shop/durable-objects/Hall/import?names=true";

    // Both are known from the file alone, so the App goes on.
    let pid = workerd_pid(&daemon);
    let refusals = refused_import(&daemon, path, &named(&["lamp", "ghost"]));
    let reasons: Vec<_> = refusals.iter().map(|(reason, _)| reason.as_str()).collect();
    assert_eq!(
        reasons,
        ["unknownName", "unnamed", "unnamed"],
        "{refusals:?}"
    );
    assert!(refusals[0].1.contains("ghost"), "{refusals:?}");
    assert_eq!(workerd_pid(&daemon), pid);

    let path = format!("{path}&skipUnnamed=true");
    let upload = named(&["lamp", "café \"x\""]);
    let control = lines(&mut send(&daemon, &path, &upload));
    let refusals: Vec<_> = (control.iter())
        .filter(|line| line["control"] == "refusal")
        .map(|line| (&line["reason"], &line["name"]))
        .collect();
    let held = (&json!("holdsData"), &json!("lamp"));
    assert_eq!(refusals, [held], "{control:?}");
    let address = serving(&daemon, "shop");
    assert_eq!(ask(&address, "/hall/get?name=lamp&key=old"), "ours");

    let imported = import(&daemon, &format!("{path}&replace=true"), &upload);
    assert_eq!(imported["objects"], 2, "{imported}");
    let address = serving(&daemon, "shop");
    let hall = |path: &str| ask(&address, &format!("/hall/{path}"));
    assert_eq!(hall("get?name=lamp&key=k"), "theirs");
    assert_eq!(
        hall("sql?name=lamp&q=SELECT%20body%20FROM%20notes"),
        json!([{ "body": "red" }])
    );
    assert_eq!(hall("get?name=caf%C3%A9%20%22x%22&key=k"), "quoted");
    assert_eq!(hall("armed?name=caf%C3%A9%20%22x%22"), later);
    // Nothing is left of what lamp held.
    assert_eq!(hall("get?name=lamp&key=old"), Value::Null);
    assert_eq!(hall("armed?name=lamp"), Value::Null);
    let gone = "SELECT%20name%20FROM%20sqlite_master%20WHERE%20name%20%3D%20'gone'";
    assert_eq!(hall(&format!("sql?name=lamp&q={gone}")), json!([]));
    assert_eq!(hall("get?name=other&key=k"), "kept");
    // The nameless one is in neither class: Hall has the three, and Room none.
    let halls = export(&daemon, "/apps/shop/durable-objects/Hall/export");
    assert_eq!(halls[0]["objects"], 3, "{}", halls[0]);
    assert_eq!(export(&daemon, EXPORT)[0]["objects"], 0);
}

/// An import would leave a facet's database beside what it writes.
#[test]
fn a_target_with_facets_is_refused_until_they_are_deleted() {
    let harness = Harness::start();
    let file = some_rooms(&harness, 8);
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    ask(&address, "/keep?name=b&facet=private&value=ours");
    let id = ask(&address, "/id?name=b");
    let refusal = format!("object {} has facets", id.as_str().unwrap());

    let path = format!("{IMPORT}?replace=true");
    let control = lines(&mut send(&daemon, &path, &file));
    let error = control.iter().find(|line| line["control"] == "error");
    let why = error.unwrap()["message"].as_str().unwrap();
    assert!(why.contains(&refusal), "{why}");
    let done = json!({ "control": "done", "started": true });
    assert_eq!(*control.last().unwrap(), done, "{}", daemon.logs());
    assert!(
        control.iter().all(|line| line["phase"] != "writing"),
        "{control:?}"
    );
    let address = serving(&daemon, "shop");
    assert_eq!(ask(&address, "/kept?name=b&facet=private"), "ours");
    assert_eq!(ask(&address, "/get?name=a&key=k"), Value::Null);

    ask(&address, "/shed?name=b&facet=private");
    import(&daemon, &path, &file);
    assert_same(&daemon, EXPORT, &file);
}

#[test]
fn writing_is_recorded_before_the_first_write() {
    let harness = Harness::start();
    let file = some_rooms(&harness, 8);
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    store_app(&daemon);
    let none = namespaces(&bucket);

    // Without it nothing is written, and the App starts. The first is the mark.
    let write = format!("PUT /{}/_organism/apps/shop.json", bucket.name);
    proxy.refuse_after_matching(&write, 1);
    let control = lines(&mut send(&daemon, IMPORT, &file));
    let error = control.iter().find(|line| line["control"] == "error");
    let why = error.unwrap()["message"].as_str().unwrap();
    assert!(
        why.contains("could not record that the import begins"),
        "{why}"
    );
    assert_eq!(control.last().unwrap()["started"], true, "{control:?}");
    assert_eq!(namespaces(&bucket), none);
    let stored = record(&bucket, "shop");
    assert!(stored.get("copying").is_none(), "{stored}");

    let mut stream = send(&daemon, IMPORT, &file);
    stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "stopping");
    proxy.hold_first_response_matching(&write);
    wait_until("the mark's write", TIMEOUT, || {
        proxy.holding_response().then_some(())
    });
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(record(&bucket, "shop")["copying"]["writing"]["done"], 0);
    assert_ne!(copying(&daemon)["phase"], "writing");
    let rooms = |namespaces: std::collections::BTreeSet<String>| namespaces.len();
    // Only the object that it is tried in.
    assert!(rooms(namespaces(&bucket)) <= rooms(none.clone()) + 1);
    // A copier that is gone before an object is another's to begin.
    signal(workerd_pid(&daemon).unwrap(), libc::SIGKILL);
    proxy.forward_held_response();
    let control = lines(&mut stream);
    assert_eq!(control.last().unwrap()["started"], true, "{control:?}");
    assert_same(&daemon, EXPORT, &file);
}

#[test]
fn a_killed_copier_before_the_first_write_starts_the_app() {
    let harness = Harness::start();
    let file = some_rooms(&harness, 8);
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    let address = store_app(&daemon);
    ask(&address, "/put?name=a&key=k&value=ours");
    let mut stream = send(&daemon, IMPORT, &file);
    // The facets check reads the rooms too, before the rehearsal.
    stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "rehearsing");
    // Room a can't be read, so its inspection waits.
    let namespace = namespaces(&bucket).into_iter().next().unwrap();
    proxy.hold_matching(&format!("/shop/v1/do/{namespace}/"));
    stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "inspecting");
    signal(workerd_pid(&daemon).unwrap(), libc::SIGKILL);
    proxy.release_held();
    let control = lines(&mut stream);
    let error = control.iter().find(|line| line["control"] == "error");
    assert!(error.is_some(), "{control:?}");
    let done = control.last().unwrap();
    assert_eq!(
        *done,
        json!({ "control": "done", "started": true }),
        "{control:?}"
    );
    let address = serving(&daemon, "shop");
    wait_until("room a to open", TIMEOUT, || {
        let (status, body) = http_get(&address, "/get?name=a&key=k");
        (status == 200).then(|| assert_eq!(body, "\"ours\""))
    });
}

/// Kills the copier within the big room, and the next one too, and returns why
/// the App is then held.
fn kill_twice(daemon: &Daemon, stream: &mut Ndjson) -> String {
    for left in [1, 0] {
        wait_within(daemon, 6);
        signal(workerd_pid(daemon).unwrap(), libc::SIGKILL);
        if left > 0 {
            daemon.wait_for_log("once more, with another copier", TIMEOUT);
        }
    }
    let control = lines(stream);
    let done = control.last().unwrap();
    assert_eq!(done["started"], false, "{control:?}");
    let why = done["held"].as_str().unwrap();
    assert!(why.contains("the Instance that copies broke off"), "{why}");
    why.to_owned()
}

/// One copier's death costs the import nothing but time. Should the next one
/// die in the same object, the App is held, and only the same import goes on.
#[test]
fn a_kill_during_writing_is_overcome_once_and_then_holds_the_app() {
    let harness = Harness::start();
    let file = some_rooms(&harness, 48);
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    store_app(&daemon);

    let mut stream = send(&daemon, IMPORT, &file);
    let why = kill_twice(&daemon, &mut stream);
    let why = why.as_str();
    let view = app(&daemon, "shop");
    assert_eq!(view["copying"]["failed"], why, "{view}");
    assert!(view["startError"].as_str().unwrap().contains(why), "{view}");
    assert_eq!(view["instances"][0]["running"], false, "{view}");
    assert_eq!(workerd_pid(&daemon), None);

    // Nobody but the same import may go on.
    let other = format!("{IMPORT}?replace=true");
    let control = lines(&mut send(&daemon, &other, &file));
    let error = control.iter().find(|line| line["control"] == "error");
    let message = error.unwrap()["message"].as_str().unwrap();
    assert!(message.contains("after another import"), "{control:?}");
    assert_eq!(control.last().unwrap()["started"], false, "{control:?}");
    assert_eq!(app(&daemon, "shop")["copying"], view["copying"]);

    // It begins where the other ended, whose whole rooms it leaves alone.
    let done = view["copying"]["objectsDone"].as_u64().unwrap();
    assert!((1..4).contains(&done), "{view}");
    let mut stream = send(&daemon, IMPORT, &file);
    wait_within(&daemon, 6);
    signal(workerd_pid(&daemon).unwrap(), libc::SIGKILL);
    let control = lines(&mut stream);
    assert_eq!(control.last().unwrap()["started"], true, "{control:?}");
    let first = |phase: &str| {
        let line = control.iter().find(|line| line["phase"] == phase);
        line.unwrap_or_else(|| panic!("no {phase}: {control:?}"))
    };
    assert_eq!(first("rehearsing")["objects"], 5 - done);
    assert_eq!(first("writing")["objectsDone"], done);
    assert_same(&daemon, EXPORT, &file);
}

/// What a repeat leaves half written is the same import's, which the discard
/// tells by its ID.
#[test]
fn a_discard_after_a_repeat_that_failed_too_empties_the_half_written_room() {
    let harness = Harness::start();
    let file = some_rooms(&harness, 48);
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    store_app(&daemon);
    kill_twice(&daemon, &mut send(&daemon, IMPORT, &file));
    let mark = record(&bucket, "shop")["copying"].clone();
    kill_twice(&daemon, &mut send(&daemon, IMPORT, &file));
    assert_eq!(record(&bucket, "shop")["copying"]["id"], mark["id"]);

    let done = copying(&daemon)["objectsDone"].as_u64().unwrap();
    let discard = "/apps/shop/durable-objects/discard";
    let control = lines(&mut Ndjson::post_local(
        &daemon.socket,
        discard,
        EXPORT_TIMEOUT,
    ));
    let whole = [
        json!({ "control": "discarded", "emptied": 1, "whole": done }),
        json!({ "control": "done", "started": true }),
    ];
    assert!(control.ends_with(&whole), "{control:?}");
    // The rooms before the big one are there as the file has them, and no other.
    let (now, _) = rest(&mut open(&daemon, EXPORT));
    let header: Value = serde_json::from_slice(&now[0]).unwrap();
    assert_eq!(header["objects"], done, "{header}");
    let rooms = &now[1..now.len() - 1];
    assert!(file[1..].starts_with(rooms), "other rooms than the file's");
}

#[derive(Debug, PartialEq)]
enum Gone {
    /// Killed between two objects: before the first.
    Between,
    Within,
    /// Without its Bucket lease.
    Fenced,
}

/// However organismd goes, it leaves the App to the next one.
#[test]
fn an_import_that_organismd_left_is_completed_by_the_same_import() {
    let harness = Harness::start();
    let file = some_rooms(&harness, 48);
    for gone in [Gone::Between, Gone::Within, Gone::Fenced] {
        let bucket = harness.bucket();
        let proxy = harness.proxy();
        let config = DaemonConfig {
            lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        };
        let mut daemon = harness.daemon_with(&bucket, config);
        store_app(&daemon);
        let mut stream = send(&daemon, IMPORT, &file);
        if gone == Gone::Between {
            stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "stopping");
            let write = format!("PUT /{}/_organism/apps/shop.json", bucket.name);
            proxy.hold_first_response_matching(&write);
            wait_until("the mark's write", TIMEOUT, || {
                proxy.holding_response().then_some(())
            });
        } else {
            wait_within(&daemon, 6);
        }
        if gone != Gone::Fenced {
            daemon.kill();
            proxy.drop_held_response();
        } else {
            proxy.stall();
            daemon.wait(TIMEOUT);
            proxy.resume();
        }
        drop(stream);
        assert!(record(&bucket, "shop")["copying"]["writing"].is_object());
        wait_lease_out();
        let config = DaemonConfig {
            lease_ttl_seconds: Some(FINISHING_LEASE_TTL.as_secs()),
            ..DaemonConfig::default()
        };
        let daemon = harness.daemon_with(&bucket, config);
        wait_for_app(&daemon, "shop", "held", TIMEOUT, |app| {
            (app["copying"]["failed"] == "organismd stopped meanwhile").then_some(())
        });
        assert_no_instance(&daemon, "shop");
        import(&daemon, IMPORT, &file);
        assert_same(&daemon, EXPORT, &file);
    }
}

#[test]
fn a_client_that_leaves_before_the_first_write_cancels_the_import() {
    let harness = Harness::start();
    let file = some_rooms(&harness, 8);
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    store_app(&daemon);
    let none = namespaces(&bucket);
    let mut stream = send(&daemon, IMPORT, &file);
    stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "stopping");
    drop(stream);
    daemon.wait_for_log("failed: the client went away", TIMEOUT);
    serving(&daemon, "shop");
    assert_eq!(namespaces(&bucket), none);
    let record = record(&bucket, "shop");
    assert!(record.get("copying").is_none(), "{record}");
}

#[test]
fn an_import_that_began_writing_finishes_without_its_client() {
    let harness = Harness::start();
    let file = some_rooms(&harness, 24);
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    store_app(&daemon);
    let mut stream = send(&daemon, IMPORT, &file);
    stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "writing");
    // The client hears of it before it is recorded.
    wait_until("the import to write", TIMEOUT, || {
        (copying(&daemon)["phase"] == "writing").then_some(())
    });
    drop(stream);
    daemon.wait_for_log("is whole; starting the App again", TIMEOUT);
    serving(&daemon, "shop");
    assert_same(&daemon, EXPORT, &file);
}

#[test]
fn a_copier_replaced_between_requests_writes_the_same() {
    let harness = Harness::start();
    let file = exported(&harness, "Room", |address| {
        ask(address, "/put?name=a&key=k&value=v");
        sql(address, "big", "CREATE TABLE big (body)");
        for _ in 0..4 {
            sql(
                address,
                "big",
                "INSERT INTO big VALUES (randomblob(1 << 20))",
            );
        }
    });
    let bucket = harness.bucket();
    let config = DaemonConfig {
        // Every request finds its copier too old.
        env: vec![("ORGANISM_TEST_COPIER_MAX_AGE_MS".into(), "1".into())],
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    store_app(&daemon);
    import(&daemon, IMPORT, &file);
    let replaced = "before object 2 (Writing)";
    let logs = daemon.logs();
    assert!(logs.matches("(Writing)").count() >= 4, "{logs}");
    assert!(logs.contains(replaced), "{logs}");
    assert_same(&daemon, EXPORT, &file);
}
