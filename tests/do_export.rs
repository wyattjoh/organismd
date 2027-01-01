//! The export of a class's Durable Objects: what it holds, what becomes of its
//! App, and what a copy that was cut short leaves: the mark in the App's
//! record, which the next organismd clears before it starts the App.

mod harness;

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::layouts::*;
use harness::stores::*;
use harness::{
    Daemon, DaemonConfig, Harness, Ndjson, Proxy, TestBucket, Workerd, counter, http_get, now_ms,
    only_worker, process_alive, process_peak_memory, signal, wait_until,
};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);

/// Marks the App as an organismd does that is killed during an export.
fn plant_mark(bucket: &TestBucket, name: &str) {
    let mut record = record(bucket, name);
    record["copying"] = json!({
        "id": "0a",
        "class": { "script": name, "className": "Counter" },
        "operation": "export",
    });
    bucket.put(&format!("_organism/apps/{name}.json"), &record.to_string());
}

/// Runs the Apps `names`, each asked twice, stops organismd, marks shop, and
/// returns the key and body of the lease that shop's Instance had.
fn interrupted(harness: &Harness, bucket: &TestBucket, names: &[&str]) -> (String, Value) {
    let mut daemon = harness.daemon(bucket);
    for name in names {
        daemon.create_app(name);
        daemon.commit_artifact(name, counter());
        let address = serving(&daemon, name);
        for count in ["1", "2"] {
            assert_eq!(http_get(&address, "/?name=a"), (200, count.into()));
        }
    }
    // An Instance that stops in time takes its lease with it.
    let lease = wait_until("shop's lease", INSTANCE_TIMEOUT, || {
        (bucket.keys("shop/v1/nodes").into_iter())
            .filter(|key| key.ends_with(".json"))
            .find_map(|key| {
                let lease = serde_json::from_str(&bucket.get(&key)?).ok()?;
                Some((key, lease))
            })
    });
    daemon.stop();
    plant_mark(bucket, "shop");
    lease
}

/// Plants the lease as an Instance would hold it that is still alive, or, with
/// `ended`, one that died a minute ago.
fn plant_lease(bucket: &TestBucket, (key, lease): &(String, Value), ended: bool) {
    let mut lease = lease.clone();
    lease["expires_ms"] = match ended {
        true => json!(now_ms() - 60_000),
        false => json!(now_ms() + 600_000),
    };
    bucket.put(key, &lease.to_string());
}

fn assert_unmarked(bucket: &TestBucket) {
    let record = record(bucket, "shop");
    assert!(record.get("copying").is_none(), "{record}");
}

#[test]
fn an_interrupted_exports_mark_is_cleared_and_the_app_serves_its_data() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    interrupted(&harness, &bucket, &["shop"]);
    let daemon = harness.daemon(&bucket);
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    assert_unmarked(&bucket);
    let view = app(&daemon, "shop");
    assert!(view.get("copying").is_none(), "{view}");
    assert!(view.get("startError").is_none(), "{view}");
}

#[test]
fn an_app_whose_copier_may_still_run_is_held_and_no_other_waits() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let lease = interrupted(&harness, &bucket, &["shop", "blog"]);
    plant_lease(&bucket, &lease, false);
    // Only Apps with credentials of their own rotate any.
    let identity = age::x25519::Identity::generate().to_string();
    let config = DaemonConfig {
        storage_credentials: Some(json!({ "mode": "prefix", "backend": "seaweedfs" })),
        secrets_identity: Some(identity.expose_secret().to_owned()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    let blog = serving(&daemon, "blog");
    assert_eq!(http_get(&blog, "/?name=a"), (200, "3".into()));

    let id = lease.0.rsplit('/').next().unwrap();
    let reason = wait_for_app(&daemon, "shop", "held", TIMEOUT, |app| {
        let reason = app["startError"].as_str()?;
        reason.contains(id).then(|| reason.to_owned())
    });
    let view = app(&daemon, "shop");
    assert_eq!(
        view["copying"],
        json!({
            "class": { "script": "shop", "className": "Counter" },
            "operation": "export",
        })
    );
    let artifact = view["artifact"].as_str().unwrap();
    let commit = only_worker("shop", artifact);
    for (method, path, body) in [
        ("POST", "/apps/shop/commit", Some(commit)),
        ("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 }))),
        ("POST", "/apps/shop/storage-credentials/rotate", None),
        (
            "POST",
            "/apps/shop/d1/main/query",
            Some(json!({ "sql": "SELECT 1" })),
        ),
    ] {
        let (status, response) = daemon.request(method, path, body);
        assert_eq!(status, 409, "{method} {path}: {response}");
        assert_eq!(response["error"], reason, "{path}");
    }
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 409, "{response}");
    assert_eq!(response["error"], reason);
    assert_no_instance(&daemon, "shop");

    let (_, status) = daemon.request("GET", "/status", None);
    let apps = status["apps"].as_array().unwrap();
    let shop = apps.iter().find(|app| app["name"] == "shop").unwrap();
    assert_eq!(shop["converged"], false, "{shop}");
    for (args, expected) in [
        (
            vec!["status"],
            "shop: stopped for the export of Counter in Worker shop",
        ),
        (
            vec!["app", "show", "shop"],
            "export of Counter in Worker shop",
        ),
    ] {
        let output = daemon.organismctl(&args);
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains(expected), "{args:?}: {text}");
        assert!(text.contains(&reason), "{args:?}: {text}");
    }
    assert_eq!(record(&bucket, "shop")["copying"]["id"], "0a");

    plant_lease(&bucket, &lease, true);
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    assert_unmarked(&bucket);
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}");
}

