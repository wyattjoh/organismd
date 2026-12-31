//! organismd converts an App's stored data from layout 1 to layout 2 when it
//! restores the App under the workerd release that needs it. The pinned release
//! writes the data here, and the next one reads it back.

mod harness;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use age::secrecy::ExposeSecret as _;
use harness::{
    Cut, Daemon, DaemonConfig, Harness, TestBucket, Workerd, child_pids, counter, free_blocks,
    http_get, now_ms, only_worker, wait_until,
};
use serde_json::{Value, json};

/// For an Instance to start, or an effect of the App to show.
const INSTANCE_TIMEOUT: Duration = Duration::from_secs(30);
/// For a conversion, which first waits up to 40 s for the leases of the
/// Instances that ran before.
const CONVERSION_TIMEOUT: Duration = Duration::from_secs(90);
/// How long an App may still be reported unconverted before its conversion is
/// taken not to happen at all.
const UNCONVERTED_GRACE: Duration = Duration::from_secs(10);
const CONVERTING: &str = "converting its stored data to layout 2";

/// Where App shop's bucket `files` keeps what its Worker saw happen, so that a
/// test learns of it without a request to the App.
const SEEN: &str = "shop/buckets/files/seen";

/// A Worker with every kind of storage. Each effect that comes by itself (an
/// alarm, a Queue message, a cron trigger, a Workflow's end) leaves an object
/// `seen/<kind>/<name>` holding when it happened.
const EVERY_KIND: &str = r#"
import { DurableObject, WorkflowEntrypoint } from "cloudflare:workers";

const saw = (env, what, value = null) =>
  env.FILES.put(`seen/${what}`, JSON.stringify({ at: Date.now(), value }));
const hex = (bytes) => [...new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join("");

export class Room extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    ctx.storage.sql.exec("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body)");
  }
  async write(text) {
    this.ctx.storage.sql.exec("INSERT INTO notes (body) VALUES (?)", text);
    await this.ctx.storage.put(`key-${text}`, { text, list: [1, 2, 3] });
  }
  async read() {
    return {
      notes: this.ctx.storage.sql.exec("SELECT id, body FROM notes ORDER BY id").toArray(),
      keys: Object.fromEntries(await this.ctx.storage.list()),
    };
  }
  // Random bytes, which the log can't compress, each megabyte a write of its own.
  async fill(megabytes) {
    for (let i = 0; i < megabytes; i++) {
      const body = new Uint8Array(1 << 20);
      for (let at = 0; at < body.length; at += 65536) crypto.getRandomValues(body.subarray(at, at + 65536));
      this.ctx.storage.sql.exec("INSERT INTO notes (body) VALUES (?)", body);
      await this.ctx.storage.sync();
    }
  }
  async digest() {
    const digests = [];
    for (const { body } of this.ctx.storage.sql.exec("SELECT body FROM notes ORDER BY id"))
      digests.push(hex(await crypto.subtle.digest("SHA-256", body)));
    return digests;
  }
  async arm(at) { await this.ctx.storage.setAlarm(at); }
  async alarm() {
    await this.ctx.storage.put("fired", ((await this.ctx.storage.get("fired")) ?? 0) + 1);
    await saw(this.env, `alarm/${this.ctx.id.name}`);
  }
}

export class Flow extends WorkflowEntrypoint {
  async run(event, step) {
    const { sleep, wait } = event.payload;
    const first = await step.do("first", async () => 41);
    if (sleep) await step.sleep("nap", sleep);
    const got = wait ? (await step.waitForEvent("go", { type: "go", timeout: "1 hour" })).payload : null;
    return await step.do("last", async () => {
      await saw(this.env, `flow/${event.instanceId}`, got);
      return { sum: first + 1, got };
    });
  }
}

