//! The Registry in the bucket brings the Organism back after a restart, and
//! the Bucket lease keeps a second organismd off the same bucket.

mod harness;

use std::fs;
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use age::secrecy::ExposeSecret as _;
use harness::layouts::{LEASE, lease_end};
use harness::{
    Daemon, DaemonConfig, Harness, TestBucket, greeter, only_worker, process_alive, wait_until,
};
use serde_json::{Value, json};

const INSTANCE_TIMEOUT: Duration = Duration::from_secs(30);
const LEASE_TTL: Duration = Duration::from_secs(6);
/// organismd's clock-skew margin, a sixth of the TTL, which a daemon taking
/// over waits past the expiry it reads.
const SKEW_MARGIN: Duration = Duration::from_secs(1);

fn short_lease() -> DaemonConfig {
    DaemonConfig {
        lease_ttl_seconds: Some(LEASE_TTL.as_secs()),
        ..DaemonConfig::default()
    }
}

/// Waits until the App's only Instance is running, returning its pid.
fn running_instance(daemon: &harness::Daemon, name: &str) -> u32 {
    wait_until(
        &format!("App {name}'s Instance to run"),
        INSTANCE_TIMEOUT,
        || {
            let (status, app) = daemon.request("GET", &format!("/apps/{name}"), None);
            assert_eq!(status, 200, "get {name}: {app}\n{}", daemon.logs());
            let instance = &app["instances"][0];
            (instance["running"] == true).then(|| instance["pid"].as_u64().unwrap() as u32)
        },
    )
}

/// Creates the App and commits a Worker, since an App has an Instance only
/// after its first Commit.
fn deployed(daemon: &Daemon, name: &str) {
    daemon.create_app(name);
    daemon.commit_artifact(name, greeter("ok"));
}

#[test]
fn a_restarted_daemon_restores_every_app_from_the_registry() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    deployed(&first, "shop");
    deployed(&first, "blog");
    let mut records = bucket.keys("_organism/apps");
    records.sort();
    assert_eq!(
        records,
        ["_organism/apps/blog.json", "_organism/apps/shop.json"]
    );
    first.stop();

    // A clean stop hands the lease back, so a new daemon, here with a data
    // directory of its own as on a fresh host, starts at once.
    let second = harness.daemon(&bucket);
    let (status, body) = second.request("GET", "/status", None);
    assert_eq!(status, 200);
    let names: Vec<_> = body["apps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|app| app["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["blog", "shop"], "{}", second.logs());
    assert!(process_alive(running_instance(&second, "shop")));
    assert!(process_alive(running_instance(&second, "blog")));

    // Deleting an App marks its record deleted, so it stays gone; the
    // record itself stays, so the name's object never becomes absent again.
    let (status, _) = second.request("DELETE", "/apps/blog", None);
    assert_eq!(status, 204, "{}", second.logs());
    assert_deleted(&bucket, "blog");
}

/// Fills an App Prefix through S3 without a client process per key.
fn fill_prefix(bucket: &TestBucket, app: &str, count: usize) {
    let directory = tempfile::tempdir().unwrap();
    for index in 0..count {
        fs::write(directory.path().join(format!("object-{index:04}")), b"data").unwrap();
    }
    bucket.mirror(directory.path(), app);
}

/// The App's Registry record is kept, marked deleted.
fn assert_deleted(bucket: &TestBucket, app: &str) {
    let record = bucket
        .get(&format!("_organism/apps/{app}.json"))
        .expect("the record is kept");
    let record: Value = serde_json::from_str(&record).unwrap();
    assert_eq!(record["deleted"], true, "{record}");
    assert_eq!(record.get("deleting"), None, "{record}");
}

#[test]
fn an_apps_owner_is_reported_and_restored() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    let body = first.create_app_with(json!({ "name": "shop", "owner": "stack/dev/Shop/1" }));
    assert_eq!(body["owner"], "stack/dev/Shop/1");
    first.create_app("blog");
    let (status, body) = first.request(
        "POST",
        "/apps",
        Some(json!({ "name": "wiki", "owner": "" })),
    );
    assert_eq!(status, 400, "{body}");
    first.stop();

    let second = harness.daemon(&bucket);
    assert_eq!(
        second.request("GET", "/apps/shop", None).1["owner"],
        "stack/dev/Shop/1"
    );
    // An App created without one reports none.
    assert!(
        second
            .request("GET", "/apps/blog", None)
            .1
            .get("owner")
            .is_none()
    );
}

#[test]
fn a_second_daemon_on_the_same_bucket_is_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let first = harness.daemon(&bucket);
    deployed(&first, "shop");

    let output = harness.daemon_refusal(&bucket, DaemonConfig::default());

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "bucket {} is leased by another organismd",
            bucket.name
        )),
        "{stderr}"
    );
    // The refused daemon touched nothing the first one runs.
    let (status, _) = first.request("GET", "/apps/shop", None);
    assert_eq!(status, 200);
    assert!(process_alive(running_instance(&first, "shop")));
}