/// The mark of shop's copier is being cleared through the returned proxy, and
/// `fault` is what happens to the write.
fn clearing_through(
    harness: &Harness,
    bucket: &TestBucket,
    fault: impl FnOnce(&Proxy, &str),
) -> (Proxy, harness::Daemon) {
    let lease = interrupted(harness, bucket, &["shop"]);
    plant_lease(bucket, &lease, false);
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(bucket, config);
    wait_for_app(&daemon, "shop", "held", TIMEOUT, |app| {
        let reason = app["startError"].as_str()?;
        reason.contains("has not ended").then_some(())
    });
    fault(
        &proxy,
        &format!("PUT /{}/_organism/apps/shop.json", bucket.name),
    );
    plant_lease(bucket, &lease, true);
    (proxy, daemon)
}

#[test]
fn a_refused_clearing_write_is_repaired_before_the_app_starts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (proxy, daemon) = clearing_through(&harness, &bucket, |proxy, write| {
        proxy.refuse_matching(Some(write));
    });
    wait_for_app(&daemon, "shop", "waiting for the repair", TIMEOUT, |app| {
        let reason = app["startError"].as_str()?;
        reason.contains("not yet restored").then_some(())
    });
    assert_no_instance(&daemon, "shop");
    assert_eq!(record(&bucket, "shop")["copying"]["id"], "0a");
    proxy.refuse_matching(None);
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    assert_unmarked(&bucket);
}

#[test]
fn an_unanswered_clearing_write_does_not_bring_the_mark_back() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (proxy, daemon) = clearing_through(&harness, &bucket, |proxy, write| {
        proxy.hold_first_response_matching(write);
    });
    wait_until("the clearing write's answer", TIMEOUT, || {
        proxy.holding_response().then_some(())
    });
    assert_unmarked(&bucket);
    assert_no_instance(&daemon, "shop");
    proxy.drop_held_response();
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    assert_unmarked(&bucket);
}

#[test]
fn a_marked_app_in_an_older_layout_is_converted_and_then_started() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(&harness, &bucket, Workerd::Previous, &["shop"]);
    plant_mark(&bucket, "shop");
    let daemon = harness.daemon(&bucket);
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    assert_unmarked(&bucket);
    assert_converted(&bucket, "shop");
}

#[test]
fn an_export_holds_every_object_with_its_tables_counters_keys_and_alarms() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    let columns: Vec<String> = (0..80).map(|index| format!("c{index}")).collect();
    let numbers: Vec<String> = (0..80).map(|index| index.to_string()).collect();
    for statement in [
        format!("CREATE TABLE wide ({})", columns.join(",")),
        format!("INSERT INTO wide VALUES ({})", numbers.join(",")),
        "CREATE TABLE keyed (a TEXT PRIMARY KEY, b) WITHOUT ROWID".into(),
        "INSERT INTO keyed VALUES ('x', 9007199254740993), ('y', x'00ff')".into(),
        "CREATE TABLE counted (id INTEGER PRIMARY KEY AUTOINCREMENT, body)".into(),
        "INSERT INTO counted (id, body) VALUES (41, 'kept'), (42, 'gone')".into(),
        "DELETE FROM counted WHERE id = 42".into(),
        "CREATE VIRTUAL TABLE words USING fts5(body)".into(),
        "INSERT INTO words VALUES ('red lamp')".into(),
    ] {
        sql(&address, "first", &statement);
    }
    ask(&address, "/put?name=first&key=k&value=v");
    let at = now_ms() + 3_600_000;
    ask(&address, &format!("/arm?name=first&at={at}"));
    ask(&address, "/put?name=second&key=only&value=1");
    sql(&address, "third", "CREATE TABLE t (a)");
    ask(&address, "/drop?name=third");
    ask(&address, "/hall/put?name=other&key=k&value=hall");

    let values = export(&daemon, EXPORT);
    let header = &values[0];
    assert_eq!(header["format"], 1);
    assert_eq!(header["class"], "Room");
    assert_eq!(header["sqlite"], true);
    assert_eq!(header["compatibilityDate"], "2026-09-01");
    // The third holds nothing, and Hall's is another class's.
    assert_eq!(header["objects"], 2, "{header}");
    let first = object_with(&values, "wide");
    assert_eq!(first[0]["sequence"], json!([["counted", "42"]]));
    let rows = |table: &str| {
        let page = first.iter().find(|line| line["table"] == table);
        &page.unwrap_or_else(|| panic!("no rows of {table}"))["rows"]
    };
    assert_eq!(rows("wide")[0].as_array().unwrap().len(), 81);
    assert_eq!(rows("keyed")[0][1], json!(["integer", "9007199254740993"]));
    assert_eq!(rows("keyed")[1][1], json!(["blob", "AP8="]));
    assert_eq!(rows("counted").as_array().unwrap().len(), 1);
    assert!(rows("words").to_string().contains("red lamp"));
    let end = first.last().unwrap();
    assert_eq!((&end["keys"], &end["alarm"]), (&json!(1), &json!(at)));
    let kv = first.iter().find(|line| line["kind"] == "kv").unwrap();
    assert_eq!(kv["entries"][0][0], "k");

    // Its data and alarm are still there, and it is as it was.
    let address = serving(&daemon, "shop");
    assert_eq!(ask(&address, "/get?name=first&key=k"), "v");
    assert_eq!(ask(&address, "/armed?name=first"), at);
    assert_unmarked(&bucket);
    let view = app(&daemon, "shop");
    assert!(view.get("copying").is_none(), "{view}");
    // The same again, byte for byte.
    assert_eq!(export(&daemon, EXPORT), values);
}