const routes = {
  write: (env, q) => env.ROOM.getByName(q.room).write(q.text),
  read: (env, q) => env.ROOM.getByName(q.room).read(),
  fill: (env, q) => env.ROOM.getByName(q.room).fill(Number(q.megabytes)),
  digest: (env, q) => env.ROOM.getByName(q.room).digest(),
  arm: (env, q) => env.ROOM.getByName(q.room).arm(Number(q.at)),
  sql: async (env, q) => (await env.DB.prepare(q.q).all()).results,
  "kv-put": (env, q) =>
    env.KV.put(q.key, q.size ? "z".repeat(Number(q.size)) : q.value, {
      metadata: { about: q.key },
      ...(q.ttl ? { expirationTtl: Number(q.ttl) } : {}),
    }),
  "kv-get": async (env, q) => {
    const { value, metadata } = await env.KV.getWithMetadata(q.key);
    return { value, metadata };
  },
  "kv-list": async (env) => (await env.KV.list()).keys,
  "r2-put": async (env, q) => {
    await env.FILES.put(q.key, "r".repeat(Number(q.size)), { customMetadata: { about: q.key } });
  },
  "r2-get": async (env, q) => {
    const object = await env.FILES.get(q.key);
    return object && { size: (await object.text()).length, metadata: object.customMetadata };
  },
  send: (env, q) => env.JOBS.send(q.message, q.delay ? { delaySeconds: Number(q.delay) } : {}),
  flow: async (env, q) => {
    await env.FLOW.create({ id: q.id, params: { sleep: q.sleep, wait: q.wait === "1" } });
  },
  "flow-status": async (env, q) => {
    const { status, output } = await (await env.FLOW.get(q.id)).status();
    return { status, output: output ?? null };
  },
  "flow-event": async (env, q) =>
    (await env.FLOW.get(q.id)).sendEvent({ type: "go", payload: q.payload }),
};

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    try {
      const result = await routes[url.pathname.slice(1)](env, Object.fromEntries(url.searchParams));
      return Response.json(result ?? null);
    } catch (error) {
      return new Response(String(error?.stack ?? error), { status: 500 });
    }
  },
  async queue(batch, env) {
    for (const message of batch.messages) await saw(env, `queue/${message.body}`);
    batch.ackAll();
  },
  async scheduled(event, env) { await saw(env, `cron/${event.scheduledTime}`); },
};
"#;

