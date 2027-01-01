//! The discard of a failed import: the object that the import left half written
//! is emptied, nothing else is, and the App starts.

mod harness;

use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::layouts::*;
use harness::{
    Daemon, DaemonConfig, Harness, Ndjson, Proxy, TestBucket, child_pids, http_get, now_ms,
    process_args, signal, wait_until,
};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);
const DISCARD: &str = "/apps/shop/durable-objects/discard";
const HELD: &str = "ended after at least 1 of 3: organismd stopped meanwhile";
/// Where an import tries its statements, as workerd names the namespace.
const REHEARSAL: &str = "shop/v1/do/CxhjhVQkYLtf1UuB0LGIEQ";

/// A class that puts any key and runs any SQL.
const ROOMS: &str = r#"
import { DurableObject } from "cloudflare:workers";

export class Room extends DurableObject {
  async fetch(request) {
    const q = new URL(request.url).searchParams;
    const { storage, id } = this.ctx;
    if (q.has("key")) await storage.put(q.get("key"), q.get("value"));
    if (q.has("sql")) storage.sql.exec(q.get("sql"));
    if (q.has("at")) await storage.setAlarm(Number(q.get("at")));
    return Response.json({
      id: id.toString(),
      keys: Object.fromEntries(await storage.list()),
      tables: storage.sql
        .exec("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE '%\\_%' ESCAPE '\\'")
        .raw().toArray().flat(),
      alarm: await storage.getAlarm(),
    });
  }
  async alarm() { await this.ctx.storage.put("fired", "yes"); }
}

export default {
  fetch: (request, env) =>
    env.ROOM.getByName(new URL(request.url).searchParams.get("name")).fetch(request),
};
"#;