#[test]
fn a_crashed_daemons_lease_expires_and_another_daemon_takes_over() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut crashed = harness.daemon_with(&bucket, short_lease());
    deployed(&crashed, "shop");
    let old_pid = running_instance(&crashed, "shop");
    crashed.kill();
    // Its Instances die with it where the kernel has a parent-death signal; macOS
    // has none, so there the test ends the Instance as that signal would.
    #[cfg(not(target_os = "linux"))]
    harness::signal(old_pid, libc::SIGKILL);
    wait_until(
        "the crashed daemon's Instance to exit",
        INSTANCE_TIMEOUT,
        || (!process_alive(old_pid)).then_some(()),
    );

    // Until the crashed daemon's lease runs out, no one may take over.
    let output = harness.daemon_refusal(&bucket, short_lease());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("is leased by another organismd"),
        "{stderr}"
    );

    thread::sleep(LEASE_TTL + SKEW_MARGIN);
    let successor = harness.daemon_with(&bucket, short_lease());
    let pid = running_instance(&successor, "shop");
    assert_ne!(pid, old_pid);
    assert!(process_alive(pid));
}

#[test]
fn a_daemon_that_loses_its_lease_kills_every_node_and_stops() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    for name in ["shop", "blog"] {
        deployed(&first, name);
    }
    first.stop();

    // Every App's Instance restored from the Registry, not only one created
    // through this daemon.
    let mut daemon = harness.daemon_with(&bucket, short_lease());
    let pids: Vec<u32> = ["shop", "blog"]
        .into_iter()
        .map(|name| running_instance(&daemon, name))
        .collect();

    // Another daemon's write replaces the lease, so the next renewal fails
    // its condition.
    bucket.put(
        "_organism/lease.json",
        r#"{"holder":"another daemon","expiresAt":99999999999999}"#,
    );

    // Well within the TTL, and far shorter than an Instance's drain grace.
    let status = daemon.wait(LEASE_TTL);
    assert!(!status.success());
    for pid in pids {
        assert!(!process_alive(pid), "Instance {pid} survived");
    }
    let logs = daemon.logs();
    assert!(logs.contains("lost the Bucket lease"), "{logs}");
    assert!(!logs.contains("stopping every Instance"), "{logs}");
}

/// Long enough that the renewal a test holds is still waiting for its answer
/// when organismd has stopped serving: renewals give up after a third of it.
const HELD_RENEWAL_TTL: Duration = Duration::from_secs(15);

/// Starts organismd and returns once its first renewal has reached the store
/// but not been answered, so organismd doesn't know the lease's version.
fn renewal_without_an_answer(harness: &Harness, bucket: &TestBucket) -> (harness::Proxy, Daemon) {
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            lease_ttl_seconds: Some(HELD_RENEWAL_TTL.as_secs()),
            ..DaemonConfig::default()
        },
    );
    let taken = bucket.get(LEASE).expect("the lease");
    proxy.hold_first_response_matching(LEASE);
    wait_until("a renewal to wait for its answer", HELD_RENEWAL_TTL, || {
        proxy.holding_response().then_some(())
    });
    let renewed = bucket.get(LEASE).expect("the lease");
    assert_ne!(renewed, taken, "the renewal has not landed");
    (proxy, daemon)
}

#[test]
fn a_stop_during_a_renewal_releases_the_lease() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (proxy, mut daemon) = renewal_without_an_answer(&harness, &bucket);

    let status = daemon.stop();
    proxy.drop_held_response();

    assert!(status.success(), "{}", daemon.logs());
    assert_eq!(lease_end(&bucket), 0, "{}", daemon.logs());
    // So the next organismd starts at once.
    harness.daemon(&bucket);
}

#[test]
fn a_renewal_whose_answer_is_lost_does_not_cost_the_lease() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (proxy, mut daemon) = renewal_without_an_answer(&harness, &bucket);
    let landed = bucket.get(LEASE);

    proxy.drop_held_response();

    // The next renewal finds the lease changed, by organismd itself.
    wait_until("the next renewal", HELD_RENEWAL_TTL, || {
        let (status, body) = daemon.request("GET", "/status", None);
        assert_eq!(status, 200, "{body}\n{}", daemon.logs());
        (bucket.get(LEASE) != landed).then_some(())
    });
    assert!(daemon.stop().success(), "{}", daemon.logs());
    assert_eq!(lease_end(&bucket), 0, "{}", daemon.logs());
}

#[test]
fn a_stop_leaves_a_lease_another_daemon_took_and_says_so() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let (proxy, mut daemon) = renewal_without_an_answer(&harness, &bucket);
    // The other one even has the same name: process ids are reused.
    let lease = bucket.get(LEASE).expect("the lease");
    let lease: Value = serde_json::from_str(&lease).unwrap();
    let other =
        json!({ "holder": lease["holder"], "expiresAt": 99_999_999_999_999_u64 }).to_string();
    bucket.put(LEASE, &other);

    daemon.stop();
    proxy.drop_held_response();

    assert_eq!(bucket.get(LEASE), Some(other));
    let logs = daemon.logs();
    assert!(
        logs.contains("the Bucket lease was not released: another organismd took it"),
        "{logs}"
    );
}

#[test]
fn deleting_a_large_prefix_removes_only_that_apps_objects() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    daemon.create_app("shop-2");
    // Three batches, not just one full page and a short tail.
    fill_prefix(&bucket, "shop", 2007);
    bucket.put("shop-2/kept", "other App's data");

    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
    assert_eq!(
        bucket.get("shop-2/kept").as_deref(),
        Some("other App's data")
    );
    assert_eq!(daemon.request("GET", "/apps/shop-2", None).0, 200);
}

