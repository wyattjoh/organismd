//! organismd converts an App's stored data from layout 1 to layout 2 when it
//! restores the App under the workerd release that needs it. The previous release
//! writes the data here, and the pinned one reads it back.

mod harness;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::layouts::*;
use harness::{
    Cut, DaemonConfig, Harness, Workerd, child_pids, counter, free_blocks, http_get, now_ms,
    only_worker,
};
use serde_json::{Value, json};

fn every_kind_survives(config: impl Fn(Workerd) -> DaemonConfig) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config(Workerd::Previous));
    daemon.create_app("shop");
    daemon.commit_artifact("shop", every_kind());
    let address = serving(&daemon, "shop");
    let (before, coming) = leave_every_kind(&bucket, daemon, &address);
    let alarms = bucket.keys("shop/v1/alarms");
    assert!(alarms.len() >= 2, "{alarms:?}");

    let started = now_ms();
    let daemon = harness.daemon_with(&bucket, config(Workerd::Pinned));
    let address = serving(&daemon, "shop");
    find_every_kind(&bucket, &address, started, &before, &coming);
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
    let config = || DaemonConfig {
        port_range: Some(port_range),
        lease_ttl_seconds: Some(FINISHING_LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    };
    let finished = cut_conversion(harness, &bucket, app, config(), at, cut);
    let reached = finished.is_none();
    let recorded = reached && record(&bucket, "shop")["layout"] == json!({ "number": 2 });
    let mut daemon = finished.unwrap_or_else(|| harness.daemon_with(&bucket, config()));
    find_small_app(&bucket, &daemon, &format!("write {at}, {cut:?}"), recorded);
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
                let app = small_app(harness, Workerd::Previous, port_range);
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

#[test]
fn an_app_that_cannot_be_converted_holds_up_no_other_and_the_api_answers() {
    const CORRUPT: &str = "not a leader record";
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(
        &harness,
        &bucket,
        Workerd::Previous,
        &["bad", "blog", "shop"],
    );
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
            ..DaemonConfig::default()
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
    counted(&harness, &bucket, Workerd::Previous, &["shop", "blog"]);
    // An object's leader, and the alarm index's.
    let object = own_json(&bucket, "shop").replace("/own.json", "/leader.json");
    bucket.put(&object, LEADER);
    bucket.put("blog/v1/system/alarms/leader.json", LEADER);
    let before = ["shop", "blog"].map(|name| (name, stored(&bucket, name)));

    let proxy = harness.proxy();
    // Under the bucket's root, so not the Apps' metrics, which are organismd's.
    let [shop, blog] = ["shop", "blog"].map(|name| format!("/{}/{name}/", bucket.name));
    proxy.cut_writes(&[&shop, &blog, "/_organism/apps/"], 0, Cut::BeforeStore);
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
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
    let mut daemon = harness.daemon_with(&bucket, previous());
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
    // Under the bucket's root, so not the App's metrics, which are organismd's.
    let shop = format!("/{}/shop/", bucket.name);
    proxy.cut_writes(&[&shop, "/_organism/apps/"], 0, Cut::BeforeStore);
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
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
    assert!(
        proxy.writes() > 0,
        "the conversion's writes were not counted"
    );
}

#[test]
fn the_older_release_refuses_a_converted_app_and_changes_nothing() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    counted(&harness, &bucket, Workerd::Previous, &["shop"]);
    let mut daemon = harness.daemon(&bucket);
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "3".into()));
    assert_converted(&bucket, "shop");
    daemon.stop();

    let before = stored(&bucket, "shop");
    let mut daemon = harness.daemon_with(&bucket, previous());
    daemon.wait_restored();
    let reason = start_error(&daemon, "shop");
    assert!(reason.contains("does not know"), "{reason}");
    assert_no_instance(&daemon, "shop");
    assert_eq!(child_pids(daemon.pid()), Vec::<u32>::new());
    daemon.stop();
    assert_untouched(&before, &stored(&bucket, "shop"));

    let daemon = harness.daemon(&bucket);
    let address = serving(&daemon, "shop");
    assert_eq!(http_get(&address, "/?name=a"), (200, "4".into()));
}
