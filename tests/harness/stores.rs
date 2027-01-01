//! An App whose Durable Objects take any SQL and key, for the tests that export
//! and import them.

use serde_json::{Value, json};

use super::layouts::*;
use super::{Daemon, Ndjson, TestBucket, child_pids, process_args};

/// A Worker whose every run leaves an object `ran/<what>/<when>` in shop's bucket
/// `files`, with two classes that take any SQL and one without any.
pub const STORES: &str = r#"
import { DurableObject } from "cloudflare:workers";

const ran = (env, what) => env.FILES.put(`ran/${what}/${Date.now()}-${crypto.randomUUID()}`, "");

class Store extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    ctx.waitUntil(ran(env, "constructor"));
  }
  sql(q) { return this.ctx.storage.sql.exec(q).toArray(); }
  async put(key, value) { await this.ctx.storage.put(key, value); }
  async get(key) { return (await this.ctx.storage.get(key)) ?? null; }
  async arm(at) { await this.ctx.storage.setAlarm(at); }
  async armed() { return await this.ctx.storage.getAlarm(); }
  nook(name) { return this.ctx.facets.get(name, () => ({ class: this.ctx.exports.Nook })); }
  async keep(name, value) { await this.nook(name).put("k", value); }
  async kept(name) { return await this.nook(name).get("k"); }
  async shed(name) { this.ctx.facets.delete(name); await this.ctx.storage.sync(); }
  async drop() { await this.ctx.storage.deleteAll(); await this.ctx.storage.deleteAlarm(); }
  async alarm(info) {
    await ran(this.env, "alarm");
    await this.env.FILES.put(`fired/${this.ctx.id.name ?? this.ctx.id}/${Date.now()}`, String(info.scheduledTime));
  }
}
export class Room extends Store {}
export class Hall extends Store {}
/** The class of facets alone. */
export class Nook extends DurableObject {
  async put(key, value) { await this.ctx.storage.put(key, value); }
  async get(key) { return (await this.ctx.storage.get(key)) ?? null; }
}
export class Plain {
  constructor(ctx, env) { this.ctx = ctx; }
  async fetch(request) {
    const q = new URL(request.url).searchParams;
    if (q.has("value")) await this.ctx.storage.put(q.get("key"), { text: q.get("value"), at: new Date(5) });
    return Response.json((await this.ctx.storage.get(q.get("key"))) ?? null);
  }
}

const calls = {
  id: (store) => store.id.toString(),
  sql: (store, q) => store.sql(q.q),
  put: (store, q) => store.put(q.key, q.value),
  get: (store, q) => store.get(q.key),
  arm: (store, q) => store.arm(Number(q.at)),
  armed: (store) => store.armed(),
  keep: (store, q) => store.keep(q.facet, q.value),
  kept: (store, q) => store.kept(q.facet),
  shed: (store, q) => store.shed(q.facet),
  drop: (store) => store.drop(),
};

export default {
  async fetch(request, env) {
    await ran(env, "fetch");
    const url = new URL(request.url);
    const q = Object.fromEntries(url.searchParams);
    if (url.pathname === "/plain") return env.PLAIN.getByName(q.name).fetch(request);
    const stores = url.pathname.startsWith("/hall/") ? env.HALL : env.ROOM;
    if (url.pathname === "/fresh") return Response.json(stores.newUniqueId().toString());
    const store = q.id ? stores.get(stores.idFromString(q.id)) : stores.getByName(q.name);
    try {
      const call = calls[url.pathname.split("/").at(-1)];
      return Response.json((await call(store, q)) ?? null);
    } catch (error) {
      return new Response(String(error?.stack ?? error), { status: 500 });
    }
  },
};
"#;

pub fn stores() -> Value {
    json!({
        "module": { "name": "worker.js", "content": STORES },
        "config": {
            "compatibility_date": "2026-09-01",
            "durable_objects": { "bindings": [
                { "name": "ROOM", "class_name": "Room" },
                { "name": "HALL", "class_name": "Hall" },
                { "name": "PLAIN", "class_name": "Plain" },
            ] },
            "migrations": [{
                "tag": "v1", "new_sqlite_classes": ["Room", "Hall"], "new_classes": ["Plain"],
            }],
            "r2_buckets": [{ "binding": "FILES", "bucket_name": "files" }],
        },
    })
}

/// Shop with [`STORES`], and its address.
pub fn store_app(daemon: &Daemon) -> String {
    daemon.create_app("shop");
    daemon.commit_artifact("shop", stores());
    serving(daemon, "shop")
}

pub fn encode(text: &str) -> String {
    percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC).to_string()
}