#[test]
fn deleting_a_prefix_removes_keys_that_need_escaping() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    // One key at a time, so that each is the key whose removal proves progress.
    for name in [
        "%7E%252Fhistory.jsonl",
        "a%2Fb",
        "a%25b",
        "100%",
        "with space",
        "a+b",
        "a#b",
        "a?b=c&d",
        "~tilde",
        "[a]{b}|^`*",
        "<a>\"b\"",
        "雪/é",
    ] {
        let key = format!("shop/buckets/photos/{name}");
        daemon.create_app("shop");
        bucket.put_exact(&key, "data");
        assert_eq!(bucket.keys("shop"), [key]);

        let (status, response) = daemon.request("DELETE", "/apps/shop", None);
        assert_eq!(status, 204, "{name}: {response}\n{}", daemon.logs());
        assert!(bucket.keys("shop").is_empty(), "{name}");
        assert_deleted(&bucket, "shop");
    }
}

#[test]
fn deleting_a_prefix_accepts_directory_ordered_keys() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/deploy/current.json", "deployment");
    bucket.put("shop/deploy-blobs/asset", "asset");
    bucket.put("shop-2/kept", "other App's data");
    // SeaweedFS walks directories: deploy/ precedes deploy-blobs/, unlike
    // the lexical key order. This is a complete, current listing.
    let directory_page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>test</Name><Prefix>shop/</Prefix><KeyCount>2</KeyCount><MaxKeys>1000</MaxKeys>
  <IsTruncated>false</IsTruncated>
  <Contents><Key>shop/deploy/current.json</Key><LastModified>2026-01-01T00:00:00Z</LastModified>
  <ETag>"abc"</ETag><Size>10</Size><StorageClass>STANDARD</StorageClass></Contents>
  <Contents><Key>shop/deploy-blobs/asset</Key><LastModified>2026-01-01T00:00:00Z</LastModified>
  <ETag>"def"</ETag><Size>5</Size><StorageClass>STANDARD</StorageClass></Contents>
</ListBucketResult>"#;
    proxy.reply_after_matching("prefix=shop%2F", 0, directory_page);

    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 404);
    assert_eq!(
        bucket.get("shop-2/kept").as_deref(),
        Some("other App's data")
    );
}

#[test]
fn deleting_a_prefix_accepts_batches_that_move_backwards_lexically() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    fill_prefix(&bucket, "shop/deploy", 1000);
    bucket.put("shop/deploy-blobs/asset", "asset");
    bucket.put("shop-2/kept", "other App's data");
    // The first batch fills up inside deploy/. The fresh second listing
    // returns deploy-blobs/, which is lexically before every deleted key.
    let contents: String = (0..1000)
        .map(|index| {
            format!(
                "<Contents><Key>shop/deploy/object-{index:04}</Key>\
                 <LastModified>2026-01-01T00:00:00Z</LastModified>\
                 <ETag>\"abc\"</ETag><Size>4</Size>\
                 <StorageClass>STANDARD</StorageClass></Contents>"
            )
        })
        .collect();
    let first_page = format!(
        "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
         <Name>test</Name><Prefix>shop/</Prefix><KeyCount>1000</KeyCount><MaxKeys>1000</MaxKeys>\
         <IsTruncated>true</IsTruncated><NextContinuationToken>unused</NextContinuationToken>\
         {contents}</ListBucketResult>"
    );
    proxy.reply_after_matching("prefix=shop%2F", 0, &first_page);

    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
    assert_eq!(
        bucket.get("shop-2/kept").as_deref(),
        Some("other App's data")
    );
}

#[test]
fn stale_listing_after_a_delete_fails_instead_of_looping_or_finishing() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/data", "data");
    let stale_page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>test</Name><Prefix>shop/</Prefix><KeyCount>1</KeyCount><MaxKeys>1000</MaxKeys>
  <IsTruncated>false</IsTruncated>
  <Contents><Key>shop/data</Key><LastModified>2026-01-01T00:00:00Z</LastModified>
  <ETag>"abc"</ETag><Size>4</Size><StorageClass>STANDARD</StorageClass></Contents>
</ListBucketResult>"#;
    // The first ListObjectsV2 request for this exact bucket and case-sensitive
    // Prefix reads the real key. Replace the next listing, after its deletion,
    // with that now-stale key. Pinning the path and query avoids consuming an
    // unrelated ListObjectsV2 request (for example, an Instance's subprefix).
    let stale_listing = format!("/{}?list-type=2&prefix=shop%2F HTTP/1.1", bucket.name);
    proxy.reply_after_matching(&stale_listing, 1, stale_page);
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(proxy.refused_matches(), 2, "{response}\n{}", daemon.logs());
    assert_eq!(status, 500, "{response}\n{}", daemon.logs());
    assert!(
        response.to_string().contains("did not advance"),
        "{response}"
    );
    assert!(bucket.keys("shop").is_empty());
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["deleting"], true, "{record}");
    assert_eq!(
        daemon.request("GET", "/apps/shop", None).1["deleting"],
        true
    );

    // The synthetic page applied once; a later DELETE can finish from the
    // tombstone against SeaweedFS's real strongly consistent listing.
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    assert_deleted(&bucket, "shop");
}

