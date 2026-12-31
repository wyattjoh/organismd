//! organismd converts an App's stored data to the layout its workerd needs
//! when it restores the App (ADR 0033).

mod harness;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use harness::layouts::*;
use harness::{DaemonConfig, Harness, Proxy, TestBucket, Workerd, http_get, now_ms, wait_until};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);
const RECORD: &str = "_organism/apps/shop.json";

/// A Worker that counts in a Durable Object and in D1, and whose Durable
/// Object adds a row to D1 for each alarm it got.
fn worker() -> Value {
    json!({
        "module": {
            "name": "worker.js",
            "content": r#"
export class Room {
  constructor(state, env) { this.state = state; this.env = env; }
  async add(key) {
    const n = ((await this.state.storage.get(key)) ?? 0) + 1;
    await this.state.storage.put(key, n);
    return n;
  }
  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/arm") {
      await this.state.storage.setAlarm(Date.now() + Number(url.searchParams.get("ms")));
      return new Response("armed");
    }
    return new Response(String(await this.add("n")));
  }
  async alarm() {
    await this.env.DB.prepare("INSERT INTO fired VALUES (1)").run();
  }
}
export default {
  async fetch(request, env) {
    const { pathname } = new URL(request.url);
    const rows = async (table) =>
      new Response(String(await env.DB.prepare(`SELECT COUNT(*) AS n FROM ${table}`).first("n")));
    if (pathname === "/d1") {
      await env.DB.exec("CREATE TABLE IF NOT EXISTS items (n INTEGER)");
      await env.DB.exec("CREATE TABLE IF NOT EXISTS fired (n INTEGER)");
      await env.DB.prepare("INSERT INTO items VALUES (1)").run();
      return rows("items");
    }
    // Asks the Durable Object nothing: a request would open it, and with it
    // an alarm that no index names.
    if (pathname === "/fired") return rows("fired");
    return env.ROOM.get(env.ROOM.idFromName("a")).fetch(request);
  },
};
"#,
        },
        "config": {
            "compatibility_date": "2026-09-01",
            "durable_objects": { "bindings": [{ "name": "ROOM", "class_name": "Room" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Room"] }],
            "d1_databases": [{ "binding": "DB", "database_name": "main", "database_id": "main" }],
        },
    })
}

fn through(proxy: &Proxy) -> DaemonConfig {
    DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..next()
    }
}

/// [`through`] with a lease that a test can wait out.
fn brief(proxy: &Proxy) -> DaemonConfig {
    DaemonConfig {
        lease_ttl_seconds: Some(FINISHING_LEASE_TTL.as_secs()),
        ..through(proxy)
    }
}

/// Waits until another organismd with a [`brief`] lease may take the one that
/// the last did not release.
fn outlast_lease(bucket: &TestBucket) {
    let margin = FINISHING_LEASE_TTL / 6 + Duration::from_millis(500);
    sleep_until(lease_end(bucket) + margin.as_millis() as u64);
}

/// The converted App's objects as `own.json` names them, with their ETags.
fn retired(bucket: &TestBucket) -> BTreeMap<String, (Vec<u8>, String)> {
    let mut objects = bucket.versions("shop/v1/do");
    objects.retain(|key, _| key.ends_with("/own.json"));
    assert!(!objects.is_empty());
    for (key, (body, _)) in &objects {
        assert!(body.starts_with(b"{\"retired\""), "{key}");
        let leader = key.replace("own.json", "leader.json");
        assert!(bucket.get(&leader).is_some(), "{leader}");
    }
    objects
}

#[test]
fn an_app_is_converted_once_and_serves_what_it_stored() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", worker());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/count"), (200, "1".into()));
    assert_eq!(http_get(&address, "/d1"), (200, "1".into()));
    assert_eq!(http_get(&address, "/arm?ms=20000"), (200, "armed".into()));
    daemon.stop();
    assert!(record(&bucket, "shop").get("layout").is_none());
    assert!(!bucket.keys("shop/v1/alarms").is_empty());

    let mut daemon = harness.daemon_with(&bucket, next());
    let address = serving(&daemon, "shop");
    assert_eq!(record(&bucket, "shop")["layout"], json!({ "number": 2 }));
    assert!(app(&daemon, "shop")["startError"].is_null());
    assert_eq!(http_get(&address, "/d1"), (200, "2".into()));
    // By itself, from the new index: nothing has opened the object yet.
    wait_until("the alarm to fire", TIMEOUT, || {
        (http_get(&address, "/fired") == (200, "1".into())).then_some(())
    });
    assert_eq!(http_get(&address, "/count"), (200, "2".into()));
    wait_until("the old alarm index to go", TIMEOUT, || {
        bucket.keys("shop/v1/alarms").is_empty().then_some(())
    });
    wait_until("the deploy history to be checked", TIMEOUT, || {
        (!app(&daemon, "shop")["lastDeployGeneration"].is_null()).then_some(())
    });
    let logs = daemon.logs();
    assert_eq!(logs.matches("converted App shop").count(), 1, "{logs}");
    daemon.stop();
    assert_eq!(lease_end(&bucket), 0, "{}", daemon.logs());

    let (objects, stored) = (retired(&bucket), bucket.versions(RECORD_DIR));
    let mut daemon = harness.daemon_with(&bucket, next());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/count"), (200, "3".into()));
    assert_eq!(http_get(&address, "/fired"), (200, "1".into()));
    daemon.stop();
    let logs = daemon.logs();
    assert!(!logs.contains("convert"), "{logs}");
    assert_eq!(retired(&bucket), objects);
    assert_eq!(bucket.versions(RECORD_DIR), stored);
}