#[test]
fn a_class_without_sqlite_is_exported() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    ask(&address, "/plain?name=a&key=k&value=v");
    let values = export(
        &daemon,
        "/apps/shop/durable-objects/Plain/export?worker=shop",
    );
    assert_eq!(values[0]["sqlite"], false);
    assert_eq!(values[0]["objects"], 1);
    let kv = values.iter().find(|line| line["kind"] == "kv").unwrap();
    assert_eq!(kv["entries"][0][0], "k", "{kv}");
    let address = serving(&daemon, "shop");
    let kept = ask(&address, "/plain?name=a&key=k");
    assert_eq!(kept["text"], "v");
}

/// Alarms of both classes that fall due during the copy, and one much later.
#[test]
fn no_app_code_runs_during_an_export_and_every_alarm_fires_once_at_its_time() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    fill(&address, "big");
    let (due, later) = (now_ms() + 8_000, now_ms() + 3_600_000);
    for (path, at) in [
        ("/arm?name=mine", due),
        ("/hall/arm?name=theirs", due),
        ("/arm?name=late", later),
    ] {
        ask(&address, &format!("{path}&at={at}"));
    }
    let mut stream = open(&daemon, EXPORT);
    stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "opening");
    let stopped = now_ms();
    assert!(stopped < due, "the export began too late");
    stream.until(EXPORT_TIMEOUT, |line| line["kind"] == "header");
    // Whoever calls the App meets the copier, which has none of its code.
    for _ in 0..3 {
        let (status, body) = http_get(&address, "/get?name=big&key=k");
        assert_eq!(status, 503, "{body}");
    }
    sleep_until(due + 3_000);
    let read = now_ms();
    let (file, control) = rest(&mut stream);
    assert_eq!(control.last().unwrap()["started"], true, "{control:?}");
    let alarms: Vec<Value> = (file.iter())
        .filter(|line| line.starts_with(b"{\"kind\":\"objectEnd\""))
        .map(|line| serde_json::from_slice::<Value>(line).unwrap()["alarm"].clone())
        .collect();
    for at in [due, later] {
        assert!(alarms.contains(&json!(at)), "{at} is not in {alarms:?}");
    }
    let early: Vec<_> = (runs(&bucket).into_iter())
        .filter(|(_, at)| (stopped..read).contains(at))
        .collect();
    assert!(early.is_empty(), "{early:?}");

    for name in ["mine", "theirs"] {
        wait_until(&format!("the alarm of {name}"), TIMEOUT, || {
            (!fired(&bucket, name).is_empty()).then_some(())
        });
    }
    // Long enough for a second run.
    std::thread::sleep(Duration::from_secs(5));
    for name in ["mine", "theirs"] {
        let fired = fired(&bucket, name);
        assert_eq!(fired.len(), 1, "{name}: {fired:?}");
        assert!(fired[0].0 > read, "{name}: {fired:?}");
        assert_eq!(fired[0].1, due, "{name}");
    }
    let address = serving(&daemon, "shop");
    assert_eq!(ask(&address, "/armed?name=late"), later);
    assert!(fired(&bucket, "late").is_empty());
}