#[test]
fn an_acknowledged_delete_that_keeps_the_key_fails_without_finishing() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/data", "data");
    // The store claims a successful DeleteObjects without removing the key.
    // Cleanup must prove progress, not accept an acknowledgement as evidence.
    let false_success = r#"<DeleteResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Deleted><Key>shop/data</Key></Deleted>
</DeleteResult>"#;
    proxy.reply_after_matching("?delete", 0, false_success);

    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{response}\n{}", daemon.logs());
    assert!(
        response.to_string().contains("did not remove key"),
        "{response}"
    );
    assert_eq!(bucket.get("shop/data").as_deref(), Some("data"));
    assert_eq!(
        daemon.request("GET", "/apps/shop", None).1["deleting"],
        true
    );
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["deleting"], true, "{record}");

    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
}

#[test]
fn partial_prefix_deletion_can_be_retried_after_a_listing_failure() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    fill_prefix(&bucket, "shop", 1007);
    bucket.put("shop-2/kept", "other App's data");
    // The first page is deleted; the fresh listing for the remainder fails.
    // Match shop's Prefix only: organismd also lists its own in the background,
    // which would use up the one refusal.
    proxy.refuse_after_matching("prefix=shop%2F", 1);
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{response}\n{}", daemon.logs());
    let remaining = bucket.keys("shop");
    assert!(
        !remaining.is_empty() && remaining.len() < 1007,
        "{} keys remain",
        remaining.len()
    );
    assert_eq!(
        daemon.request("GET", "/apps/shop", None).1["deleting"],
        true
    );
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["deleting"], true, "{record}");
    assert_eq!(
        bucket.get("shop-2/kept").as_deref(),
        Some("other App's data")
    );

    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
    assert_eq!(
        bucket.get("shop-2/kept").as_deref(),
        Some("other App's data")
    );
}

#[test]
fn a_failed_cleanup_retries_without_another_delete() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/leftover", "intact");
    proxy.refuse_matching(Some("list-type=2"));
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{response}");
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("intact"));
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(app["deleting"], true);
    wait_until("another failed automatic cleanup", INSTANCE_TIMEOUT, || {
        (daemon
            .logs()
            .matches("could not finish deleting App shop")
            .count()
            >= 2)
            .then_some(())
    });
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("intact"));
    proxy.refuse_matching(None);
    wait_until(
        "automatic cleanup after storage recovers",
        INSTANCE_TIMEOUT,
        || (daemon.request("GET", "/apps/shop", None).0 == 404).then_some(()),
    );
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
}

#[test]
fn deleting_app_reports_retry_diagnostics_across_failures_and_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    bucket.put("shop/leftover", "intact");
    proxy.refuse_matching(Some("prefix=shop%2F"));
    let (code, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(code, 500, "{response}");

    let observe = |daemon: &Daemon| {
        let (code, app) = daemon.request("GET", "/apps/shop", None);
        assert_eq!(code, 200, "{app}");
        let (code, status) = daemon.request("GET", "/status", None);
        assert_eq!(code, 200, "{status}");
        let listed = status["apps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == "shop")
            .unwrap();
        assert_eq!(app["deleting"], true, "{app}");
        // These are separate HTTP reads: a retry may start between them.
        // Each response must be coherent, not necessarily identical.
        for view in [&app, listed] {
            assert!(
                view["cleanupError"]
                    .as_str()
                    .unwrap()
                    .contains("delete Prefix shop"),
                "{view}"
            );
            let at = view["nextCleanupRetry"].as_u64();
            let remaining = view["cleanupRetryRemainingMs"].as_u64();
            assert_eq!(at.is_some(), remaining.is_some(), "{view}");
            if let (Some(at), Some(remaining)) = (at, remaining) {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64;
                assert!(remaining <= 60_000 && at.abs_diff(now) <= 60_000, "{view}");
            }
        }
        app
    };
    let first_at = wait_until("first scheduled retry", INSTANCE_TIMEOUT, || {
        observe(&daemon)["nextCleanupRetry"].as_u64()
    });
    let second = wait_until(
        "updated cleanup retry after another failure",
        INSTANCE_TIMEOUT,
        || {
            let app = observe(&daemon);
            (app["nextCleanupRetry"]
                .as_u64()
                .is_some_and(|at| at > first_at))
            .then_some(app)
        },
    );
    let second_at = second["nextCleanupRetry"].as_u64().unwrap();
    wait_until("third cleanup failure", INSTANCE_TIMEOUT, || {
        let app = observe(&daemon);
        (app["nextCleanupRetry"]
            .as_u64()
            .is_some_and(|at| at > second_at))
        .then_some(())
    });
    let reports = daemon
        .logs()
        .matches("could not finish deleting App shop")
        .count();
    assert_eq!(
        reports,
        2,
        "duplicate failures are rate-limited: {}",
        daemon.logs()
    );
    // Attempt 4 is a power of two, so test a changed reason on attempt 5
    // instead: it must log even though that attempt is not a power of two.
    assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 500);
    proxy.reply_after_matching("prefix=shop%2F", 0, "<invalid>");
    assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 500);
    // The log line can arrive after the response does.
    let reports = wait_until("a changed reason to be logged", INSTANCE_TIMEOUT, || {
        let reports = daemon
            .logs()
            .matches("could not finish deleting App shop")
            .count();
        (reports >= 4).then_some(reports)
    });
    assert_eq!(reports, 4, "{}", daemon.logs());
    proxy.refuse_matching(Some("prefix=shop%2F"));
    let text = daemon.organismctl(&["status"]);
    assert!(text.status.success(), "{text:?}");
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("shop (deleting)"), "{text}");
    assert!(
        text.contains("shop: cleanup failed: ") && text.contains("retry in "),
        "{text}"
    );
    let json = daemon.organismctl(&["status", "--json"]);
    assert!(json.status.success(), "{json:?}");
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert!(json["apps"][0]["nextCleanupRetry"].is_u64(), "{json}");
    // The diagnostics are never written into the Registry.
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert!(
        record.get("cleanupError").is_none() && record.get("nextCleanupRetry").is_none(),
        "{record}"
    );

    assert!(daemon.stop().success());
    let restarted = harness.daemon_with(&bucket, config());
    wait_until("restored cleanup retry", INSTANCE_TIMEOUT, || {
        observe(&restarted)["nextCleanupRetry"].as_u64()
    });
    proxy.refuse_matching(None);
    wait_until("restored cleanup completes", INSTANCE_TIMEOUT, || {
        (restarted.request("GET", "/apps/shop", None).0 == 404).then_some(())
    });
    let (_, status) = restarted.request("GET", "/status", None);
    assert!(status["apps"].as_array().unwrap().is_empty(), "{status}");
    restarted.create_app("shop");
    let (_, new_app) = restarted.request("GET", "/apps/shop", None);
    assert_eq!(new_app["deleting"], false);
    assert_eq!(new_app["cleanupError"], Value::Null);
    assert_eq!(new_app["nextCleanupRetry"], Value::Null);
    assert_eq!(new_app["cleanupRetryRemainingMs"], Value::Null);
    let (_, status) = restarted.request("GET", "/status", None);
    assert_eq!(status["apps"][0]["cleanupError"], Value::Null);
    assert_eq!(status["apps"][0]["nextCleanupRetry"], Value::Null);
    assert_eq!(status["apps"][0]["cleanupRetryRemainingMs"], Value::Null);
}