/// [`EVERY_KIND`] as an Artifact.
fn every_kind() -> Value {
    json!({
        "module": { "name": "worker.js", "content": EVERY_KIND },
        "config": {
            "compatibility_date": "2026-09-01",
            "durable_objects": { "bindings": [{ "name": "ROOM", "class_name": "Room" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Room"] }],
            "kv_namespaces": [{ "binding": "KV", "id": "cache" }],
            "d1_databases": [{ "binding": "DB", "database_name": "main", "database_id": "main" }],
            "r2_buckets": [{ "binding": "FILES", "bucket_name": "files" }],
            "queues": {
                "producers": [{ "binding": "JOBS", "queue": "jobs" }],
                "consumers": [{ "queue": "jobs", "max_batch_timeout": 0 }],
            },
            "workflows": [{ "binding": "FLOW", "name": "flow", "class_name": "Flow" }],
            "triggers": { "crons": ["* * * * *"] },
        },
    })
}

/// The Durable Object and R2 bindings of [`EVERY_KIND`] alone, for an App
/// with no objects but its own.
fn rooms() -> Value {
    let mut artifact = every_kind();
    let config = artifact["config"].as_object_mut().unwrap();
    for key in [
        "kv_namespaces",
        "d1_databases",
        "queues",
        "workflows",
        "triggers",
    ] {
        config.remove(key);
    }
    artifact
}

fn next() -> DaemonConfig {
    DaemonConfig {
        workerd: Workerd::Next,
        ..DaemonConfig::default()
    }
}

fn record(bucket: &TestBucket, name: &str) -> Value {
    let key = format!("_organism/apps/{name}.json");
    serde_json::from_str(&bucket.get(&key).expect("the App's record")).unwrap()
}

/// Every key, body and ETag of the App's Prefix, and of its record.
fn stored(bucket: &TestBucket, name: &str) -> BTreeMap<String, (Vec<u8>, String)> {
    let mut stored = bucket.versions(name);
    let record = format!("_organism/apps/{name}.json");
    stored
        .extend((bucket.versions("_organism/apps").into_iter()).filter(|(key, _)| *key == record));
    assert!(stored.len() > 1, "{:?}", stored.keys());
    stored
}

/// Fails unless both hold the same keys, bodies and ETags, naming the keys that
/// differ.
fn assert_untouched(
    before: &BTreeMap<String, (Vec<u8>, String)>,
    after: &BTreeMap<String, (Vec<u8>, String)>,
) {
    let changed: Vec<_> = (before.keys().chain(after.keys()))
        .filter(|key| before.get(*key) != after.get(*key))
        .collect();
    assert!(changed.is_empty(), "changed: {changed:?}");
}

fn app(daemon: &Daemon, name: &str) -> Value {
    let (status, app) = daemon.request("GET", &format!("/apps/{name}"), None);
    assert_eq!(status, 200, "{app}\n{}", daemon.logs());
    app
}

fn start_error(daemon: &Daemon, name: &str) -> String {
    (app(daemon, name)["startError"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// Polls the App until `check` returns `Some`, failing early with its
/// startError when nothing converts it.
fn wait_for_app<T>(
    daemon: &Daemon,
    name: &str,
    what: &str,
    timeout: Duration,
    mut check: impl FnMut(&Value) -> Option<T>,
) -> T {
    let started = Instant::now();
    loop {
        let app = app(daemon, name);
        if let Some(value) = check(&app) {
            return value;
        }
        let reason = app["startError"].as_str().unwrap_or_default();
        let waited = started.elapsed();
        assert!(
            waited < UNCONVERTED_GRACE || !reason.contains("has not been converted"),
            "waiting for App {name} {what}: {reason}"
        );
        assert!(waited < timeout, "App {name} is not {what}: {app}");
        thread::sleep(Duration::from_millis(200));
    }
}

/// Waits until the App serves, converted first if it must be, and returns the
/// address it serves on.
fn serving(daemon: &Daemon, name: &str) -> String {
    wait_for_app(daemon, name, "serving", CONVERSION_TIMEOUT, |app| {
        (app["instances"][0]["ready"] == true)
            .then(|| format!("127.0.0.1:{}", app["port"].as_u64().unwrap()))
    })
}

/// Waits until the App is stopped for a reason that is not the conversion
/// still running or not begun, and returns the reason.
fn refused(daemon: &Daemon, name: &str) -> String {
    wait_for_app(daemon, name, "refused", CONVERSION_TIMEOUT, |app| {
        let reason = app["startError"].as_str()?;
        let pending = ["has not been converted", CONVERTING];
        (!pending.iter().any(|text| reason.contains(text))).then(|| reason.to_owned())
    })
}

fn assert_no_instance(daemon: &Daemon, name: &str) {
    let app = app(daemon, name);
    assert!(app["instances"].as_array().unwrap().is_empty(), "{app}");
}

/// The answer of the App at `address` to `GET path`.
fn ask(address: &str, path: &str) -> Value {
    let (status, body) = http_get(address, path);
    assert_eq!(status, 200, "{path}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|_| panic!("{path}: {body}"))
}

/// When shop's Worker saw `what`, in Unix milliseconds, once it has.
fn seen(bucket: &TestBucket, what: &str) -> Option<u64> {
    let seen: Value = serde_json::from_str(&bucket.get(&format!("{SEEN}/{what}"))?).unwrap();
    Some(seen["at"].as_u64().unwrap())
}

fn wait_seen(bucket: &TestBucket, what: &str, timeout: Duration) -> u64 {
    wait_until(&format!("shop to see {what}"), timeout, || {
        seen(bucket, what)
    })
}

/// The latest minute a cron trigger ran for, in Unix milliseconds.
fn last_cron(bucket: &TestBucket) -> Option<u64> {
    (bucket.keys(&format!("{SEEN}/cron")).iter())
        .map(|key| key.rsplit('/').next().unwrap().parse().unwrap())
        .max()
}

fn sleep_until(at: u64) {
    thread::sleep(Duration::from_millis(at.saturating_sub(now_ms())));
}

/// The App's record names layout 2 and no conversion, and what only the older
/// release read is gone, which organismd deletes once the App serves.
fn assert_converted(bucket: &TestBucket, name: &str) {
    let record = record(bucket, name);
    assert_eq!(record["layout"], json!({ "number": 2 }), "{record}");
    let alarms = format!("{name}/v1/alarms");
    wait_until("the older alarm index to go", INSTANCE_TIMEOUT, || {
        bucket.keys(&alarms).is_empty().then_some(())
    });
}

/// Everything in shop that nothing changes by itself.
fn everything(address: &str) -> Value {
    let ask = |path: &str| ask(address, path);
    json!({
        "room": ask("/read?room=quiet"),
        "big": ask("/digest?room=big"),
        "d1": ask("/sql?q=SELECT%20*%20FROM%20items%20ORDER%20BY%20id"),
        "kvLarge": ask("/kv-get?key=large"),
        "kvSmall": ask("/kv-get?key=small"),
        "kvKeys": (ask("/kv-list").as_array().unwrap().iter())
            .filter(|key| key["name"] != "brief")
            .collect::<Vec<_>>(),
        "r2": ask("/r2-get?key=a/b.bin"),
        "flowDone": ask("/flow-status?id=done"),
        "flowWaiting": ask("/flow-status?id=waiting"),
    })
}

/// The bytes of snapshot and of log the bucket holds for shop's largest
/// Durable Object.
fn largest_object(bucket: &TestBucket) -> (u64, u64) {
    let mut objects = BTreeMap::<String, (u64, u64)>::new();
    for (key, size) in bucket.sizes("shop/v1/do") {
        for (kind, is_log) in [("/snapshot/", false), ("/log/", true)] {
            if let Some((object, _)) = key.split_once(kind) {
                let sizes = objects.entry(object.to_owned()).or_default();
                *(if is_log { &mut sizes.1 } else { &mut sizes.0 }) += size;
            }
        }
    }
    (objects.into_values().max_by_key(|sizes| sizes.0 + sizes.1)).unwrap_or_default()
}

/// Leaves room `big` with a snapshot and more than 8 MB of log after it.
/// workerd replaces a log as large as its snapshot by a new one, so the
/// snapshot is made larger first.
fn fill_log(bucket: &TestBucket, address: &str) {
    ask(address, "/fill?room=big&megabytes=12");
    wait_until("a snapshot of room big", INSTANCE_TIMEOUT, || {
        let (snapshot, log) = largest_object(bucket);
        (snapshot > 12 << 20 && log == 0).then_some(())
    });
    ask(address, "/fill?room=big&megabytes=9");
}

fn every_kind_survives(config: impl Fn(Workerd) -> DaemonConfig) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon_with(&bucket, config(Workerd::Pinned));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", every_kind());
    let address = serving(&daemon, "shop");

    ask(&address, "/write?room=quiet&text=one");
    ask(&address, "/write?room=quiet&text=two");
    fill_log(&bucket, &address);
    ask(
        &address,
        "/sql?q=CREATE%20TABLE%20items%20(id%20INTEGER%20PRIMARY%20KEY,%20name%20TEXT)",
    );
    for name in ["'lamp'", "'chair'"] {
        ask(
            &address,
            &format!("/sql?q=INSERT%20INTO%20items%20(name)%20VALUES%20({name})"),
        );
    }
    ask(&address, "/kv-put?key=small&value=v");
    ask(&address, "/kv-put?key=large&size=100000");
    ask(&address, "/kv-put?key=lasting&value=v&ttl=3600");
    ask(&address, "/r2-put?key=a/b.bin&size=300000");
    ask(&address, "/flow?id=done");
    ask(&address, "/flow?id=waiting&wait=1");
    ask(&address, "/send?message=before");
    wait_seen(&bucket, "queue/before", INSTANCE_TIMEOUT);
    wait_seen(&bucket, "flow/done", INSTANCE_TIMEOUT);
    // A trigger runs once a minute.
    wait_until("a cron trigger", Duration::from_secs(75), || {
        last_cron(&bucket)
    });
    let done = json!({ "status": "complete", "output": { "sum": 42, "got": null } });
    wait_until("the Workflow to be complete", INSTANCE_TIMEOUT, || {
        (ask(&address, "/flow-status?id=done") == done).then_some(())
    });

    let before = everything(&address);
    assert_eq!(
        before["room"]["notes"],
        json!([{ "id": 1, "body": "one" }, { "id": 2, "body": "two" }])
    );
    assert_eq!(
        before["room"]["keys"]["key-two"],
        json!({ "text": "two", "list": [1, 2, 3] })
    );
    assert_eq!(before["big"].as_array().unwrap().len(), 21);
    assert_eq!(
        before["d1"],
        json!([{ "id": 1, "name": "lamp" }, { "id": 2, "name": "chair" }])
    );
    assert_eq!(before["kvLarge"]["value"], "z".repeat(100_000));
    assert_eq!(before["kvLarge"]["metadata"], json!({ "about": "large" }));
    let lasting = (before["kvKeys"].as_array().unwrap().iter())
        .find(|key| key["name"] == "lasting")
        .expect("the key with a TTL");
    assert!(lasting["expiration"].is_u64(), "{lasting}");
    assert_eq!(
        before["r2"],
        json!({ "size": 300_000, "metadata": { "about": "a/b.bin" } })
    );
    assert_ne!(before["flowWaiting"]["status"], "complete");

    // What is still to come when organismd stops.
    let armed = now_ms();
    let (overdue, pending) = (armed + 8_000, armed + 45_000);
    ask(&address, "/kv-put?key=brief&value=v&ttl=60");
    ask(&address, "/send?message=delayed&delay=40");
    ask(&address, "/flow?id=asleep&sleep=40%20seconds");
    ask(&address, "/write?room=pending&text=kept");
    ask(&address, &format!("/arm?room=pending&at={pending}"));
    ask(&address, "/write?room=overdue&text=kept");
    ask(&address, &format!("/arm?room=overdue&at={overdue}"));
    assert_eq!(ask(&address, "/kv-get?key=brief")["value"], "v");
    daemon.stop();
    let coming = [
        "alarm/overdue",
        "alarm/pending",
        "queue/delayed",
        "flow/asleep",
    ];
    for what in coming {
        assert_eq!(seen(&bucket, what), None, "{what} before the stop");
    }
    let (_, log) = largest_object(&bucket);
    assert!(log > 8 << 20, "{log} bytes of log");
    let alarms = bucket.keys("shop/v1/alarms");
    assert!(alarms.len() >= 2, "{alarms:?}");
    sleep_until(overdue + 1_000);

    let started = now_ms();
    let daemon = harness.daemon_with(&bucket, config(Workerd::Next));
    let address = serving(&daemon, "shop");
    // No request until all of these came by themselves.
    assert!(wait_seen(&bucket, "alarm/overdue", INSTANCE_TIMEOUT) >= started);
    for (what, due) in [
        ("alarm/pending", pending),
        ("queue/delayed", armed + 40_000),
        ("flow/asleep", armed + 40_000),
    ] {
        let at = wait_seen(&bucket, what, Duration::from_secs(75));
        assert!(at >= due, "{what} came {} ms early", due - at);
    }
    wait_until("a cron trigger", Duration::from_secs(75), || {
        last_cron(&bucket).filter(|minute| *minute >= started)
    });

    let after = everything(&address);
    for (kind, stored) in before.as_object().unwrap() {
        assert_eq!(after[kind], *stored, "{kind}");
    }
    for room in ["overdue", "pending"] {
        let room = ask(&address, &format!("/read?room={room}"));
        assert_eq!(room["keys"]["fired"], 1, "{room}");
        assert_eq!(room["notes"], json!([{ "id": 1, "body": "kept" }]));
    }
    assert_eq!(
        ask(&address, "/flow-status?id=asleep"),
        json!({ "status": "complete", "output": { "sum": 42, "got": null } })
    );
    wait_until("the KV key to expire", Duration::from_secs(75), || {
        ask(&address, "/kv-get?key=brief")["value"]
            .is_null()
            .then_some(())
    });

    ask(&address, "/write?room=quiet&text=three");
    let notes = ask(&address, "/read?room=quiet")["notes"].clone();
    assert_eq!(notes[2], json!({ "id": 3, "body": "three" }), "{notes}");
    ask(&address, "/write?room=fresh&text=one");
    ask(
        &address,
        &format!("/arm?room=fresh&at={}", now_ms() + 1_000),
    );
    ask(&address, "/fill?room=big&megabytes=1");
    let digests = ask(&address, "/digest?room=big");
    let digests = digests.as_array().unwrap();
    assert_eq!(digests.len(), 22);
    assert_eq!(digests[..21], before["big"].as_array().unwrap()[..]);
    ask(
        &address,
        "/sql?q=INSERT%20INTO%20items%20(name)%20VALUES%20('desk')",
    );
    assert_eq!(
        ask(&address, "/sql?q=SELECT%20*%20FROM%20items%20WHERE%20id=3"),
        json!([{ "id": 3, "name": "desk" }])
    );
    ask(&address, "/kv-put?key=large&size=50000");
    assert_eq!(
        ask(&address, "/kv-get?key=large")["value"],
        "z".repeat(50_000)
    );
    ask(&address, "/r2-put?key=new.bin&size=10");
    assert_eq!(ask(&address, "/r2-get?key=new.bin")["size"], 10);
    ask(&address, "/send?message=after");
    ask(&address, "/flow?id=after");
    ask(&address, "/flow-event?id=waiting&payload=hello");
    for what in ["alarm/fresh", "queue/after", "flow/after", "flow/waiting"] {
        wait_seen(&bucket, what, INSTANCE_TIMEOUT);
    }
    let answered = json!({ "status": "complete", "output": { "sum": 42, "got": "hello" } });
    wait_until("the Workflow to get its event", INSTANCE_TIMEOUT, || {
        (ask(&address, "/flow-status?id=waiting") == answered).then_some(())
    });
    assert_converted(&bucket, "shop");
}

#[test]
fn every_kind_of_storage_survives_a_conversion_with_shared_credentials() {
    every_kind_survives(|workerd| DaemonConfig {
        workerd,
        ..DaemonConfig::default()
    });
}

#[test]
fn every_kind_of_storage_survives_a_conversion_with_prefix_credentials() {
    let identity = age::x25519::Identity::generate().to_string();
    every_kind_survives(|workerd| DaemonConfig {
        workerd,
        storage_credentials: Some(json!({ "mode": "prefix", "backend": "seaweedfs" })),
        secrets_identity: Some(identity.expose_secret().to_owned()),
        ..DaemonConfig::default()
    });
}

/// The Bucket lease of the runs that are cut.
const LEASE_TTL: Duration = Duration::from_secs(4);
/// The Bucket lease of the runs that finish the conversion. They must outlast a
/// store that stalls for a few seconds, which the short lease does not.
const FINISHING_LEASE_TTL: Duration = Duration::from_secs(12);
/// How long an Instance killed outright keeps the objects it opened.
const OWNERSHIP_LEASE: Duration = Duration::from_secs(24);
/// Cuts tried at once, each on an App of its own.
const LANES: u16 = 4;

/// A layout-1 App with three objects, two of them with an alarm to come, as
/// the pinned release leaves it: every object of its bucket. One alarm is due
/// soon after, the other within a minute, so the first cuts find it pending
/// and the later ones overdue.
fn small_app(harness: &Harness, port_range: (u16, u16)) -> Vec<(String, Vec<u8>)> {
    let bucket = harness.bucket();
    let config = DaemonConfig {
        port_range: Some(port_range),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", rooms());
    let address = serving(&daemon, "shop");
    for room in ["quiet", "soon", "late"] {
        ask(&address, &format!("/write?room={room}&text=kept"));
    }
    ask(
        &address,
        &format!("/arm?room=late&at={}", now_ms() + 60_000),
    );
    ask(&address, &format!("/arm?room=soon&at={}", now_ms() + 6_000));
    daemon.stop();
    for room in ["soon", "late"] {
        assert_eq!(seen(&bucket, &format!("alarm/{room}")), None, "{room}");
    }
    (bucket.all_keys().into_iter())
        .filter(|key| key != "_organism/lease.json")
        .map(|key| {
            let body = bucket.get_bytes(&key).expect("the listed object");
            (key, body)
        })
        .collect()
}

/// Converts a copy of `app`, cutting organismd off at its `at`-th write and
/// killing it there, then lets another organismd finish. Returns whether the
/// conversion made that many writes.
fn cut_and_resume(
    harness: &Harness,
    app: &[(String, Vec<u8>)],
    port_range: (u16, u16),
    at: usize,
    cut: Cut,
) -> bool {
    let bucket = harness.bucket();
    for (key, body) in app {
        bucket.put_bytes(key, body);
    }
    let config = || DaemonConfig {
        port_range: Some(port_range),
        lease_ttl_seconds: Some(FINISHING_LEASE_TTL.as_secs()),
        ..next()
    };
    let proxy = harness.proxy();
    proxy.cut_writes(&["/shop/v1/", "/_organism/apps/shop.json"], at, cut);
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
            ..config()
        },
    );
    let reached = wait_for_app(&daemon, "shop", "converted", CONVERSION_TIMEOUT, |app| {
        if proxy.cut() {
            return Some(true);
        }
        let finished =
            app["instances"][0]["ready"] == true && bucket.keys("shop/v1/alarms").is_empty();
        finished.then_some(false)
    });
    let mut recorded = false;
    if reached {
        daemon.kill();
        recorded = record(&bucket, "shop")["layout"] == json!({ "number": 2 });
        // organismd waits a sixth of its own TTL past the lease's expiry.
        thread::sleep(LEASE_TTL + FINISHING_LEASE_TTL / 6 + Duration::from_millis(500));
        daemon = harness.daemon_with(&bucket, config());
    }

    let context = format!("write {at}, {cut:?}");
    let address = serving(&daemon, "shop");
    // Before any request to the objects.
    for room in ["soon", "late"] {
        wait_until(
            &format!("alarm {room} to fire ({context})"),
            Duration::from_secs(75),
            || seen(&bucket, &format!("alarm/{room}")),
        );
    }
    for room in ["quiet", "soon", "late"] {
        let path = format!("/read?room={room}");
        if recorded {
            // The Instance killed with organismd may have opened the object,
            // and holds it until its lease runs out (ADR 0030).
            wait_until(
                &format!("room {room} to be free ({context})"),
                OWNERSHIP_LEASE + Duration::from_secs(10),
                || {
                    let (status, body) = http_get(&address, &path);
                    let held = status == 500 && body.contains("Network connection lost");
                    (!held).then_some(())
                },
            );
        }
        let read = ask(&address, &path);
        let kept = json!([{ "id": 1, "body": "kept" }]);
        assert_eq!(read["notes"], kept, "{room}, {context}");
        assert_eq!(
            read["keys"]["key-kept"]["text"], "kept",
            "{room}, {context}"
        );
        ask(&address, &format!("/write?room={room}&text=more"));
        let read = ask(&address, &format!("/read?room={room}"));
        assert_eq!(read["notes"][1]["body"], "more", "{room}, {context}");
    }
    // Killed once layout 2 was recorded, organismd leaves the older alarm index,
    // which nothing reads any more.
    if !recorded {
        assert_converted(&bucket, "shop");
    }
    daemon.stop();
    reached
}

#[test]
fn a_conversion_cut_at_any_write_is_finished_by_the_next_organismd() {
    let harness = Harness::start();
    let ports = free_blocks(LANES);
    let (runs, cuts) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let finished = AtomicBool::new(false);
    thread::scope(|scope| {
        for lane in 0..LANES {
            let (harness, runs, cuts, finished) = (&harness, &runs, &cuts, &finished);
            scope.spawn(move || {
                let first = ports + 4 * lane;
                let port_range = (first, first + 3);
                let app = small_app(harness, port_range);
                while !finished.load(Ordering::SeqCst) {
                    let run = runs.fetch_add(1, Ordering::SeqCst);
                    let cut = [Cut::BeforeStore, Cut::AfterStore][run % 2];
                    if cut_and_resume(harness, &app, port_range, run / 2 + 1, cut) {
                        cuts.fetch_add(1, Ordering::SeqCst);
                    } else {
                        finished.store(true, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    // Both ways to cut the marker, two writes for each of three objects, the
    // alarm index's two and the finished record.
    let cuts = cuts.into_inner();
    assert!(cuts >= 20, "only {cuts} cuts");
}

/// Runs the Apps `names`, each a [`counter`] asked twice, under the pinned
/// release, and stops it.
fn counted(harness: &Harness, bucket: &TestBucket, names: &[&str]) {
    let mut daemon = harness.daemon(bucket);
    for name in names {
        daemon.create_app(name);
        daemon.commit_artifact(name, counter());
        let address = serving(&daemon, name);
        for count in ["1", "2"] {
            assert_eq!(http_get(&address, "/?name=a"), (200, count.into()));
        }
    }
    daemon.stop();
}

/// The key of the App's one object's `own.json`.
fn own_json(bucket: &TestBucket, name: &str) -> String {
    (bucket.keys(&format!("{name}/v1/do")).into_iter())
        .find(|key| key.ends_with("/own.json"))
        .expect("an object's own.json")
}

#[test]
fn an_app_that_cannot_be_converted_holds_up_no_other_and_the_api_answers() {
    const CORRUPT: &str = "not a leader record";
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(&harness, &bucket, &["bad", "blog", "shop"]);
    let corrupt = own_json(&bucket, "bad");
    bucket.put(&corrupt, CORRUPT);

    let proxy = harness.proxy();
    // The answer to the first request for an object of shop's.
    proxy.hold_first_response_matching("/shop/v1/do/");
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            request_timeout: Some(Duration::from_secs(10)),
            ..next()
        },
    );
    wait_for_app(
        &daemon,
        "shop",
        "being converted",
        CONVERSION_TIMEOUT,
        |_| proxy.holding_response().then_some(()),
    );
    let (status, response) = daemon.request("GET", "/status", None);
    assert_eq!(status, 200, "{response}");
    let artifact = daemon.stage(counter());
    let commit = |name: &str| {
        daemon.request(
            "POST",
            &format!("/apps/{name}/commit"),
            Some(only_worker(name, &artifact)),
        )
    };
    let assert_converting = || {
        let reason = start_error(&daemon, "shop");
        assert!(reason.contains(CONVERTING), "{reason}");
        assert_no_instance(&daemon, "shop");
        let (status, response) = commit("shop");
        assert_eq!(status, 409, "{response}");
        let error = response["error"].as_str().unwrap_or_default();
        assert!(error.contains(CONVERTING), "{response}");
    };
    assert_converting();
    assert_eq!(
        http_get(&serving(&daemon, "blog"), "/?name=a"),
        (200, "3".into())
    );
    let reason = refused(&daemon, "bad");
    assert!(reason.contains("own.json"), "{reason}");
    assert_converting();

    proxy.forward_held_response();
    assert_eq!(
        http_get(&serving(&daemon, "shop"), "/?name=a"),
        (200, "3".into())
    );
    for name in ["blog", "shop"] {
        assert_converted(&bucket, name);
    }
    assert_eq!(start_error(&daemon, "bad"), reason);
    assert_no_instance(&daemon, "bad");
    assert_eq!(commit("bad").0, 409);
    assert_eq!(bucket.get(&corrupt).as_deref(), Some(CORRUPT));
}

#[test]
fn an_app_a_newer_workerd_already_ran_on_is_refused_and_left_untouched() {
    const LEADER: &str = r#"{"node":"","epoch":1,"from":1}"#;
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(&harness, &bucket, &["shop", "blog"]);
    // An object's leader, and the alarm index's.
    let object = own_json(&bucket, "shop").replace("/own.json", "/leader.json");
    bucket.put(&object, LEADER);
    bucket.put("blog/v1/system/alarms/leader.json", LEADER);
    let before = ["shop", "blog"].map(|name| (name, stored(&bucket, name)));

    let proxy = harness.proxy();
    let paths = ["/shop/", "/blog/", "/_organism/apps/"];
    proxy.cut_writes(&paths, 0, Cut::BeforeStore);
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..next()
        },
    );
    for (name, _) in &before {
        let reason = refused(&daemon, name);
        assert!(
            reason.contains("leader.json") || reason.contains("newer workerd"),
            "{reason}"
        );
    }
    // Longer than a first retry would take.
    thread::sleep(Duration::from_secs(5));
    for (name, _) in &before {
        assert_no_instance(&daemon, name);
    }
    assert_eq!(child_pids(daemon.pid()), Vec::<u32>::new());
    daemon.stop();
    assert_eq!(proxy.writes(), 0, "{}", daemon.logs());
    for (name, before) in &before {
        assert_untouched(before, &stored(&bucket, name));
    }
}

#[test]
fn an_app_whose_old_instance_may_still_run_is_left_untouched_until_its_lease_ends() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "1".into()));
    let (key, mut node) = (bucket.keys("shop/v1/nodes").into_iter())
        .filter(|key| key.ends_with(".json"))
        .find_map(|key| {
            let node: Value = serde_json::from_str(&bucket.get(&key)?).ok()?;
            Some((key, node))
        })
        .expect("the Instance's node record");
    let expires = node["expires_ms"].as_u64().expect("when the lease ends");
    assert!(expires > now_ms(), "{node}");
    daemon.stop();
    node["expires_ms"] = json!(now_ms() + 600_000);
    bucket.put(&key, &node.to_string());
    let before = stored(&bucket, "shop");

    let proxy = harness.proxy();
    let paths = ["/shop/", "/_organism/apps/"];
    proxy.cut_writes(&paths, 0, Cut::BeforeStore);
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..next()
        },
    );
    let id = key.rsplit('/').next().unwrap().trim_end_matches(".json");
    wait_for_app(
        &daemon,
        "shop",
        "held up by its old Instance",
        CONVERSION_TIMEOUT,
        |app| {
            assert!(app["instances"].as_array().unwrap().is_empty(), "{app}");
            app["startError"].as_str()?.contains(id).then_some(())
        },
    );
    assert_eq!(child_pids(daemon.pid()), Vec::<u32>::new());
    assert_eq!(proxy.writes(), 0, "{}", daemon.logs());
    assert_untouched(&before, &stored(&bucket, "shop"));

    // The lease ends, and a retry converts the App.
    node["expires_ms"] = json!(now_ms() - 60_000);
    bucket.put(&key, &node.to_string());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "2".into()));
    assert_converted(&bucket, "shop");
}

#[test]
fn the_older_release_refuses_a_converted_app_and_changes_nothing() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(&harness, &bucket, &["shop"]);
    let mut daemon = harness.daemon_with(&bucket, next());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    assert_converted(&bucket, "shop");
    daemon.stop();

    let before = stored(&bucket, "shop");
    let mut daemon = harness.daemon(&bucket);
    daemon.wait_restored();
    let reason = start_error(&daemon, "shop");
    assert!(reason.contains("does not know"), "{reason}");
    assert_no_instance(&daemon, "shop");
    assert_eq!(child_pids(daemon.pid()), Vec::<u32>::new());
    daemon.stop();
    assert_untouched(&before, &stored(&bucket, "shop"));

    let daemon = harness.daemon_with(&bucket, next());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "4".into()));
}