/// Arms an alarm that falls due while an export is held, and one much later.
fn arm(address: &str) -> (u64, u64) {
    let (due, later) = (now_ms() + 10_000, now_ms() + 3_600_000);
    for (name, at) in [("due", due), ("late", later)] {
        ask(address, &format!("/arm?name={name}&at={at}"));
    }
    (due, later)
}

/// Waits until the copier holds the alarm that is `due`, and returns the time.
fn overdue(bucket: &TestBucket, due: u64) -> u64 {
    sleep_until(due + 2_000);
    assert!(fired(bucket, "due").is_empty(), "the App's alarm ran");
    now_ms()
}

/// Checks the alarms of [`arm`] once the App serves again, after a kill at
/// `killed`. Its Instance can't open an object until the copier's lease ends.
fn assert_alarms(bucket: &TestBucket, address: &str, (due, later): (u64, u64), killed: u64) {
    wait_until("the late alarm", TIMEOUT, || {
        let (status, body) = http_get(address, "/armed?name=late");
        (status == 200).then(|| assert_eq!(body, later.to_string()))
    });
    wait_until("the due alarm to fire", Duration::from_secs(75), || {
        (!fired(bucket, "due").is_empty()).then_some(())
    });
    // Long enough for a second run.
    std::thread::sleep(Duration::from_secs(5));
    let ran = fired(bucket, "due");
    assert_eq!(ran.len(), 1, "{ran:?}");
    assert!(ran[0].0 > killed && ran[0].1 == due, "{ran:?}");
    assert!(fired(bucket, "late").is_empty());
}

#[test]
fn a_failed_export_starts_the_app_again() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            api_token: Some(String::new()),
            ..DaemonConfig::default()
        },
    );
    let address = store_app(&daemon);
    fill(&address, "big");
    ask(&address, "/put?name=big&key=k&value=v");
    let serves = |what: &str| {
        wait_for_app(&daemon, "shop", what, TIMEOUT, |app| {
            (app.get("copying").is_none() && app["instances"][0]["ready"] == true).then_some(())
        });
        // A copier that was killed keeps its objects for a while.
        wait_until(what, TIMEOUT, || {
            (http_get(&address, "/get?name=big&key=k") == (200, "\"v\"".into())).then_some(())
        });
        assert_unmarked(&bucket);
    };

    let alarms = arm(&address);
    let mut stream = held_export(&daemon, "shop");
    let killed = overdue(&bucket, alarms.0);
    signal(workerd_pid(&daemon).unwrap(), libc::SIGKILL);
    let (why, done) = failure(&mut stream);
    assert!(why.contains("object ") && why.contains("signal"), "{why}");
    daemon.wait_for_log("the Instance that copies broke off", TIMEOUT);
    assert_eq!(done, json!({ "control": "done", "started": true }));
    serves("after its copier was killed");
    assert_alarms(&bucket, &address, alarms, killed);

    drop(held_export(&daemon, "shop"));
    serves("after the client went away");
    daemon.wait_for_log("the client went away", TIMEOUT);

    let admin = daemon.mint(json!({ "name": "export", "role": "admin" }));
    let mut stream = Ndjson::post(daemon.remote.unwrap(), EXPORT, &admin.value, EXPORT_TIMEOUT);
    stream.until(EXPORT_TIMEOUT, |line| line["kind"] == "object");
    let (status, body) = daemon.request("DELETE", &format!("/api-tokens/{}", admin.id), None);
    assert_eq!(status, 204, "{body}");
    serves("after the token was revoked");
    daemon.wait_for_log("the export of Room of App shop failed: API token", TIMEOUT);
}

/// Why an export failed, and its last line. The last line of its file may be cut.
fn failure(stream: &mut Ndjson) -> (String, Value) {
    let (file, mut control) = rest(stream);
    assert!(!(file.iter()).any(|line| line.starts_with(b"{\"kind\":\"end\"")));
    let error = control.iter().find(|line| line["control"] == "error");
    let why = error.unwrap_or_else(|| panic!("no error: {control:?}"))["message"].as_str();
    (why.unwrap().to_owned(), control.pop().unwrap())
}