#[test]
fn disconnecting_after_a_durable_tombstone_does_not_strand_cleanup() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/leftover", "intact");
    proxy.hold_matching("list-type=2");
    let mut request = UnixStream::connect(&daemon.socket).unwrap();
    write!(
        request,
        "DELETE /apps/shop HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    wait_until(
        "cleanup after the durable tombstone",
        INSTANCE_TIMEOUT,
        || proxy.holding().then_some(()),
    );
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["deleting"], true, "{record}");
    drop(request);
    // The disconnected request's first attempt fails. Its daemon-owned
    // operation must release Active and schedule a retry without a client.
    proxy.refuse_matching(Some("list-type=2"));
    proxy.release_held();
    wait_until("cleanup failure after disconnect", INSTANCE_TIMEOUT, || {
        daemon
            .logs()
            .contains("could not finish deleting App shop")
            .then_some(())
    });
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("intact"));
    proxy.refuse_matching(None);
    wait_until("cleanup without another DELETE", INSTANCE_TIMEOUT, || {
        (daemon.request("GET", "/apps/shop", None).0 == 404).then_some(())
    });
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
}

#[test]
fn a_manual_failure_supersedes_an_older_retry_timer() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/leftover", "intact");
    // Fault only the App Prefix listing; other listings are not the retry.
    proxy.refuse_matching(Some("?list-type=2&prefix=shop%2F HTTP/1.1"));
    assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 500);
    wait_until("first automatic failure", INSTANCE_TIMEOUT, || {
        (daemon
            .logs()
            .matches("could not finish deleting App shop")
            .count()
            >= 2)
            .then_some(())
    });
    let automatic_failure = Instant::now();
    // A manual retry fails before the pending two-second timer fires. Its
    // new four-second deadline replaces the earlier one.
    assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 500);
    assert!(automatic_failure.elapsed() < Duration::from_secs(2));
    proxy.refuse_matching(None);
    proxy.hold_matching("?list-type=2&prefix=shop%2F HTTP/1.1");
    thread::sleep(Duration::from_millis(2500).saturating_sub(automatic_failure.elapsed()));
    assert!(
        !proxy.holding(),
        "the superseded timer started cleanup early"
    );
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("intact"));
    wait_until("the manual failure's own retry", INSTANCE_TIMEOUT, || {
        proxy.holding().then_some(())
    });
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 409, "{response}");
    proxy.release_held();
    wait_until("automatic cleanup finishes", INSTANCE_TIMEOUT, || {
        (daemon.request("GET", "/apps/shop", None).0 == 404).then_some(())
    });
    assert_deleted(&bucket, "shop");
}

