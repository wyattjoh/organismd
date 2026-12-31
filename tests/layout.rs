//! An App whose stored data is in a layout this organismd doesn't know is
//! tracked but never started or written to (ADR 0032).

mod harness;

use std::collections::BTreeMap;
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::{
    Daemon, DaemonConfig, Harness, TestBucket, Workerd, counter, greeter, http_get, only_worker,
    wait_until,
};
use serde_json::{Value, json};

const INSTANCE_TIMEOUT: Duration = Duration::from_secs(30);
const RECORD: &str = "_organism/apps/shop.json";

fn identity() -> String {
    age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_owned()
}

fn config(identity: &str) -> DaemonConfig {
    DaemonConfig {
        storage_credentials: Some(json!({ "mode": "prefix", "backend": "seaweedfs" })),
        secrets_identity: Some(identity.to_owned()),
        ..DaemonConfig::default()
    }
}

fn record(bucket: &TestBucket) -> Value {
    serde_json::from_str(&bucket.get(RECORD).expect("shop's record")).unwrap()
}

/// Edits shop's record in the bucket while organismd is stopped.
fn edit_record(bucket: &TestBucket, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) {
    let mut record = record(bucket);
    edit(record.as_object_mut().unwrap());
    bucket.put(RECORD, &serde_json::to_string_pretty(&record).unwrap());
}

/// Everything organismd holds in the bucket for shop.
fn stored(bucket: &TestBucket) -> BTreeMap<String, (Vec<u8>, String)> {
    let mut stored = bucket.versions("shop");
    stored.extend(bucket.versions("_organism/secrets/shop"));
    stored.extend(
        bucket
            .versions("_organism/apps")
            .into_iter()
            .filter(|(key, _)| key == RECORD),
    );
    stored
}

fn app(daemon: &Daemon, name: &str) -> Value {
    let (status, app) = daemon.request("GET", &format!("/apps/{name}"), None);
    assert_eq!(status, 200, "{app}\n{}", daemon.logs());
    app
}

/// Waits until the App serves, and returns the address it serves on.
fn serving(daemon: &Daemon, name: &str) -> String {
    wait_until(&format!("App {name} to be ready"), INSTANCE_TIMEOUT, || {
        let app = app(daemon, name);
        (app["instances"][0]["ready"] == true)
            .then(|| format!("127.0.0.1:{}", app["port"].as_u64().unwrap()))
    })
}

fn assert_refused(daemon: &Daemon, reason: &str, version: &str) {
    for (method, path, body) in [
        (
            "POST",
            "/apps/shop/commit",
            Some(only_worker("shop", version)),
        ),
        ("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 }))),
        (
            "PATCH",
            "/apps/shop",
            Some(json!({ "owner": "other", "adopt": true })),
        ),
        ("POST", "/apps/shop/storage-credentials/rotate", None),
        ("GET", "/apps/shop/d1/main/migrations", None),
        ("DELETE", "/apps/shop", None),
    ] {
        let (status, response) = daemon.request(method, path, body);
        assert_eq!(
            status,
            409,
            "{method} {path}: {response}\n{}",
            daemon.logs()
        );
        assert_eq!(response["error"], reason, "{method} {path}");
    }
}

#[test]
fn an_app_in_an_unknown_layout_is_refused_and_left_untouched() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = identity();

    let mut daemon = harness.daemon_with(&bucket, config(&identity));
    daemon.create_app("shop");
    daemon.create_app("blog");
    let artifact = daemon.stage(counter());
    daemon.commit("shop", &artifact);
    daemon.commit_artifact("blog", greeter("ok"));
    assert_eq!(
        http_get(&serving(&daemon, "shop"), "/?name=a"),
        (200, "1".into())
    );
    assert!(
        record(&bucket).get("layout").is_none(),
        "{}",
        record(&bucket)
    );
    daemon.stop();

    for (layout, expected) in [
        (json!({ "number": 2 }), "does not know"),
        (
            json!({ "number": 1, "convertingTo": 1 }),
            "has not been converted",
        ),
    ] {
        edit_record(&bucket, |record| {
            record.insert("layout".into(), layout);
        });
        // A secret set no record names, which the sweep would delete.
        let set = format!(
            "_organism/secrets/shop/{}/sets/{}.age",
            record(&bucket)["created"],
            "0".repeat(32)
        );
        bucket.put(&set, "unreferenced");
        let before = stored(&bucket);
        assert!(
            before.keys().any(|key| key.starts_with("shop/"))
                && before
                    .keys()
                    .any(|key| key.starts_with("_organism/secrets/shop/")),
            "{:?}",
            before.keys()
        );
        let mut daemon = harness.daemon_with(&bucket, config(&identity));
        assert_eq!(http_get(&serving(&daemon, "blog"), "/"), (200, "ok".into()));
        let view = app(&daemon, "shop");
        let reason = view["startError"]
            .as_str()
            .expect("a startError")
            .to_owned();
        assert!(reason.contains(expected), "{reason}");
        assert!(view["instances"].as_array().unwrap().is_empty(), "{view}");
        let (_, status) = daemon.request("GET", "/status", None);
        let listed = status["apps"].as_array().unwrap();
        assert!(
            listed
                .iter()
                .any(|app| app["name"] == "shop" && app["startError"] == reason.as_str()),
            "{status}"
        );
        let output = daemon.organismctl(&["status"]);
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(printed.contains(&reason), "{printed}");
        assert_refused(&daemon, &reason, &artifact);
        let (status, response) = daemon.request("POST", "/apps", Some(json!({ "name": "shop" })));
        assert_eq!(status, 409, "{response}");
        daemon.stop();
        assert_eq!(stored(&bucket), before, "{}", daemon.logs());
    }

    edit_record(&bucket, |record| {
        record.remove("layout");
    });
    let daemon = harness.daemon_with(&bucket, config(&identity));
    assert_eq!(
        http_get(&serving(&daemon, "shop"), "/?name=a"),
        (200, "2".into())
    );
    let (status, response) = daemon.request("PATCH", "/apps/shop", Some(json!({ "owner": null })));
    assert!(status < 300, "{response}\n{}", daemon.logs());
    assert!(
        record(&bucket).get("layout").is_none(),
        "{}",
        record(&bucket)
    );
}