#[test]
fn what_cannot_be_exported_is_refused_and_named() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("empty");
    let (status, body) = daemon.request("POST", "/apps/empty/durable-objects/Room/export", None);
    assert_eq!(status, 409, "{body}");
    daemon.create_app("shop");
    let artifact = daemon.stage(stores());
    let commit = json!({ "defaultScript": "shop", "workers": [
        { "artifact": artifact, "script": "shop" }, { "artifact": artifact, "script": "api" },
    ] });
    let (status, body) = daemon.request("POST", "/apps/shop/commit", Some(commit));
    assert_eq!(status, 200, "{body}");
    let address = serving(&daemon, "shop");
    sql(
        &address,
        "a",
        "CREATE VIRTUAL TABLE boxes USING fts5(a, content='')",
    );
    let pid = workerd_pid(&daemon).unwrap();
    for (path, expected, named) in [
        (
            "/apps/shop/durable-objects/Attic/export",
            404,
            ["Attic", "Room in Worker api"],
        ),
        (
            "/apps/shop/durable-objects/Room/export?worker=web",
            404,
            ["web", "Room in Worker api"],
        ),
        (
            "/apps/shop/durable-objects/Room/export",
            409,
            ["api", "shop"],
        ),
        (
            "/apps/shop/durable-objects/Room/export?script=shop",
            400,
            ["script", "worker"],
        ),
        (
            "/apps/blog/durable-objects/Room/export",
            404,
            ["blog", "exist"],
        ),
    ] {
        let (status, body) = daemon.request("POST", path, None);
        assert_eq!(status, expected, "{path}: {body}");
        let why = body["error"].as_str().unwrap();
        assert!(named.iter().all(|name| why.contains(name)), "{path}: {why}");
    }
    assert!(app(&daemon, "shop").get("copying").is_none());
    assert_eq!(workerd_pid(&daemon), Some(pid));
    assert_eq!(http_get(&address, "/get?name=a&key=k").0, 200);

    let (why, done) = failure(&mut open(&daemon, &format!("{EXPORT}?worker=shop")));
    assert!(
        why.contains("boxes") && why.contains("contentless"),
        "{why}"
    );
    assert_eq!(done, json!({ "control": "done", "started": true }));
    // Names that an App gives its data are for the client alone.
    daemon.wait_for_log("the copier could not inspect it", TIMEOUT);
    let logs = daemon.logs();
    assert!(!logs.contains("boxes"), "{logs}");
    let view = app(&daemon, "shop").to_string();
    assert!(!view.contains("boxes"), "{view}");
    assert_eq!(
        http_get(&serving(&daemon, "shop"), "/get?name=a&key=k").0,
        200
    );
}

/// A facet's database is one of its own in the object's log, which the copier
/// can't see.
#[test]
fn an_object_with_facets_refuses_the_export_until_they_are_deleted() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let mut address = store_app(&daemon);
    ask(&address, "/put?name=plain&key=k&value=plain");
    ask(&address, "/put?name=both&key=k&value=root");
    let mut with = vec!["both", "alone"];
    for name in &with {
        ask(
            &address,
            &format!("/keep?name={name}&facet=private&value={name}"),
        );
    }
    // Another class's are not in the way.
    ask(&address, "/hall/keep?name=other&facet=private&value=hall");

    while !with.is_empty() {
        let (file, control) = rest(&mut open(&daemon, EXPORT));
        assert!(file.is_empty(), "{} lines", file.len());
        let done = json!({ "control": "done", "started": true });
        assert_eq!(*control.last().unwrap(), done, "{}", daemon.logs());
        let error = control.iter().find(|line| line["control"] == "error");
        let why = error.unwrap()["message"].as_str().unwrap();
        // Nothing is lost.
        address = serving(&daemon, "shop");
        assert_unmarked(&bucket);
        assert_eq!(ask(&address, "/get?name=both&key=k"), "root");
        for name in &with {
            assert_eq!(
                ask(&address, &format!("/kept?name={name}&facet=private")),
                **name
            );
        }
        let refusal = |name: &str| {
            let id = ask(&address, &format!("/id?name={name}"));
            format!("object {} has facets", id.as_str().unwrap())
        };
        let refused = with.iter().position(|name| why.contains(&refusal(name)));
        let refused = with.remove(refused.unwrap_or_else(|| panic!("{why}")));
        ask(&address, &format!("/shed?name={refused}&facet=private"));
    }
    let logs = daemon.logs();
    assert!(
        logs.contains("has facets") && !logs.contains("private"),
        "{logs}"
    );

    // The one that had only a facet now holds nothing.
    let values = export(&daemon, EXPORT);
    assert_eq!(values[0]["objects"], 2, "{}", values[0]);
    let address = serving(&daemon, "shop");
    assert_eq!(ask(&address, "/get?name=both&key=k"), "root");
    assert_eq!(ask(&address, "/hall/kept?name=other&facet=private"), "hall");
}