#[test]
fn a_manual_delete_cannot_overlap_a_held_automatic_retry_or_delete_its_replacement() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/old", "old data");
    // Exclude concurrent Instance listings of shop/cells/ and other subprefixes.
    proxy.refuse_first_matching("?list-type=2&prefix=shop%2F HTTP/1.1");
    assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 500);
    proxy.hold_matching("list-type=2");
    wait_until(
        "automatic retry listing the Prefix",
        INSTANCE_TIMEOUT,
        || proxy.holding().then_some(()),
    );
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 409, "{response}");
    proxy.release_held();
    wait_until("automatic retry finishes", INSTANCE_TIMEOUT, || {
        (daemon.request("GET", "/apps/shop", None).0 == 404).then_some(())
    });
    assert_deleted(&bucket, "shop");
    daemon.create_app("shop");
    bucket.put("shop/new", "replacement data");
    // Nothing observable shows a stray retry's delete not happening; give one time to run.
    thread::sleep(Duration::from_secs(2));
    assert_eq!(bucket.get("shop/new").as_deref(), Some("replacement data"));
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 200);
}

#[test]
fn a_held_cleanup_retry_stops_with_organismd_and_restart_resumes_it() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    bucket.put("shop/leftover", "intact");
    // Fault only the App Prefix listing; the Instance may list its subprefixes.
    proxy.refuse_first_matching("?list-type=2&prefix=shop%2F HTTP/1.1");
    assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 500);
    proxy.hold_matching("list-type=2");
    wait_until(
        "held cleanup retry before shutdown",
        INSTANCE_TIMEOUT,
        || proxy.holding().then_some(()),
    );
    daemon.stop();
    proxy.forward_held();
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("intact"));
    let restarted = harness.daemon_with(&bucket, config());
    wait_until("restored tombstone cleanup", INSTANCE_TIMEOUT, || {
        (restarted.request("GET", "/apps/shop", None).0 == 404).then_some(())
    });
    assert_deleted(&bucket, "shop");
    assert!(bucket.keys("shop").is_empty());
}

#[test]
fn a_held_cleanup_retry_stops_on_bucket_lease_loss() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..short_lease()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/leftover", "intact");
    // Fault only the App Prefix listing; the Instance may list its subprefixes.
    proxy.refuse_first_matching("?list-type=2&prefix=shop%2F HTTP/1.1");
    assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 500);
    proxy.hold_matching("list-type=2");
    wait_until("held cleanup retry", INSTANCE_TIMEOUT, || {
        proxy.holding().then_some(())
    });
    bucket.put(
        "_organism/lease.json",
        r#"{"holder":"another daemon","expiresAt":99999999999999}"#,
    );
    assert!(!daemon.wait(LEASE_TTL).success());
    let answered = proxy.forwarded_answers();
    proxy.forward_held();
    wait_until(
        "the forwarded listing to be answered",
        INSTANCE_TIMEOUT,
        || (proxy.forwarded_answers() > answered).then_some(()),
    );
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("intact"));
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["deleting"], true, "{record}");
}

#[test]
fn a_restarted_daemon_finishes_an_interrupted_delete() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let mut first = harness.daemon(&bucket);
    deployed(&first, "shop");
    deployed(&first, "blog");
    first.stop();

    // A daemon died after marking shop deleted and deleting part of its
    // Prefix.
    bucket.put(
        "_organism/apps/shop.json",
        r#"{"app":{"name":"shop"},"generation":0,"port":1,"deleting":true}"#,
    );
    bucket.put_exact("shop/left%2Fover", "data");

    let second = harness.daemon(&bucket);
    wait_until("the interrupted delete to finish", INSTANCE_TIMEOUT, || {
        (second.request("GET", "/apps/shop", None).0 == 404).then_some(())
    });
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
    assert!(process_alive(running_instance(&second, "blog")));
}

#[test]
fn a_restart_with_a_slow_unfinished_delete_serves_other_apps_and_the_api_at_once() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    // The Registry lists shop, the App being deleted, before web.
    daemon.create_app("shop");
    daemon.create_app("web");
    daemon.commit_artifact("web", greeter("hello"));
    bucket.put("shop/leftover", "data");
    // Fault only the App Prefix listing, which no other step sends.
    let listing = "?list-type=2&prefix=shop%2F HTTP/1.1";
    proxy.refuse_matching(Some(listing));
    assert_eq!(daemon.request("DELETE", "/apps/shop", None).0, 500);
    daemon.stop();
    proxy.refuse_matching(None);

    proxy.hold_matching(listing);
    let daemon = harness.daemon_with(&bucket, config());
    assert_eq!(daemon.app_get("web", "/"), (200, "hello".to_string()));
    wait_until("the delete to reach the store", INSTANCE_TIMEOUT, || {
        proxy.holding().then_some(())
    });
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!((status, &app["deleting"]), (200, &json!(true)), "{app}");
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": "shop" })));
    assert_eq!(status, 409, "{body}");
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("data"));

    proxy.forward_held();
    wait_until("the delete to finish", INSTANCE_TIMEOUT, || {
        (daemon.request("GET", "/apps/shop", None).0 == 404).then_some(())
    });
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
}