const RECORD_DIR: &str = "_organism/apps";

#[test]
fn a_deleted_apps_record_has_no_layout_and_the_next_app_of_its_name_gets_one() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, next());
    daemon.create_app("shop");
    assert_eq!(record(&bucket, "shop")["layout"], json!({ "number": 2 }));
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}");
    let deleted = record(&bucket, "shop");
    assert_eq!(deleted["deleted"], true, "{deleted}");
    assert!(deleted.get("layout").is_none(), "{deleted}");
    daemon.create_app("shop");
    assert_eq!(record(&bucket, "shop")["layout"], json!({ "number": 2 }));
}

#[test]
fn a_stop_during_a_conversion_is_prompt_and_the_next_start_finishes_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(&harness, &bucket, Workerd::Pinned, &["shop", "blog"]);
    let mut own = bucket.keys("shop/v1/do").into_iter();
    let own = (own.find(|key| key.ends_with("/own.json"))).expect("an own.json");

    let proxy = harness.proxy();
    proxy.hold_matching(&own.replace("own.json", "leader.json"));
    let mut daemon = harness.daemon_with(&bucket, brief(&proxy));
    // Neither the API nor another App waits for shop.
    assert_eq!(
        http_get(&serving(&daemon, "blog"), "/?name=a"),
        (200, "3".into())
    );
    wait_until("the conversion's first write", TIMEOUT, || {
        proxy.holding().then_some(())
    });
    assert_eq!(
        record(&bucket, "shop")["layout"],
        json!({ "number": 1, "convertingTo": 2 })
    );
    let view = app(&daemon, "shop");
    let reason = view["startError"].as_str().expect("a startError");
    assert!(reason.contains(CONVERTING), "{reason}");
    assert!(view["instances"].as_array().unwrap().is_empty(), "{view}");
    for (method, path, body) in [
        ("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 }))),
        ("DELETE", "/apps/shop", None),
    ] {
        let (status, response) = daemon.request(method, path, body);
        assert_eq!(status, 409, "{method}: {response}");
        assert_eq!(response["error"], reason, "{method}");
    }
    let stopping = Instant::now();
    daemon.stop();
    let took = stopping.elapsed();
    assert!(
        took < Duration::from_secs(20),
        "{took:?}\n{}",
        daemon.logs()
    );
    // The write may still land, so nothing may take over the App yet.
    let logs = daemon.logs();
    assert!(logs.contains("Bucket lease is not released"), "{logs}");
    assert!(lease_end(&bucket) > now_ms(), "{logs}");
    let run = harness.way_back(&bucket, &brief(&proxy), &["--app", "shop"]);
    let (code, output) = run.wait(TIMEOUT);
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("leased by another organismd"), "{output}");
    outlast_lease(&bucket);

    let config = DaemonConfig {
        endpoint: None,
        ..brief(&proxy)
    };
    let mut daemon = harness.daemon_with(&bucket, config);
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    // The stopped organismd's write arrives after all.
    proxy.forward_held();
    wait_until("the late write's answer", TIMEOUT, || {
        (proxy.forwarded_answers() > 0).then_some(())
    });
    assert_eq!(http_get(&address, "/?name=a"), (200, "4".into()));
    daemon.stop();
    let daemon = harness.daemon_with(&bucket, next());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "5".into()));
}

#[test]
fn a_stop_with_an_old_alarm_entry_still_being_deleted_lets_the_lease_run_out() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.commit_artifact("shop", worker());
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/arm?ms=600000"), (200, "armed".into()));
    daemon.stop();
    assert!(!bucket.keys("shop/v1/alarms").is_empty());

    let proxy = harness.proxy();
    proxy.hold_matching(&format!("POST /{}?delete", bucket.name));
    let mut daemon = harness.daemon_with(&bucket, brief(&proxy));
    serving(&daemon, "shop");
    wait_until("the delete", TIMEOUT, || proxy.holding().then_some(()));
    assert_eq!(record(&bucket, "shop")["layout"], json!({ "number": 2 }));
    daemon.stop();
    let logs = daemon.logs();
    assert!(logs.contains("Bucket lease is not released"), "{logs}");
    assert!(lease_end(&bucket) > now_ms(), "{logs}");
    assert!(!bucket.keys("shop/v1/alarms").is_empty());
    // It lands after all.
    proxy.forward_held();
    wait_until("the late delete", TIMEOUT, || {
        bucket.keys("shop/v1/alarms").is_empty().then_some(())
    });
}