#[test]
fn changes_answer_busy_during_a_copy_and_other_apps_serve() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = age::x25519::Identity::generate().to_string();
    let config = DaemonConfig {
        storage_credentials: Some(json!({ "mode": "prefix", "backend": "seaweedfs" })),
        secrets_identity: Some(identity.expose_secret().to_owned()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    let address = store_app(&daemon);
    fill(&address, "big");
    daemon.create_app("blog");
    daemon.commit_artifact("blog", counter());
    let blog = serving(&daemon, "blog");

    let mut stream = held_export(&daemon, "shop");
    let view = app(&daemon, "shop");
    let copying = &view["copying"];
    assert_eq!(
        copying["class"],
        json!({ "script": "shop", "className": "Room" })
    );
    assert_eq!(
        (&copying["objects"], &copying["objectsDone"]),
        (&json!(1), &json!(0))
    );
    let commit = only_worker("shop", view["artifact"].as_str().unwrap());
    for (method, path, body) in [
        ("POST", "/apps/shop/commit", Some(commit)),
        ("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 }))),
        ("POST", "/apps/shop/storage-credentials/rotate", None),
        ("POST", EXPORT, None),
    ] {
        let (status, response) = daemon.request(method, path, body);
        assert_eq!(status, 409, "{method} {path}: {response}");
        let why = response["error"].as_str().unwrap();
        assert!(why.contains("another exclusive operation"), "{path}: {why}");
    }
    assert_eq!(http_get(&blog, "/?name=a"), (200, "1".into()));
    let output = daemon.organismctl(&["status"]);
    let text = String::from_utf8_lossy(&output.stdout);
    let expected =
        "shop: stopped for the export of Room in Worker shop (exporting, 0 of 1 objects)";
    assert!(text.contains(expected), "{text}");

    let (_, control) = rest(&mut stream);
    assert_eq!(control.last().unwrap()["started"], true, "{control:?}");
    let (status, response) =
        daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 })));
    assert_eq!(status, 200, "{response}");
}

#[test]
fn a_delete_during_a_copy_deletes_the_app() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    fill(&address, "big");
    let mut stream = held_export(&daemon, "shop");
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    let (why, done) = failure(&mut stream);
    assert!(why.contains("being deleted"), "{why}");
    assert_eq!(done["started"], false, "{done}");
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 404);
    assert_eq!(bucket.keys("shop/"), Vec::<String>::new());
    assert_eq!(workerd_pid(&daemon), None);
}

#[test]
fn the_mark_is_stored_before_the_instance_stops() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    let address = store_app(&daemon);
    ask(&address, "/put?name=a&key=k&value=v");
    let pid = workerd_pid(&daemon).unwrap();
    let write = format!("PUT /{}/_organism/apps/shop.json", bucket.name);

    proxy.hold_first_response_matching(&write);
    std::thread::scope(|scope| {
        let exported = scope.spawn(|| export(&daemon, EXPORT));
        wait_until("the mark's write", TIMEOUT, || {
            proxy.holding_response().then_some(())
        });
        assert_eq!(record(&bucket, "shop")["copying"]["operation"], "export");
        assert_eq!(http_get(&address, "/get?name=a&key=k").0, 200);
        assert_eq!(workerd_pid(&daemon), Some(pid));
        proxy.forward_held_response();
        assert_eq!(exported.join().unwrap()[0]["objects"], 1);
    });
    assert!(!process_alive(pid));

    // Without the mark there is no copy, and the App never stops.
    let pid = workerd_pid(&daemon).unwrap();
    proxy.refuse_matching(Some(&write));
    let (status, body) = daemon.request("POST", EXPORT, None);
    assert_eq!(status, 500, "{body}");
    proxy.refuse_matching(None);
    assert_eq!(http_get(&address, "/get?name=a&key=k").0, 200);
    assert_eq!(workerd_pid(&daemon), Some(pid));
    assert!(app(&daemon, "shop").get("copying").is_none());
}

#[test]
fn a_restarted_organismd_waits_for_the_copier_then_starts_the_app() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let config = DaemonConfig {
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config);
    let address = store_app(&daemon);
    fill(&address, "big");
    let alarms = arm(&address);
    let stream = held_export(&daemon, "shop");
    let killed = overdue(&bucket, alarms.0);
    daemon.kill();
    drop(stream);
    assert_eq!(record(&bucket, "shop")["copying"]["operation"], "export");
    // The copier died with organismd, and its lease is all that tells.
    let lapses = (bucket.keys("shop/v1/nodes").iter())
        .filter_map(|key| serde_json::from_str::<Value>(&bucket.get(key)?).ok())
        .filter_map(|lease| lease["expires_ms"].as_u64())
        .max()
        .expect("the copier's lease");
    wait_lease_out();
    assert!(
        lapses > now_ms() + 1_000,
        "the lease ended {lapses} too soon"
    );

    let config = DaemonConfig {
        lease_ttl_seconds: Some(FINISHING_LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    let address = serving(&daemon, "shop");
    assert!(now_ms() >= lapses, "started beside the copier's lease");
    assert_unmarked(&bucket);
    wait_until("the room to open", TIMEOUT, || {
        let (status, body) = http_get(
            &address,
            "/sql?name=big&q=SELECT%20count(*)%20AS%20n%20FROM%20big",
        );
        (status == 200).then(|| assert_eq!(body, "[{\"n\":48}]"))
    });
    assert_alarms(&bucket, &address, alarms, killed);
}

/// A stop ends the copy, leaves no mark, and the next organismd starts the App.
#[test]
fn a_stop_during_a_copy_leaves_no_mark() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    fill(&address, "big");
    let mut stream = held_export(&daemon, "shop");
    std::thread::scope(|scope| {
        let read = scope.spawn(|| failure(&mut stream));
        assert!(daemon.stop().success(), "{}", daemon.logs());
        let (why, done) = read.join().unwrap();
        assert!(why.contains("organismd is stopping"), "{why}");
        assert_eq!(done["started"], false, "{done}");
    });
    assert_unmarked(&bucket);
    let daemon = harness.daemon(&bucket);
    serving(&daemon, "shop");
}