/// A failed cleanup must keep its durable tombstone, including after restore.
fn assert_pending_delete(daemon: &Daemon, bucket: &TestBucket, artifact: &str) {
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{app}");
    assert_eq!(app["deleting"], true, "{app}");
    assert!(
        app["instances"]
            .as_array()
            .unwrap()
            .iter()
            .all(|instance| instance["running"] == false)
    );
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["deleting"], true, "{record}");
    assert_ne!(record["deleted"], true, "{record}");
    assert!(bucket.keys("shop").is_empty());
    for (method, path, body) in [
        ("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 }))),
        (
            "POST",
            "/apps/shop/commit",
            Some(only_worker("shop", artifact)),
        ),
        ("GET", "/apps/shop/kv/cache/list", None),
    ] {
        let (status, response) = daemon.request(method, path, body);
        assert_eq!(status, 409, "{method} {path}: {response}");
    }
    let (status, response) = daemon.request("POST", "/apps", Some(json!({ "name": "shop" })));
    assert_eq!(status, 409, "{response}");
    assert_eq!(
        daemon.request("GET", "/apps/shop", None).1["deleting"],
        true
    );
}

#[test]
fn failed_cleanup_stays_delete_only_during_retry_and_across_restart() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let identity = age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string();
    let config = || DaemonConfig {
        endpoint: Some(proxy.endpoint.clone()),
        secrets_identity: Some(identity.clone()),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    bucket.put(
        "_organism/secrets/shop/legacy-test-ciphertext.age",
        "opaque test fixture",
    );
    let artifact = daemon.stage(json!({
        "module": { "name": "worker.js", "content": "export default { fetch() { return new Response('ok'); } };" },
        "config": { "compatibility_date": "2026-09-01" }
    }));
    daemon.commit("shop", &artifact);
    assert_eq!(daemon.app_get("shop", "/"), (200, "ok".to_string()));
    bucket.put("shop/leftover", "Prefix data");

    // Hold cleanup after the Prefix is gone. While it is active a second
    // DELETE must refuse; release the request into a fault to fail cleanup.
    proxy.hold_matching("_organism/secrets/shop");
    thread::scope(|scope| {
        let deleting = scope.spawn(|| daemon.request("DELETE", "/apps/shop", None));
        wait_until("secret cleanup to start", INSTANCE_TIMEOUT, || {
            proxy.holding().then_some(())
        });
        assert!(bucket.keys("shop").is_empty());
        let record: Value =
            serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
        assert_eq!(record["deleting"], true, "{record}");
        let (status, response) = daemon.request("DELETE", "/apps/shop", None);
        assert_eq!(status, 409, "{response}");
        proxy.refuse_matching(Some("_organism/secrets/shop"));
        proxy.release_held();
        let (status, response) = deleting.join().unwrap();
        assert_eq!(status, 500, "{response}");
    });
    assert_pending_delete(&daemon, &bucket, &artifact);
    assert!(!bucket.keys("_organism/secrets/shop").is_empty());

    daemon.stop();
    let daemon = harness.daemon_with(&bucket, config());
    // Restore tries cleanup while the storage fault remains. Its API must
    // never serve the tombstone as a live App, even before retry.
    wait_until("failed restored cleanup", INSTANCE_TIMEOUT, || {
        daemon
            .logs()
            .contains("could not finish deleting App shop")
            .then_some(())
    });
    assert_pending_delete(&daemon, &bucket, &artifact);
    proxy.refuse_matching(None);
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    assert!(bucket.keys("shop").is_empty());
    assert!(bucket.keys("_organism/secrets/shop").is_empty());
    assert_deleted(&bucket, "shop");
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 404);
}

#[test]
fn failure_before_the_delete_tombstone_keeps_the_app_live() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/leftover", "intact");
    // The first PUT never reaches SeaweedFS; the fallback repair succeeds, so
    // returning the App to live operation is safe.
    proxy.refuse_first_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{response}");
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("intact"));
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200);
    assert_eq!(app["deleting"], false, "{app}");
    // Nothing observable shows a cleanup that must not start; give one time to run.
    thread::sleep(Duration::from_secs(2));
    assert_eq!(bucket.get("shop/leftover").as_deref(), Some("intact"));
    assert_ne!(
        serde_json::from_str::<Value>(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap()["deleting"],
        true
    );
    let (status, response) = daemon.request(
        "PATCH",
        "/apps/shop",
        Some(json!({ "env": { "CHANGED": "1" } })),
    );
    assert_eq!(status, 200, "{response}");
    assert_eq!(
        daemon.request("GET", "/apps/shop", None).1["env"],
        json!({ "CHANGED": "1" })
    );
}