fn rooms_artifact() -> Value {
    json!({
        "module": { "name": "worker.js", "content": ROOMS },
        "config": {
            "compatibility_date": "2026-01-01",
            "durable_objects": { "bindings": [{ "name": "ROOM", "class_name": "Room" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Room"] }],
        },
    })
}

/// What the import of App shop that was cut short left.
struct Left {
    /// The ID of the object `half`.
    half: String,
    /// When its alarm is due.
    due: u64,
}

/// Runs App shop, whose room `half` an import has begun to write, and marks it
/// as an organismd does that is killed meanwhile.
fn interrupted(harness: &Harness, bucket: &TestBucket) -> Left {
    let mut daemon = harness.daemon(bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", rooms_artifact());
    let address = serving(&daemon, "shop");
    let later = now_ms() + 3_600_000;
    ask(&address, &format!("/?name=whole&key=k&value=v&at={later}"));
    let contentless = "CREATE%20VIRTUAL%20TABLE%20boxes%20USING%20fts5(a,content='')";
    ask(&address, &format!("/?name=unreadable&sql={contentless}"));
    ask(&address, "/?name=own&key=__organismd_import&value=mine");
    let due = now_ms() + 15_000;
    let half = ask(
        &address,
        &format!("/?name=half&key=__organismd_import&value=0a&sql=CREATE%20TABLE%20t(a)&at={due}"),
    );
    ask(&address, "/?name=half&key=k&value=v");
    daemon.stop();
    assert!(now_ms() < due, "the alarm of the half-written room has run");
    bucket.put(&format!("{REHEARSAL}/0b/leader.json"), "{}");
    mark(bucket);
    Left {
        half: half["id"].as_str().unwrap().to_owned(),
        due,
    }
}

/// Marks App shop for an import that began to write.
fn mark(bucket: &TestBucket) {
    let mut record = record(bucket, "shop");
    record["copying"] = json!({
        "id": "0a",
        "class": { "script": "shop", "className": "Room" },
        "operation": "import",
        "writing": { "plan": "0b", "objects": 3, "done": 1 },
    });
    bucket.put("_organism/apps/shop.json", &record.to_string());
}

fn wait_held(daemon: &Daemon) {
    wait_for_app(daemon, "shop", "held", TIMEOUT, |app| {
        app["startError"].as_str()?.contains(HELD).then_some(())
    });
    assert_no_instance(daemon, "shop");
}

/// Asserts that App shop serves with room `half` empty and every other whole.
fn assert_discarded(daemon: &Daemon, bucket: &TestBucket, left: &Left) {
    let address = serving(daemon, "shop");
    let record = record(bucket, "shop");
    assert!(record.get("copying").is_none(), "{record}");
    let view = app(daemon, "shop");
    assert!(view.get("copying").is_none(), "{view}");
    assert!(view.get("startError").is_none(), "{view}");
    assert_eq!(bucket.keys(REHEARSAL), Vec::<String>::new());

    sleep_until(left.due + 3_000);
    // A copier that was killed keeps its objects for a while.
    let half = wait_until("the emptied room", TIMEOUT, || {
        let (status, body) = http_get(&address, "/?name=half");
        (status == 200).then(|| serde_json::from_str::<Value>(&body).unwrap())
    });
    assert_eq!(
        half,
        json!({ "id": left.half, "keys": {}, "tables": [], "alarm": null })
    );
    let whole = ask(&address, "/?name=whole");
    assert_eq!(whole["keys"], json!({ "k": "v" }));
    assert!(whole["alarm"].is_u64(), "{whole}");
    let own = ask(&address, "/?name=own");
    assert_eq!(own["keys"], json!({ "__organismd_import": "mine" }));
    let unreadable = ask(&address, "/?name=unreadable");
    assert_eq!(unreadable["tables"], json!(["boxes"]));
    let used = ask(&address, "/?name=half&key=k&value=new");
    assert_eq!(used["keys"], json!({ "k": "new" }));
}

fn start(daemon: &Daemon) -> Ndjson {
    Ndjson::post_local(&daemon.socket, DISCARD, EXPORT_TIMEOUT)
}

fn rest(stream: &mut Ndjson) -> Vec<Value> {
    std::iter::from_fn(|| stream.next_value()).collect()
}

/// Discards the import, whose lines are the last of a whole discard.
fn discard(daemon: &Daemon) {
    let lines = rest(&mut start(daemon));
    let whole = [
        json!({ "control": "discarded", "emptied": 1, "whole": 3 }),
        json!({ "control": "done", "started": true }),
    ];
    assert!(lines.ends_with(&whole), "{lines:?}\n{}", daemon.logs());
}

#[test]
fn discard_empties_only_the_half_written_object() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let left = interrupted(&harness, &bucket);
    let daemon = harness.daemon(&bucket);
    wait_held(&daemon);
    let output = daemon.organismctl(&["do", "shop", "discard"]);
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert_eq!(output.status.code(), Some(0), "{stderr}\n{}", daemon.logs());
    let said = "Discarded the import into App shop: 1 half-written objects were emptied, and 3 whole ones stay\n";
    assert_eq!(stdout, said);
    assert_discarded(&daemon, &bucket, &left);
}

#[test]
fn only_a_held_app_whose_copier_is_gone_is_discarded() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    assert_eq!(daemon.request("POST", DISCARD, None).0, 404);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", rooms_artifact());
    let address = serving(&daemon, "shop");
    let (status, body) = daemon.request("POST", DISCARD, None);
    assert_eq!(status, 409, "{body}");
    let why = "App shop has no failed import to discard";
    assert_eq!(body["error"], why);
    ask(&address, "/?name=whole");
    // An Instance that stops in time takes its lease with it.
    let (key, mut lease) = wait_until("shop's lease", INSTANCE_TIMEOUT, || {
        (bucket.keys("shop/v1/nodes").into_iter())
            .filter(|key| key.ends_with(".json"))
            .find_map(|key| {
                let lease = serde_json::from_str::<Value>(&bucket.get(&key)?).ok()?;
                Some((key, lease))
            })
    });
    daemon.stop();

    mark(&bucket);
    lease["expires_ms"] = json!(now_ms() + 600_000);
    bucket.put(&key, &lease.to_string());
    let daemon = harness.daemon(&bucket);
    let reason = wait_for_app(&daemon, "shop", "held", TIMEOUT, |app| {
        let reason = app["startError"].as_str()?;
        (reason.contains("may still run") && reason.contains("has not ended"))
            .then(|| reason.to_owned())
    });
    let (status, body) = daemon.request("POST", DISCARD, None);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], reason);
    assert_no_instance(&daemon, "shop");

    lease["expires_ms"] = json!(now_ms() - 60_000);
    bucket.put(&key, &lease.to_string());
    wait_held(&daemon);
    let lines = rest(&mut start(&daemon));
    let none = json!({ "control": "discarded", "emptied": 0, "whole": 0 });
    assert!(lines.contains(&none), "{lines:?}");
    serving(&daemon, "shop");
}

/// organismd, whose storage requests go through the proxy, and a discard of
/// room `half` whose write waits there.
fn emptying(harness: &Harness, bucket: &TestBucket, left: &Left) -> (Proxy, Daemon, Ndjson) {
    let proxy = harness.proxy();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(bucket, config);
    wait_held(&daemon);
    let objects = bucket.keys("shop/v1/do");
    let root = objects.iter().find_map(|key| key.split_once(&left.half));
    let (namespace, _) = root.expect("the room's objects");
    let log = format!("PUT /{}/{namespace}{}/log/", bucket.name, left.half);
    proxy.hold_matching(&log);
    let mut stream = start(&daemon);
    stream.until(EXPORT_TIMEOUT, |line| line["phase"] == "emptying");
    wait_until("the write that empties the room", TIMEOUT, || {
        proxy.holding().then_some(())
    });
    (proxy, daemon, stream)
}