#[test]
fn a_copier_replaced_between_objects_gives_the_same_file() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    let at = now_ms() + 3_600_000;
    for name in ["a", "b", "c"] {
        ask(&address, &format!("/put?name={name}&key=k&value={name}"));
        ask(&address, &format!("/arm?name={name}&at={at}"));
    }
    let (file, _) = rest(&mut open(&daemon, EXPORT));
    checked(&file);
    daemon.stop();
    let config = DaemonConfig {
        // Every object, in either pass, finds its copier too old.
        env: vec![("ORGANISM_TEST_COPIER_MAX_AGE_MS".into(), "1".into())],
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    serving(&daemon, "shop");
    let mut stream = open(&daemon, EXPORT);
    let (mut lines, mut control) = (Vec::new(), Vec::new());
    while let Some(line) = stream.next_line() {
        match is_control(&line) {
            true => control.push(serde_json::from_slice::<Value>(&line).unwrap()),
            false => lines.push(line),
        }
    }
    assert_eq!(control.last().unwrap()["started"], true, "{control:?}");
    let logs = daemon.logs();
    for phase in ["Inspecting", "Exporting"] {
        // The first may come before its copier is a millisecond old.
        for object in 2..=3 {
            let replaced =
                format!("replacing the copier of App shop before object {object} ({phase})");
            assert!(logs.contains(&replaced), "{replaced}: {logs}");
        }
    }
    assert!(lines == file, "the files differ");
    let address = serving(&daemon, "shop");
    assert_eq!(ask(&address, "/armed?name=b"), at);
}

const TOKEN: &str = "a-test-token-that-is-long-enough";

/// The arguments that export shop's rooms to `out`.
fn to(out: &Path) -> [&str; 6] {
    [
        "do",
        "shop",
        "export",
        "Room",
        "--out",
        out.to_str().unwrap(),
    ]
}

/// The values of a file that `organismctl` wrote, which only its user can read.
fn written(out: &Path) -> Vec<Value> {
    let mode = out.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    let file = std::fs::read(out).unwrap();
    let lines: Vec<_> = (file.split_inclusive(|byte| *byte == b'\n'))
        .map(<[u8]>::to_vec)
        .collect();
    checked(&lines)
}

fn texts(output: &Output) -> (String, String) {
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    (text(&output.stdout), text(&output.stderr))
}

