//! What a copy of a class's Durable Objects that was cut short leaves: the mark
//! in the App's record, which the next organismd clears before it starts the App.

mod harness;

use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::layouts::*;
use harness::{
    DaemonConfig, Harness, Proxy, TestBucket, Workerd, counter, http_get, now_ms, only_worker,
    wait_until,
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
        let why = response["error"].as_str().unwrap();
        assert!(why.contains("another exclusive operation"), "{path}: {why}");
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