#[test]
fn a_tombstone_in_an_unknown_layout_deletes_nothing() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = identity();

    let mut daemon = harness.daemon_with(&bucket, config(&identity));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("ok"));
    serving(&daemon, "shop");
    daemon.stop();
    bucket.put("shop/operator-data.txt", "App data");
    edit_record(&bucket, |record| {
        record.insert("layout".into(), json!({ "number": 2 }));
        record.insert("deleting".into(), true.into());
    });
    let before = stored(&bucket);

    let mut daemon = harness.daemon_with(&bucket, config(&identity));
    let view = app(&daemon, "shop");
    let reason = view["startError"]
        .as_str()
        .expect("a startError")
        .to_owned();
    assert_eq!(view["deleting"], true, "{view}");
    assert_eq!(view["cleanupError"], reason.as_str(), "{view}");
    assert!(view["nextCleanupRetry"].is_null(), "{view}");
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 409, "{response}");
    assert_eq!(response["error"], reason.as_str());
    daemon.stop();
    assert_eq!(stored(&bucket), before, "{}", daemon.logs());

    // A finished delete's record keeps no new App of the name out.
    edit_record(&bucket, |record| {
        record.remove("deleting");
        record.insert("deleted".into(), true.into());
    });
    let daemon = harness.daemon_with(&bucket, config(&identity));
    daemon.create_app("shop");
    assert!(
        record(&bucket).get("layout").is_none(),
        "{}",
        record(&bucket)
    );
    assert!(app(&daemon, "shop")["startError"].is_null());
}

#[test]
fn a_newer_workerd_serves_a_fresh_app_and_refuses_one_on_its_way_back() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let identity = identity();

    let mut daemon = harness.daemon_with(&bucket, config(&identity));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", counter());
    assert_eq!(
        http_get(&serving(&daemon, "shop"), "/?name=a"),
        (200, "1".into())
    );
    daemon.stop();
    edit_record(&bucket, |record| {
        record.insert("layout".into(), json!({ "number": 2, "convertingTo": 1 }));
    });
    let before = stored(&bucket);

    let next = DaemonConfig {
        workerd: Workerd::Next,
        ..config(&identity)
    };
    let mut daemon = harness.daemon_with(&bucket, next);
    daemon.create_app("blog");
    daemon.commit_artifact("blog", counter());
    let address = serving(&daemon, "blog");
    for count in ["1", "2"] {
        assert_eq!(http_get(&address, "/?name=a"), (200, count.into()));
    }
    let blog: Value =
        serde_json::from_str(&bucket.get("_organism/apps/blog.json").unwrap()).unwrap();
    assert_eq!(blog["layout"]["number"], 2, "{blog}");

    let view = app(&daemon, "shop");
    let reason = view["startError"].as_str().expect("a startError");
    assert!(reason.contains("was cut short"), "{reason}");
    assert!(view["instances"].as_array().unwrap().is_empty(), "{view}");
    daemon.stop();
    assert_eq!(stored(&bucket), before, "{}", daemon.logs());
}
