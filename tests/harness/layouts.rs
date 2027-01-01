//! What the tests of both conversions of stored data share: Workers with every
//! kind of storage, what they leave and how it is found again, and what the
//! bucket holds of an App.

use std::collections::BTreeMap;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{
    Cut, Daemon, DaemonConfig, Harness, Ndjson, TestBucket, Workerd, counter, http_get, now_ms,
    wait_until,
};

/// For an Instance to start, or an effect of the App to show.
pub const INSTANCE_TIMEOUT: Duration = Duration::from_secs(30);
/// For a conversion, which first waits up to 40 s for the leases of the
/// Instances that ran before.
pub const CONVERSION_TIMEOUT: Duration = Duration::from_secs(90);
/// How long an App may still be reported unconverted before its conversion is
/// taken not to happen at all.
pub const UNCONVERTED_GRACE: Duration = Duration::from_secs(10);
pub const CONVERTING: &str = "converting its stored data to layout 2";

/// Where App shop's bucket `files` keeps what its Worker saw happen, so that a
/// test learns of it without a request to the App.
pub const SEEN: &str = "shop/buckets/files/seen";

/// A Worker with every kind of storage. Each effect that comes by itself (an
/// alarm, a Queue message, a cron trigger, a Workflow's end) leaves an object
/// `seen/<kind>/<name>` holding when it happened.
pub const EVERY_KIND: &str = r#"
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
  async disarm() { await this.ctx.storage.deleteAlarm(); }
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
  disarm: (env, q) => env.ROOM.getByName(q.room).disarm(),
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
pub fn every_kind() -> Value {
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
pub fn rooms() -> Value {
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

/// organismd as it was before the pinned release needed layout 2.
pub fn previous() -> DaemonConfig {
    DaemonConfig {
        workerd: Workerd::Previous,
        ..DaemonConfig::default()
    }
}

pub fn record(bucket: &TestBucket, name: &str) -> Value {
    let key = format!("_organism/apps/{name}.json");
    serde_json::from_str(&bucket.get(&key).expect("the App's record")).unwrap()
}

/// Every key, body and ETag of the App's Prefix, and of its record.
pub fn stored(bucket: &TestBucket, name: &str) -> BTreeMap<String, (Vec<u8>, String)> {
    let mut stored = bucket.versions(name);
    let record = format!("_organism/apps/{name}.json");
    stored
        .extend((bucket.versions("_organism/apps").into_iter()).filter(|(key, _)| *key == record));
    assert!(stored.len() > 1, "{:?}", stored.keys());
    stored
}

/// Fails unless both hold the same keys, bodies and ETags, naming the keys that
/// differ.
pub fn assert_untouched(
    before: &BTreeMap<String, (Vec<u8>, String)>,
    after: &BTreeMap<String, (Vec<u8>, String)>,
) {
    let changed: Vec<_> = (before.keys().chain(after.keys()))
        .filter(|key| before.get(*key) != after.get(*key))
        .collect();
    assert!(changed.is_empty(), "changed: {changed:?}");
}

pub fn app(daemon: &Daemon, name: &str) -> Value {
    let (status, app) = daemon.request("GET", &format!("/apps/{name}"), None);
    assert_eq!(status, 200, "{app}\n{}", daemon.logs());
    app
}

pub fn start_error(daemon: &Daemon, name: &str) -> String {
    (app(daemon, name)["startError"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// Polls the App until `check` returns `Some`, failing early with its
/// startError when nothing converts it.
pub fn wait_for_app<T>(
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
pub fn serving(daemon: &Daemon, name: &str) -> String {
    wait_for_app(daemon, name, "serving", CONVERSION_TIMEOUT, |app| {
        (app["instances"][0]["ready"] == true)
            .then(|| format!("127.0.0.1:{}", app["port"].as_u64().unwrap()))
    })
}

/// Waits until the App is stopped for a reason that is not the conversion
/// still running or not begun, and returns the reason.
pub fn refused(daemon: &Daemon, name: &str) -> String {
    wait_for_app(daemon, name, "refused", CONVERSION_TIMEOUT, |app| {
        let reason = app["startError"].as_str()?;
        let pending = ["has not been converted", CONVERTING];
        (!pending.iter().any(|text| reason.contains(text))).then(|| reason.to_owned())
    })
}

pub fn assert_no_instance(daemon: &Daemon, name: &str) {
    let app = app(daemon, name);
    assert!(app["instances"].as_array().unwrap().is_empty(), "{app}");
}

/// The answer of the App at `address` to `GET path`.
pub fn ask(address: &str, path: &str) -> Value {
    let (status, body) = http_get(address, path);
    assert_eq!(status, 200, "{path}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|_| panic!("{path}: {body}"))
}

/// Longer than any wait of an export: for the leases of an Instance that was
/// killed, for one.
pub const EXPORT_TIMEOUT: Duration = Duration::from_secs(50);

/// An export of class `Room` of App `name`, up to its first object, which needs
/// some 20 MB for it to wait there for its reader, the App stopped.
pub fn held_export(daemon: &Daemon, name: &str) -> Ndjson {
    let path = format!("/apps/{name}/durable-objects/Room/export");
    let mut stream = Ndjson::post_local(&daemon.socket, &path, EXPORT_TIMEOUT);
    stream.until(EXPORT_TIMEOUT, |line| line["kind"] == "object");
    wait_for_app(daemon, name, "exporting", INSTANCE_TIMEOUT, |app| {
        (app["copying"]["phase"] == "exporting").then_some(())
    });
    stream
}

/// Reads an export to its end, after which the App has started.
pub fn finish_export(daemon: &Daemon, stream: &mut Ndjson) {
    let mut last = Value::Null;
    while let Some(value) = stream.next_value() {
        assert_ne!(value["control"], "error", "{value}\n{}", daemon.logs());
        last = value;
    }
    assert_eq!(last, json!({ "control": "done", "started": true }));
}

/// When shop's Worker saw `what`, in Unix milliseconds, once it has.
pub fn seen(bucket: &TestBucket, what: &str) -> Option<u64> {
    let seen: Value = serde_json::from_str(&bucket.get(&format!("{SEEN}/{what}"))?).unwrap();
    Some(seen["at"].as_u64().unwrap())
}

pub fn wait_seen(bucket: &TestBucket, what: &str, timeout: Duration) -> u64 {
    wait_until(&format!("shop to see {what}"), timeout, || {
        seen(bucket, what)
    })
}

/// The latest minute a cron trigger ran for, in Unix milliseconds.
pub fn last_cron(bucket: &TestBucket) -> Option<u64> {
    (bucket.keys(&format!("{SEEN}/cron")).iter())
        .map(|key| key.rsplit('/').next().unwrap().parse().unwrap())
        .max()
}

pub fn sleep_until(at: u64) {
    thread::sleep(Duration::from_millis(at.saturating_sub(now_ms())));
}

/// The App's record names layout 2 and no conversion, and what only the older
/// release read is gone, which organismd deletes once the App serves.
pub fn assert_converted(bucket: &TestBucket, name: &str) {
    let record = record(bucket, name);
    assert_eq!(record["layout"], json!({ "number": 2 }), "{record}");
    let alarms = format!("{name}/v1/alarms");
    wait_until("the older alarm index to go", INSTANCE_TIMEOUT, || {
        bucket.keys(&alarms).is_empty().then_some(())
    });
}

/// Everything in shop that nothing changes by itself.
pub fn everything(address: &str) -> Value {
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
pub fn largest_object(bucket: &TestBucket) -> (u64, u64) {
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
pub fn fill_log(bucket: &TestBucket, address: &str) {
    ask(address, "/fill?room=big&megabytes=12");
    wait_until("a snapshot of room big", INSTANCE_TIMEOUT, || {
        let (snapshot, log) = largest_object(bucket);
        (snapshot > 12 << 20 && log == 0).then_some(())
    });
    ask(address, "/fill?room=big&megabytes=9");
}

/// What is still to come to shop when organismd stops, in Unix milliseconds.
pub struct Coming {
    armed: u64,
    overdue: u64,
    pending: u64,
}

/// Fills shop, an [`every_kind`] at `address`, stops organismd, and waits
/// until one of its alarms is overdue. Returns [`everything`] in it.
pub fn leave_every_kind(bucket: &TestBucket, mut daemon: Daemon, address: &str) -> (Value, Coming) {
    ask(address, "/write?room=quiet&text=one");
    ask(address, "/write?room=quiet&text=two");
    fill_log(bucket, address);
    ask(
        address,
        "/sql?q=CREATE%20TABLE%20items%20(id%20INTEGER%20PRIMARY%20KEY,%20name%20TEXT)",
    );
    for name in ["'lamp'", "'chair'"] {
        ask(
            address,
            &format!("/sql?q=INSERT%20INTO%20items%20(name)%20VALUES%20({name})"),
        );
    }
    ask(address, "/kv-put?key=small&value=v");
    ask(address, "/kv-put?key=large&size=100000");
    ask(address, "/kv-put?key=lasting&value=v&ttl=3600");
    ask(address, "/r2-put?key=a/b.bin&size=300000");
    ask(address, "/flow?id=done");
    ask(address, "/flow?id=waiting&wait=1");
    ask(address, "/send?message=before");
    wait_seen(bucket, "queue/before", INSTANCE_TIMEOUT);
    wait_seen(bucket, "flow/done", INSTANCE_TIMEOUT);
    // A trigger runs once a minute.
    wait_until("a cron trigger", Duration::from_secs(75), || {
        last_cron(bucket)
    });
    let done = json!({ "status": "complete", "output": { "sum": 42, "got": null } });
    wait_until("the Workflow to be complete", INSTANCE_TIMEOUT, || {
        (ask(address, "/flow-status?id=done") == done).then_some(())
    });

    let before = everything(address);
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
    ask(address, &format!("/arm?room=fired&at={}", now_ms() + 500));
    wait_seen(bucket, "alarm/fired", INSTANCE_TIMEOUT);
    ask(
        address,
        &format!("/arm?room=cleared&at={}", now_ms() + 30_000),
    );
    ask(address, "/disarm?room=cleared");
    let armed = now_ms();
    let (overdue, pending) = (armed + 8_000, armed + 45_000);
    ask(address, "/kv-put?key=brief&value=v&ttl=60");
    ask(address, "/send?message=delayed&delay=40");
    ask(address, "/flow?id=asleep&sleep=40%20seconds");
    ask(address, "/write?room=pending&text=kept");
    ask(address, &format!("/arm?room=pending&at={pending}"));
    ask(address, "/write?room=overdue&text=kept");
    ask(address, &format!("/arm?room=overdue&at={overdue}"));
    assert_eq!(ask(address, "/kv-get?key=brief")["value"], "v");
    let status = daemon.stop();
    // A stop that keeps the Bucket lease refuses the next run; say why.
    let lease = lease_end(bucket);
    assert!(
        status.success() && lease == 0,
        "organismd stopped with {status:?}, its lease until {lease}:\n{}",
        daemon.logs()
    );
    let coming = [
        "alarm/overdue",
        "alarm/pending",
        "queue/delayed",
        "flow/asleep",
    ];
    for what in coming {
        assert_eq!(seen(bucket, what), None, "{what} before the stop");
    }
    let (_, log) = largest_object(bucket);
    assert!(log > 8 << 20, "{log} bytes of log");
    sleep_until(overdue + 1_000);
    let coming = Coming {
        armed,
        overdue,
        pending,
    };
    (before, coming)
}

/// Checks that shop, at `address` since after `started`, has what
/// [`leave_every_kind`] left, and works.
pub fn find_every_kind(
    bucket: &TestBucket,
    address: &str,
    started: u64,
    before: &Value,
    coming: &Coming,
) {
    let Coming { armed, pending, .. } = *coming;
    // No request until all of these came by themselves.
    assert!(wait_seen(bucket, "alarm/overdue", INSTANCE_TIMEOUT) >= started);
    for (what, due) in [
        ("alarm/pending", pending),
        ("queue/delayed", armed + 40_000),
        ("flow/asleep", armed + 40_000),
    ] {
        let at = wait_seen(bucket, what, Duration::from_secs(75));
        assert!(at >= due, "{what} came {} ms early", due - at);
    }
    wait_until("a cron trigger", Duration::from_secs(75), || {
        last_cron(bucket).filter(|minute| *minute >= started)
    });

    let after = everything(address);
    for (kind, stored) in before.as_object().unwrap() {
        assert_eq!(after[kind], *stored, "{kind}");
    }
    assert_eq!(ask(address, "/read?room=fired")["keys"]["fired"], 1);
    assert_eq!(seen(bucket, "alarm/cleared"), None);
    for room in ["overdue", "pending"] {
        let room = ask(address, &format!("/read?room={room}"));
        assert_eq!(room["keys"]["fired"], 1, "{room}");
        assert_eq!(room["notes"], json!([{ "id": 1, "body": "kept" }]));
    }
    assert_eq!(
        ask(address, "/flow-status?id=asleep"),
        json!({ "status": "complete", "output": { "sum": 42, "got": null } })
    );
    wait_until("the KV key to expire", Duration::from_secs(75), || {
        ask(address, "/kv-get?key=brief")["value"]
            .is_null()
            .then_some(())
    });

    ask(address, "/write?room=quiet&text=three");
    let notes = ask(address, "/read?room=quiet")["notes"].clone();
    assert_eq!(notes[2], json!({ "id": 3, "body": "three" }), "{notes}");
    ask(address, "/write?room=fresh&text=one");
    ask(address, &format!("/arm?room=fresh&at={}", now_ms() + 1_000));
    ask(address, "/fill?room=big&megabytes=1");
    let digests = ask(address, "/digest?room=big");
    let digests = digests.as_array().unwrap();
    assert_eq!(digests.len(), 22);
    assert_eq!(digests[..21], before["big"].as_array().unwrap()[..]);
    ask(
        address,
        "/sql?q=INSERT%20INTO%20items%20(name)%20VALUES%20('desk')",
    );
    assert_eq!(
        ask(address, "/sql?q=SELECT%20*%20FROM%20items%20WHERE%20id=3"),
        json!([{ "id": 3, "name": "desk" }])
    );
    // Reads reach every thread workerd may have, and each would cache the key.
    for _ in 0..20 {
        ask(address, "/kv-get?key=large");
    }
    ask(address, "/kv-put?key=large&size=50000");
    for _ in 0..20 {
        let value = ask(address, "/kv-get?key=large")["value"].clone();
        assert_eq!(value.as_str().unwrap().len(), 50_000);
    }
    ask(address, "/r2-put?key=new.bin&size=10");
    assert_eq!(ask(address, "/r2-get?key=new.bin")["size"], 10);
    ask(address, "/send?message=after");
    ask(address, "/flow?id=after");
    ask(address, "/flow-event?id=waiting&payload=hello");
    for what in ["alarm/fresh", "queue/after", "flow/after", "flow/waiting"] {
        wait_seen(bucket, what, INSTANCE_TIMEOUT);
    }
    let answered = json!({ "status": "complete", "output": { "sum": 42, "got": "hello" } });
    wait_until("the Workflow to get its event", INSTANCE_TIMEOUT, || {
        (ask(address, "/flow-status?id=waiting") == answered).then_some(())
    });
}

/// The Bucket lease of the runs that are cut.
pub const LEASE_TTL: Duration = Duration::from_secs(4);
/// The Bucket lease of the runs that finish the conversion. They must outlast a
/// store that stalls for a few seconds, which the short lease does not.
pub const FINISHING_LEASE_TTL: Duration = Duration::from_secs(12);
/// How long an Instance killed outright keeps the objects it opened.
const OWNERSHIP_LEASE: Duration = Duration::from_secs(24);
/// The paths of what is written of shop.
pub const SHOP_WRITES: [&str; 2] = ["/shop/v1/", "/_organism/apps/shop.json"];
/// Cuts tried at once, each on an App of its own.
pub const LANES: u16 = 4;

/// An App with three objects, two of them with an alarm to come, as release
/// `workerd` leaves it: every object of its bucket. One alarm is due
/// soon after, the other within half a minute, so the first cuts find it pending
/// and the later ones overdue.
pub fn small_app(
    harness: &Harness,
    workerd: Workerd,
    port_range: (u16, u16),
) -> Vec<(String, Vec<u8>)> {
    let bucket = harness.bucket();
    let config = DaemonConfig {
        workerd,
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
        &format!("/arm?room=late&at={}", now_ms() + 30_000),
    );
    ask(&address, &format!("/arm?room=soon&at={}", now_ms() + 6_000));
    daemon.stop();
    for room in ["soon", "late"] {
        assert_eq!(seen(&bucket, &format!("alarm/{room}")), None, "{room}");
    }
    every_object(&bucket)
}

/// Every object of the bucket but its lease.
pub fn every_object(bucket: &TestBucket) -> Vec<(String, Vec<u8>)> {
    (bucket.all_keys().into_iter())
        .filter(|key| key != "_organism/lease.json")
        .map(|key| {
            let body = bucket.get_bytes(&key).expect("the listed object");
            (key, body)
        })
        .collect()
}

/// Puts `app` in `bucket` and starts the pinned release on it, cut off from the
/// store at its `at`-th write to shop and killed there. Returns organismd
/// running when the conversion finished with fewer writes; else its lease has
/// run out.
pub fn cut_conversion(
    harness: &Harness,
    bucket: &TestBucket,
    app: &[(String, Vec<u8>)],
    config: DaemonConfig,
    at: usize,
    cut: Cut,
) -> Option<Daemon> {
    for (key, body) in app {
        bucket.put_bytes(key, body);
    }
    let proxy = harness.proxy();
    proxy.cut_writes(&SHOP_WRITES, at, cut);
    let config = DaemonConfig {
        workerd: Workerd::Pinned,
        endpoint: Some(proxy.endpoint.clone()),
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        ..config
    };
    let mut daemon = harness.daemon_with(bucket, config);
    let reached = wait_for_app(&daemon, "shop", "converted", CONVERSION_TIMEOUT, |app| {
        if proxy.cut() {
            return Some(true);
        }
        let finished =
            app["instances"][0]["ready"] == true && bucket.keys("shop/v1/alarms").is_empty();
        // The store may have done the write to cut before its answer is dropped.
        (finished && proxy.writes() < at).then_some(false)
    });
    if !reached {
        return Some(daemon);
    }
    daemon.kill();
    wait_lease_out();
    delete_cut_log_writes(bucket);
    None
}

/// The key of the Bucket lease.
pub const LEASE: &str = "_organism/lease.json";

/// When the Bucket lease runs out, in Unix milliseconds; 0 once it is released.
pub fn lease_end(bucket: &TestBucket) -> u64 {
    let lease: Value = serde_json::from_str(&bucket.get(LEASE).expect("the lease")).unwrap();
    lease["expiresAt"].as_u64().unwrap()
}

/// Waits until a killed holder's lease of [`LEASE_TTL`] is free: organismd
/// waits a sixth of its own TTL past its expiry.
pub fn wait_lease_out() {
    thread::sleep(LEASE_TTL + FINISHING_LEASE_TTL / 6 + Duration::from_millis(500));
}

/// Deletes what SeaweedFS keeps of the log writes that the death of shop's
/// Instance cut short: an empty object, maybe a moment later, so call it after
/// [`wait_lease_out`]. S3 stores nothing of such a PUT, and both workerd and
/// the way back fail on an empty log. Only Instances write these logs.
pub fn delete_cut_log_writes(bucket: &TestBucket) {
    for (key, size) in bucket.sizes("shop/v1") {
        if size == 0 && key.contains("/log/") {
            bucket.delete(&key);
        }
    }
}

/// Checks that shop has what [`small_app`] left, and works. `held` when an
/// Instance killed with organismd may have opened the objects: it holds them
/// until its lease runs out (ADR 0030).
pub fn find_small_app(bucket: &TestBucket, daemon: &Daemon, context: &str, held: bool) {
    let address = serving(daemon, "shop");
    // Before any request to the objects.
    for room in ["soon", "late"] {
        wait_until(
            &format!("alarm {room} to fire ({context})"),
            Duration::from_secs(75),
            || seen(bucket, &format!("alarm/{room}")),
        );
    }
    for room in ["quiet", "soon", "late"] {
        let path = format!("/read?room={room}");
        if held {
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
}

/// Runs the Apps `names`, each a [`counter`] asked twice, under release
/// `workerd`, and stops it.
pub fn counted(harness: &Harness, bucket: &TestBucket, workerd: Workerd, names: &[&str]) {
    let config = DaemonConfig {
        workerd,
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(bucket, config);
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
pub fn own_json(bucket: &TestBucket, name: &str) -> String {
    (bucket.keys(&format!("{name}/v1/do")).into_iter())
        .find(|key| key.ends_with("/own.json"))
        .expect("an object's own.json")
}