#[test]
fn a_discard_whose_copier_is_killed_leaves_the_app_held_and_the_next_finishes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let left = interrupted(&harness, &bucket);
    let (proxy, daemon, mut stream) = emptying(&harness, &bucket, &left);
    let (status, body) = daemon.request("POST", DISCARD, None);
    assert_eq!(status, 409, "{body}");
    let why = body["error"].as_str().unwrap();
    assert!(why.contains("another exclusive operation"), "{why}");

    let copier = (child_pids(daemon.pid()).into_iter())
        .find(|pid| process_args(*pid).is_some_and(|args| args[0].ends_with("workerd")));
    signal(copier.expect("the copier"), libc::SIGKILL);
    proxy.release_held();
    let lines = rest(&mut stream);
    let error = lines.iter().find(|line| line["control"] == "error");
    let why = error.expect("an error")["message"].as_str().unwrap();
    assert!(why.contains(&left.half), "{why}");
    let done = json!({
        "control": "done", "started": false, "held": "organismd stopped meanwhile",
    });
    assert_eq!(lines.last(), Some(&done), "{lines:?}");
    wait_held(&daemon);
    assert_eq!(record(&bucket, "shop")["copying"]["writing"]["done"], 1);

    discard(&daemon);
    assert_discarded(&daemon, &bucket, &left);
}

#[test]
fn a_discard_whose_organismd_is_killed_leaves_the_app_held_and_the_next_finishes() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let left = interrupted(&harness, &bucket);
    let (proxy, mut daemon, stream) = emptying(&harness, &bucket, &left);
    daemon.kill();
    drop(stream);
    proxy.release_held();
    assert_eq!(record(&bucket, "shop")["copying"]["writing"]["done"], 1);
    wait_lease_out();
    let config = DaemonConfig {
        lease_ttl_seconds: Some(FINISHING_LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    wait_held(&daemon);
    discard(&daemon);
    assert_discarded(&daemon, &bucket, &left);
}

#[test]
fn a_discard_that_empties_finishes_without_its_client() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let left = interrupted(&harness, &bucket);
    let (proxy, daemon, stream) = emptying(&harness, &bucket, &left);
    drop(stream);
    // Long enough for organismd to see that the client is gone.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(app(&daemon, "shop")["copying"]["phase"], "emptying");
    proxy.forward_held();
    assert_discarded(&daemon, &bucket, &left);
}

/// As when `portRange` has changed, or another process has the ports.
#[test]
fn a_held_app_whose_ports_are_taken_moves_before_it_is_discarded() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let left = interrupted(&harness, &bucket);
    let before = record(&bucket, "shop")["port"].as_u64().unwrap();
    let _squatter = std::net::TcpListener::bind(("127.0.0.1", before as u16)).unwrap();
    let (proxy, daemon, mut stream) = emptying(&harness, &bucket, &left);
    // The copier runs there, so that is recorded, and the App still held.
    let moved = record(&bucket, "shop");
    assert_ne!(moved["port"], before, "{moved}");
    assert_eq!(moved["copying"]["writing"]["done"], 1, "{moved}");
    proxy.forward_held();
    let lines = rest(&mut stream);
    let done = json!({ "control": "done", "started": true });
    assert_eq!(lines.last(), Some(&done), "{lines:?}\n{}", daemon.logs());
    assert_discarded(&daemon, &bucket, &left);
    assert_eq!(record(&bucket, "shop")["port"], moved["port"]);
    assert_eq!(app(&daemon, "shop")["port"], moved["port"]);
}

#[test]
fn a_held_app_whose_own_key_is_refused_is_discarded_with_organismds() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let left = interrupted(&harness, &bucket);
    let proxy = harness.proxy();
    let identity = age::x25519::Identity::generate().to_string();
    let config = DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        storage_credentials: Some(json!({ "mode": "prefix", "backend": "seaweedfs" })),
        secrets_identity: Some(identity.expose_secret().to_owned()),
        ..DaemonConfig::default()
    };
    proxy.refuse_matching(Some("/shop/organism-credentials-probe"));
    let daemon = harness.daemon_with(&bucket, config);
    wait_held(&daemon);
    discard(&daemon);
    assert_discarded(&daemon, &bucket, &left);
    let view = app(&daemon, "shop");
    assert_eq!(view["storageCredentials"]["state"], "error", "{view}");
}

#[test]
fn a_whole_discard_whose_organismd_is_killed_meanwhile_needs_no_other() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let left = interrupted(&harness, &bucket);
    let (proxy, mut daemon, stream) = emptying(&harness, &bucket, &left);
    // What follows the last object: the rehearsal goes once the copier has.
    proxy.hold_first_response_matching("CxhjhVQkYLtf1UuB0LGIEQ/0b/leader.json");
    proxy.forward_held();
    wait_until("the end of the rehearsal", TIMEOUT, || {
        proxy.holding_response().then_some(())
    });
    daemon.kill();
    drop(stream);
    proxy.drop_held_response();
    let mark = record(&bucket, "shop")["copying"].clone();
    assert_eq!(mark["operation"], "import", "{mark}");
    assert!(mark.get("writing").is_none(), "{mark}");
    wait_lease_out();
    let config = DaemonConfig {
        lease_ttl_seconds: Some(FINISHING_LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    };
    let daemon = harness.daemon_with(&bucket, config);
    assert_discarded(&daemon, &bucket, &left);
}