pub fn sql(address: &str, name: &str, sql: &str) -> Value {
    ask(address, &format!("/sql?name={name}&q={}", encode(sql)))
}

/// Gives room `name` so much that an export of it waits for its reader.
pub fn fill(address: &str, name: &str) {
    grow(address, name, 48);
}

/// Gives room `name` a table `big` of `mib` rows of 1 MiB, in steps of 8.
pub fn grow(address: &str, name: &str, mib: usize) {
    sql(address, name, "CREATE TABLE big (body)");
    for _ in 0..mib / 8 {
        sql(
            address,
            name,
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 8) INSERT INTO big SELECT randomblob(1 << 20) FROM n",
        );
    }
}

pub const EXPORT: &str = "/apps/shop/durable-objects/Room/export";

pub fn open(daemon: &Daemon, path: &str) -> Ndjson {
    Ndjson::post_local(&daemon.socket, path, EXPORT_TIMEOUT)
}

pub fn is_control(line: &[u8]) -> bool {
    line.starts_with(b"{\"control\":")
}

/// What is left of an export: the lines of its file, and its control lines.
pub fn rest(stream: &mut Ndjson) -> (Vec<Vec<u8>>, Vec<Value>) {
    let (mut file, mut control) = (Vec::new(), Vec::new());
    while let Some(line) = stream.next_line() {
        match is_control(&line) {
            true => control.push(serde_json::from_slice(&line).unwrap()),
            false => file.push(line),
        }
    }
    (file, control)
}

/// The values of a whole export at `path`, after which the App has started.
pub fn export(daemon: &Daemon, path: &str) -> Vec<Value> {
    let (file, control) = rest(&mut open(daemon, path));
    let done = control.last().unwrap();
    assert_eq!(
        *done,
        json!({ "control": "done", "started": true }),
        "{control:?}\n{}",
        daemon.logs()
    );
    checked(&file)
}

/// The values of a file whose digest and counts are right.
pub fn checked(file: &[Vec<u8>]) -> Vec<Value> {
    let values: Vec<Value> = (file.iter())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    let end = values.last().unwrap();
    assert_eq!(end["kind"], "end", "{end}");
    let sum = |field: &str| -> u64 {
        let ends = values.iter().filter(|value| value["kind"] == "objectEnd");
        ends.map(|value| value[field].as_u64().unwrap()).sum()
    };
    let objects = (values.iter())
        .filter(|value| value["kind"] == "object")
        .count();
    assert_eq!(values[0]["kind"], "header");
    assert_eq!(values[0]["objects"], objects);
    assert_eq!(end["objects"], objects);
    assert_eq!(end["rows"], sum("rows"));
    assert_eq!(end["keys"], sum("keys"));
    let mut digest = <sha2::Sha256 as sha2::Digest>::new();
    for line in &file[..file.len() - 1] {
        sha2::Digest::update(&mut digest, line);
    }
    let digest: String = (sha2::Digest::finalize(digest).iter())
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(end["sha256"], digest);
    values
}

/// The lines of the object that has a table `name`.
pub fn object_with<'a>(values: &'a [Value], name: &str) -> Vec<&'a Value> {
    let start = values.iter().position(|value| {
        let schema = value["schema"].as_array();
        schema.is_some_and(|schema| schema.iter().any(|entry| entry["name"] == name))
    });
    let object = &values[start.unwrap_or_else(|| panic!("no object has a table {name}"))..];
    let end = object.iter().position(|value| value["kind"] == "objectEnd");
    object[..=end.unwrap()].iter().collect()
}

/// The pid of shop's Instance or of the copier in its place.
pub fn workerd_pid(daemon: &Daemon) -> Option<u32> {
    child_pids(daemon.pid()).into_iter().find(|pid| {
        process_args(*pid).is_some_and(|args| {
            args[0].ends_with("workerd") && args.iter().any(|arg| arg == "serve")
        })
    })
}

/// When shop's code ran, in Unix milliseconds.
pub fn runs(bucket: &TestBucket) -> Vec<(String, u64)> {
    (bucket.keys("shop/buckets/files/ran").into_iter())
        .map(|key| {
            let at = key.rsplit('/').next().unwrap().split('-').next().unwrap();
            let at = at.parse().unwrap_or_else(|_| panic!("{key}"));
            (key, at)
        })
        .collect()
}

/// When the alarm of the object `name` ran, and for what time.
pub fn fired(bucket: &TestBucket, name: &str) -> Vec<(u64, u64)> {
    (bucket
        .keys(&format!("shop/buckets/files/fired/{name}/"))
        .iter())
    .map(|key| {
        let at = key.rsplit('/').next().unwrap().parse().unwrap();
        (at, bucket.get(key).unwrap().parse().unwrap())
    })
    .collect()
}
