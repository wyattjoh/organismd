//! What an import of a class's Durable Objects that was cut short leaves: a
//! mark in its App's record, which decides whether the next organismd starts
//! the App or holds it.

mod harness;

use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::layouts::*;
use harness::{DaemonConfig, Harness, TestBucket, counter, http_get, only_worker};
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