#[test]
fn an_app_refused_before_any_write_does_not_keep_the_lease() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(&harness, &bucket, Workerd::Pinned, &["shop"]);
    bucket.put(&own_json(&bucket, "shop"), "not a leader record");
    let mut daemon = harness.daemon_with(&bucket, next());
    let reason = refused(&daemon, "shop");
    assert!(reason.contains("own.json"), "{reason}");
    daemon.stop();
    let logs = daemon.logs();
    assert_eq!(lease_end(&bucket), 0, "{logs}");
    assert!(!logs.contains("lease is not released"), "{logs}");
}

#[test]
fn a_record_write_without_an_answer_is_settled_before_the_conversion_goes_on() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(&harness, &bucket, Workerd::Pinned, &["shop"]);
    let before = bucket.versions("shop");

    let proxy = harness.proxy();
    // The marker lands, but organismd never hears of it.
    proxy.hold_first_response_matching("\"convertingTo\"");
    let daemon = harness.daemon_with(&bucket, through(&proxy));
    wait_until("the marker's answer", TIMEOUT, || {
        proxy.holding_response().then_some(())
    });
    assert_eq!(record(&bucket, "shop")["layout"]["convertingTo"], 2);
    // Nor can organismd undo it, so nothing may change in the Prefix.
    proxy.refuse_matching(Some(RECORD));
    proxy.drop_held_response();
    let reason = wait_until("the failed attempt's reason", TIMEOUT, || {
        let reason = app(&daemon, "shop")["startError"].as_str()?.to_owned();
        (!reason.contains(CONVERTING)).then_some(reason)
    });
    assert!(reason.contains("tries again"), "{reason}");
    let reason = wait_until("an attempt to undo it first", TIMEOUT, || {
        let reason = app(&daemon, "shop")["startError"].as_str()?.to_owned();
        reason.contains("not yet restored").then_some(reason)
    });
    assert!(reason.contains("shop"), "{reason}");
    assert_eq!(bucket.versions("shop"), before);

    // Then the write that ends the conversion lands unheard.
    proxy.hold_first_response_matching("\"number\": 2");
    proxy.refuse_matching(None);
    wait_until("the finished record's answer", TIMEOUT, || {
        proxy.holding_response().then_some(())
    });
    let view = app(&daemon, "shop");
    assert!(view["instances"].as_array().unwrap().is_empty(), "{view}");
    proxy.drop_held_response();
    let address = serving(&daemon, "shop");
    assert_eq!(record(&bucket, "shop")["layout"], json!({ "number": 2 }));
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
}

/// A delete cut short before the newer workerd needs no conversion: it is
/// finished, by itself or by another DELETE.
#[test]
fn an_unfinished_delete_in_a_known_layout_is_finished_without_a_conversion() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let layouts = [
        ("shop", None),
        ("blog", Some(json!({ "number": 1, "convertingTo": 2 }))),
        ("news", Some(json!({ "number": 2, "convertingTo": 1 }))),
    ];
    counted(
        &harness,
        &bucket,
        Workerd::Pinned,
        &["shop", "blog", "news"],
    );
    let stored = |name: &str| -> Value {
        let key = format!("{RECORD_DIR}/{name}.json");
        serde_json::from_str(&bucket.get(&key).expect("the App's record")).unwrap()
    };
    for (name, layout) in layouts.clone() {
        let mut record = stored(name);
        record["deleting"] = true.into();
        if let Some(layout) = layout {
            record["layout"] = layout;
        }
        bucket.put(&format!("{RECORD_DIR}/{name}.json"), &record.to_string());
        assert!(!bucket.keys(name).is_empty());
    }

    let proxy = harness.proxy();
    // Keeps shop's Prefix from being listed, so its cleanup fails.
    proxy.refuse_matching(Some("prefix=shop"));
    let daemon = harness.daemon_with(&bucket, through(&proxy));
    for name in ["blog", "news"] {
        wait_until(&format!("App {name} to be gone"), TIMEOUT, || {
            (daemon.request("GET", &format!("/apps/{name}"), None).0 == 404).then_some(())
        });
    }
    wait_until("a pause between two of shop's cleanups", TIMEOUT, || {
        let app = app(&daemon, "shop");
        assert!(app["startError"].is_null(), "{app}");
        (app["cleanupRetryRemainingMs"].as_u64()? > 2_000).then_some(())
    });
    proxy.refuse_matching(None);
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    for (name, _) in layouts {
        assert_eq!(bucket.keys(name), Vec::<String>::new());
        assert_eq!(stored(name)["deleted"], true);
    }
    let logs = daemon.logs();
    assert!(!logs.contains("convert"), "{logs}");

    daemon.create_app("shop");
    assert_eq!(record(&bucket, "shop")["layout"], json!({ "number": 2 }));
}