/// Over the socket, and over TCP with a deploy token that allows `operator`.
#[test]
fn the_command_exports_a_class_over_the_socket_and_tcp() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let config = DaemonConfig {
        api_token: Some(TOKEN.into()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    // A deploy token reaches only what its stack manages.
    let (status, lease) = daemon.remote_request(
        "POST",
        "/state/stacks/Shop/stages/prod/lease",
        Some(TOKEN),
        Some(json!({ "holder": "a test deploy" })),
    );
    assert_eq!(status, 201, "{lease}");
    let (status, body) = daemon.remote_request_with(
        "POST",
        "/apps",
        Some(TOKEN),
        &[
            ("Organism-Stack-Lease", lease["token"].as_str().unwrap()),
            ("Organism-Stack", "Shop"),
            ("Organism-Stage", "prod"),
        ],
        Some(json!({ "name": "shop" })),
    );
    assert_eq!(status, 201, "{body}");
    daemon.commit_artifact("shop", stores());
    let address = serving(&daemon, "shop");
    sql(&address, "a", "CREATE TABLE notes (body)");
    sql(&address, "a", "INSERT INTO notes VALUES ('red lamp')");
    ask(&address, "/put?name=b&key=k&value=v");
    let operator = daemon.mint(json!({
        "name": "export",
        "role": "deploy",
        "scope": { "stack": "Shop", "stages": ["prod"], "allow": ["operator"] },
    }));

    let directory = tempfile::tempdir().unwrap();
    let local = directory.path().join("local.ndjson");
    let remote = directory.path().join("remote.ndjson");
    let exports = [
        (&local, format!("socket {}", daemon.socket.display())),
        (&remote, format!("http://{}", daemon.remote.unwrap())),
    ];
    for (out, target) in exports {
        let output = match out == &local {
            true => daemon.organismctl(&to(out)),
            false => daemon.organismctl_remote(&operator.value, &to(out)),
        };
        let (stdout, stderr) = texts(&output);
        assert_eq!(output.status.code(), Some(0), "{stderr}\n{}", daemon.logs());
        let expected = format!("Exported 2 Room objects of App shop to {}\n", out.display());
        assert_eq!(stdout, expected);
        assert!(stderr.contains(&format!("organismd: {target}")), "{stderr}");
        let notice = "App shop will be down while its Room objects are copied.";
        assert!(stderr.contains(notice), "{stderr}");
        let values = written(out);
        assert_eq!(values[0]["objects"], 2);
        let notes = object_with(&values, "notes");
        assert_eq!(notes[1]["rows"][0][1], json!(["text", "red lamp"]));
        // The command returns only once the App serves.
        assert_eq!(ask(&address_of(&daemon), "/get?name=b&key=k"), "v");
        assert_unmarked(&bucket);
    }
    assert!(std::fs::read(&local).unwrap() == std::fs::read(&remote).unwrap());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
}

/// Shop's address once its copy has ended. Doesn't wait for the App to serve.
fn address_of(daemon: &Daemon) -> String {
    let view = app(daemon, "shop");
    assert!(view.get("copying").is_none(), "{view}");
    format!("127.0.0.1:{}", view["port"])
}

#[test]
fn a_failed_export_leaves_the_command_no_file_and_the_app_running() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    ask(&address, "/put?name=a&key=k&value=v");
    let contentless = "CREATE VIRTUAL TABLE boxes USING fts5(a, content='')";
    sql(&address, "b", contentless);
    let directory = tempfile::tempdir().unwrap();
    let output = daemon.organismctl(&to(&directory.path().join("rooms.ndjson")));
    let (stdout, stderr) = texts(&output);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(stdout, "");
    let error = stderr.lines().last().unwrap();
    for part in [
        "table \"boxes\": a contentless FTS5 table can't be read back",
        "App shop runs again",
    ] {
        assert!(error.contains(part), "{stderr}");
    }
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    assert_eq!(ask(&address_of(&daemon), "/get?name=a&key=k"), "v");
    assert_unmarked(&bucket);
}

/// Neither organismd nor the command may hold an object, or much of one.
#[test]
fn a_large_export_streams_with_bounded_memory() {
    const MIB: u64 = 1024 * 1024;
    const SIZE: usize = 208;
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    let address = store_app(&daemon);
    grow(&address, "big", SIZE);
    let directory = tempfile::tempdir().unwrap();
    let out = directory.path().join("rooms.ndjson");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_organismctl"))
        .args(to(&out))
        .env("ORGANISM_SOCKET", &daemon.socket)
        .env_remove("ORGANISM_URL")
        .env_remove("ORGANISM_API_TOKEN")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut peak = 0;
    let status = wait_until("the export", Duration::from_secs(300), || {
        // None once it has exited.
        peak = process_peak_memory(command.id()).unwrap_or(0).max(peak);
        command.try_wait().unwrap()
    });
    assert!(status.success(), "{}", daemon.logs());
    // In base64, which takes a third more.
    let size = out.metadata().unwrap().len();
    assert!(size > SIZE as u64 * MIB * 4 / 3, "{size}");
    for (what, peak) in [
        ("organismctl", peak),
        ("organismd", process_peak_memory(daemon.pid()).unwrap()),
    ] {
        assert!(peak > 0 && peak < 100 * MIB, "{what}: {} MiB", peak / MIB);
    }
    assert_eq!(
        sql(&address_of(&daemon), "big", "SELECT count(*) AS n FROM big"),
        json!([{ "n": SIZE }])
    );
}

/// A copy must not go on once another organismd may have the bucket.
#[test]
fn an_export_that_lost_the_bucket_lease_stops_and_the_next_organismd_starts_the_app() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = DaemonConfig {
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config);
    let address = store_app(&daemon);
    fill(&address, "big");
    let stream = held_export(&daemon, "shop");
    let copier = workerd_pid(&daemon).unwrap();
    proxy.stall();
    daemon.wait(TIMEOUT);
    assert!(!process_alive(copier), "the copier outlived the lease");
    proxy.resume();
    drop(stream);
    daemon.wait_for_log(
        "failed: organismd no longer holds the Bucket lease",
        TIMEOUT,
    );
    assert_eq!(record(&bucket, "shop")["copying"]["operation"], "export");
    wait_lease_out();

    let config = DaemonConfig {
        lease_ttl_seconds: Some(FINISHING_LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    let address = serving(&daemon, "shop");
    assert_unmarked(&bucket);
    wait_until("the room to open", TIMEOUT, || {
        let (status, body) = http_get(
            &address,
            "/sql?name=big&q=SELECT%20count(*)%20AS%20n%20FROM%20big",
        );
        (status == 200).then(|| assert_eq!(body, "[{\"n\":48}]"))
    });
}