#[test]
fn a_committed_tombstone_with_a_lost_response_cannot_be_repaired_live() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let identity = age::x25519::Identity::generate()
        .to_string()
        .expose_secret()
        .to_string();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            secrets_identity: Some(identity),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put(
        "_organism/secrets/shop/legacy-test-ciphertext.age",
        "opaque test fixture",
    );
    bucket.put("shop/leftover", "data");

    // SeaweedFS commits the tombstone but its response is lost. The fallback
    // write itself is allowed through the proxy: it must not succeed by
    // reading the new tombstone's ETag and putting a live record over it.
    proxy.hold_first_response_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    thread::scope(|scope| {
        let delete = scope.spawn(|| daemon.request("DELETE", "/apps/shop", None));
        wait_until("the committed tombstone response", INSTANCE_TIMEOUT, || {
            proxy.holding_response().then_some(())
        });
        let record: Value =
            serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
        assert_eq!(record["deleting"], true, "{record}");
        proxy.refuse_matching(Some("_organism/secrets/shop"));
        proxy.drop_held_response();
        let (status, response) = delete.join().unwrap();
        assert_eq!(status, 500, "{response}");
    });
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{app}");
    assert_eq!(app["deleting"], true, "{app}");
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["deleting"], true, "{record}");
    assert!(bucket.keys("shop").is_empty());
    let (status, response) =
        daemon.request("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 })));
    assert_eq!(status, 409, "{response}");
    proxy.refuse_matching(None);
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}");
    assert_deleted(&bucket, "shop");
}

#[test]
fn a_committed_tombstone_with_a_lost_response_and_failed_repair_stays_delete_only() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..DaemonConfig::default()
        },
    );
    daemon.create_app("shop");
    bucket.put("shop/leftover", "intact until tombstone is proved");

    // The Registry accepted the tombstone, but its reply was lost. The
    // fallback cannot be confirmed either: no cleanup may start and the
    // in-memory App cannot return to live just because DELETE answered 500.
    proxy.hold_first_response_matching(&format!("PUT /{}/_organism/apps/shop.json", bucket.name));
    thread::scope(|scope| {
        let delete = scope.spawn(|| daemon.request("DELETE", "/apps/shop", None));
        wait_until("the tombstone response", INSTANCE_TIMEOUT, || {
            proxy.holding_response().then_some(())
        });
        let record: Value =
            serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
        assert_eq!(record["deleting"], true, "{record}");
        proxy.refuse_matching(Some("_organism/apps/shop.json"));
        proxy.drop_held_response();
        let (status, response) = delete.join().unwrap();
        assert_eq!(status, 500, "{response}");
    });
    // Nothing observable shows a cleanup that must not start; give one time to run.
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        bucket.get("shop/leftover").as_deref(),
        Some("intact until tombstone is proved")
    );
    let (status, app) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 200, "{app}");
    assert_eq!(app["deleting"], true, "{app}");
    assert!(
        app["instances"]
            .as_array()
            .unwrap()
            .iter()
            .all(|instance| instance["running"] == false),
        "{app}"
    );
    // Without storage, retry cannot prove a tombstone and cannot destroy
    // the Prefix; after recovery, it repairs the fallback and tombstones
    // again before cleanup.
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 500, "{response}");
    assert!(bucket.get("shop/leftover").is_some());
    proxy.refuse_matching(None);
    for (method, path, body) in [
        ("PATCH", "/apps/shop", Some(json!({ "memoryMb": 256 }))),
        ("GET", "/apps/shop/kv/cache/list", None),
    ] {
        let (status, response) = daemon.request(method, path, body);
        assert_eq!(status, 409, "{method} {path}: {response}");
    }
    let record: Value =
        serde_json::from_str(&bucket.get("_organism/apps/shop.json").unwrap()).unwrap();
    assert_eq!(record["deleting"], true, "{record}");
    let (status, response) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{response}\n{}", daemon.logs());
    assert!(bucket.keys("shop").is_empty());
    assert_deleted(&bucket, "shop");
}

#[test]
fn a_fence_mid_delete_stops_every_bucket_write() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let mut daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..short_lease()
        },
    );
    deployed(&daemon, "shop");
    running_instance(&daemon, "shop");
    bucket.put("shop/data", "kept");
    let record = bucket
        .get("_organism/apps/shop.json")
        .expect("shop's record");
    let mut keys = bucket.keys("shop");
    // workerd may write a probe range while the Instance starts, independently of
    // App deletion. Compare the App's keys, not those transient probe keys.
    keys.retain(|key| !key.starts_with("shop/probe/"));
    keys.sort();

    // The bucket stops answering organismd, so its lease renewals hang until
    // the fence fires, while a delete is under way. The delete is connected
    // before the stall and sent right after it: the fence is at least half a
    // TTL away, but slow bucket operations in between used to outlast it.
    let mut delete = UnixStream::connect(&daemon.socket).expect("connect to organismd");
    proxy.stall();
    write!(
        delete,
        "DELETE /apps/shop HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    // The delete is under way, before the fence, once a create of the same
    // name is refused as still being deleted: that refusal touches no bucket.
    wait_until("shop's delete to start", LEASE_TTL / 2, || {
        let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": "shop" })));
        assert_eq!(status, 409, "{body}");
        body.to_string()
            .contains("still being deleted")
            .then_some(())
    });
    daemon.wait_for_log("killing every Instance", LEASE_TTL * 2);

    // Once the bucket answers again, nothing organismd started before the
    // fence may land.
    proxy.resume();
    assert!(!daemon.wait(LEASE_TTL).success());
    // organismd has exited and the proxy closed the stalled connections, so no write is pending.
    thread::sleep(Duration::from_secs(1));
    assert_eq!(bucket.get("_organism/apps/shop.json"), Some(record));
    let mut after = bucket.keys("shop");
    after.retain(|key| !key.starts_with("shop/probe/"));
    after.sort();
    assert_eq!(after, keys);
    drop(delete);
}
