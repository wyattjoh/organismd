//! Each App's storage use (ORG-311), as status, `app show` and the HTTP API
//! report it, in every storage mode.

mod harness;

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use harness::{
    Daemon, DaemonConfig, FakeCloudflare, Harness, TestBucket, counter, greeter, now_ms, wait_until,
};
use serde_json::{Value, json};

const WITHIN: Duration = Duration::from_secs(60);
/// organismd's listing of `shop/`, and no listing a workerd makes inside it.
const LISTING: &str = "prefix=shop%2F HTTP";

/// Measures every 200 ms rather than about once an hour.
fn measuring_often() -> DaemonConfig {
    DaemonConfig {
        env: vec![("ORGANISM_TEST_STORAGE_USE_MS".into(), "200".into())],
        secrets_identity: Some(
            age::x25519::Identity::generate()
                .to_string()
                .expose_secret()
                .to_string(),
        ),
        ..DaemonConfig::default()
    }
}

/// `bucketPerApp` against `cloudflare`, its API token kept in `dir`.
fn bucket_per_app(cloudflare: &FakeCloudflare, dir: &tempfile::TempDir) -> DaemonConfig {
    let token: PathBuf = dir.path().join("cloudflare-token");
    std::fs::write(&token, "api-token").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    DaemonConfig {
        storage_credentials: Some(json!({
            "mode": "bucketPerApp",
            "backend": "r2",
            "accountId": "acct",
            "apiTokenFile": token,
            "apiUrl": cloudflare.url,
        })),
        ..measuring_often()
    }
}

fn shop(daemon: &Daemon) {
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
}

/// Objects of the App's own, beside what is not: a sibling's Prefix and
/// organismd's history and metrics of it.
fn fill(bucket: &TestBucket) {
    bucket.put("shop/kv/a", "12345");
    bucket.put("shop/r2/deep/b", "1234567");
    bucket.put("shop-2/kv/a", "not shop's");
    bucket.put("_organism/metrics/shop/other", "not counted");
    bucket.put("_organism/secrets/shop/other", "not counted");
}

fn view(daemon: &Daemon, app: &str) -> Value {
    let (status, view) = daemon.request("GET", &format!("/apps/{app}"), None);
    assert_eq!(status, 200, "{view}");
    view
}

/// Waits until the App is reported to use exactly what `bucket` holds under
/// its name, and returns the figure.
fn wait_use(daemon: &Daemon, bucket: &TestBucket) -> Value {
    wait_until("the storage use to be measured", WITHIN, || {
        let measured = view(daemon, "shop")["storageUse"].clone();
        let held: u64 = bucket.sizes("shop").values().sum();
        (measured["bytes"] == held).then_some(measured)
    })
}

fn cli(daemon: &Daemon, args: &[&str]) -> String {
    let output = daemon.organismctl(args);
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn measured_in(config: DaemonConfig) {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, config);
    let began = now_ms();
    shop(&daemon);
    fill(&bucket);

    let measured = wait_use(&daemon, &bucket);
    assert!(measured["bytes"].as_u64() >= Some(12), "{measured}");
    let at = measured["measuredAt"].as_u64().unwrap();
    assert!((began..=now_ms()).contains(&at), "{measured}");
    let (status, body) = daemon.request("GET", "/status", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["apps"][0]["storageUse"]["bytes"], measured["bytes"],
        "{body}"
    );
    assert!(
        body["apps"][0]["storageUse"]["measuredAt"].is_u64(),
        "{body}"
    );
}

#[test]
fn storage_use_is_what_the_app_holds_in_shared_mode() {
    measured_in(DaemonConfig {
        storage_credentials: Some(json!({ "mode": "shared" })),
        ..measuring_often()
    });
}

#[test]
fn storage_use_is_what_the_app_holds_in_prefix_mode() {
    measured_in(DaemonConfig {
        storage_credentials: Some(json!({ "mode": "prefix", "backend": "seaweedfs" })),
        ..measuring_often()
    });
}

#[test]
fn storage_use_is_read_from_the_apps_own_bucket_and_kept_when_that_fails() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let cloudflare = FakeCloudflare::start();
    let dir = tempfile::tempdir().unwrap();
    let daemon = harness.daemon_with(&bucket, bucket_per_app(&cloudflare, &dir));
    shop(&daemon);
    let own = TestBucket {
        name: cloudflare.buckets()[0].clone(),
    };
    own.put("shop/kv/a", "12345");
    // Not the Organism's bucket.
    bucket.put("shop/kv/a", "elsewhere");
    let measured = wait_use(&daemon, &own);

    cloudflare.lose_bucket(&own.name);
    daemon.wait_for_log("could not measure App shop's storage use", WITHIN);
    let kept = view(&daemon, "shop")["storageUse"].clone();
    assert_eq!(kept["bytes"], measured["bytes"]);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(view(&daemon, "shop")["storageUse"], kept);
    // The store no longer has it for the drop to delete.
    std::mem::forget(own);
}

#[test]
fn storage_use_is_unknown_until_measured() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // At the usual interval.
    let daemon = harness.daemon(&bucket);
    shop(&daemon);

    let app = view(&daemon, "shop");
    assert!(app["storageUse"].is_null(), "{app}");
    for args in [&["status"][..], &["app", "show", "shop"]] {
        let printed = cli(&daemon, args);
        assert!(printed.contains("STORAGE"), "{printed}");
        assert!(printed.contains("unknown"), "{printed}");
    }
}

#[test]
fn the_cli_reports_storage_use_and_when_it_was_measured() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, measuring_often());
    shop(&daemon);
    fill(&bucket);
    wait_use(&daemon, &bucket);

    for args in [&["status"][..], &["app", "show", "shop"]] {
        let printed = cli(&daemon, args);
        assert!(printed.contains("1MiB (measured "), "{printed}");
        assert!(printed.contains(" ago)"), "{printed}");
    }
}

#[test]
fn a_slow_measurement_keeps_the_last_figure_and_delays_no_deploy() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..measuring_often()
        },
    );
    shop(&daemon);
    fill(&bucket);
    wait_use(&daemon, &bucket);

    proxy.hold_matching(LISTING);
    wait_until("a measurement to be held", WITHIN, || {
        proxy.holding().then_some(())
    });
    let measured = view(&daemon, "shop")["storageUse"].clone();
    bucket.put("shop/kv/c", "123");
    daemon.commit_artifact("shop", greeter("again"));
    assert_eq!(daemon.app_get("shop", "/").1, "again");
    daemon.create_app("blog");
    daemon.commit_artifact("blog", greeter("blog"));
    thread::sleep(Duration::from_secs(1));
    assert_eq!(view(&daemon, "shop")["storageUse"], measured);

    proxy.release_held();
    let after = wait_use(&daemon, &bucket);
    assert_ne!(after["bytes"], measured["bytes"]);
}

#[test]
fn an_app_created_again_does_not_inherit_its_figure() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..measuring_often()
        },
    );
    shop(&daemon);
    fill(&bucket);
    wait_use(&daemon, &bucket);
    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}");

    // So that the new App is not measured before it is looked at.
    proxy.hold_matching(LISTING);
    daemon.create_app("shop");
    let app = view(&daemon, "shop");
    assert!(app["storageUse"].is_null(), "{app}");
    proxy.release_held();
    wait_use(&daemon, &bucket);
}

/// Measures about every 99 s. `shop` has its first turn after 1.5 s, and its
/// hash puts the next of its usual turns 84 s in, past [`WITHIN`].
fn measuring_seldom(config: DaemonConfig) -> DaemonConfig {
    DaemonConfig {
        env: vec![("ORGANISM_TEST_STORAGE_USE_MS".into(), "99000".into())],
        ..config
    }
}

#[test]
fn an_app_with_its_own_bucket_is_measured_soon_after_its_first_commit() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let cloudflare = FakeCloudflare::start();
    let dir = tempfile::tempdir().unwrap();
    let daemon = harness.daemon_with(&bucket, measuring_seldom(bucket_per_app(&cloudflare, &dir)));
    daemon.create_app("shop");
    // Past its turn, which would find no bucket.
    thread::sleep(Duration::from_secs(5));
    assert!(view(&daemon, "shop")["storageUse"].is_null());
    assert!(!daemon.logs().contains("could not measure"));

    daemon.commit_artifact("shop", greeter("hello"));
    let _own = TestBucket {
        name: cloudflare.buckets()[0].clone(),
    };
    wait_until("the App to be measured", WITHIN, || {
        view(&daemon, "shop")["storageUse"]
            .is_object()
            .then_some(())
    });
}

#[test]
fn a_failed_first_measurement_is_soon_repeated() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        measuring_seldom(DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            ..measuring_often()
        }),
    );
    proxy.refuse_matching(Some(LISTING));
    daemon.create_app("shop");
    daemon.wait_for_log("could not measure App shop's storage use", WITHIN);
    assert!(view(&daemon, "shop")["storageUse"].is_null());

    proxy.refuse_matching(None);
    wait_use(&daemon, &bucket);
}

#[test]
fn an_app_over_its_warning_limit_warns_and_keeps_running() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon_with(&bucket, measuring_often());
    shop(&daemon);
    let record = "_organism/apps/shop.json";
    let without_nonce = |record: &str| {
        let mut record: Value = serde_json::from_str(record).unwrap();
        record.as_object_mut().unwrap().remove("nonce");
        record
    };
    let unset = bucket.get(record).unwrap();
    let running = view(&daemon, "shop")["instances"].clone();

    let (code, answer) =
        daemon.request("PATCH", "/apps/shop", Some(json!({ "storageWarnAtMb": 0 })));
    assert_eq!(code, 400, "{answer}");
    assert!(answer.to_string().contains("storageWarnAtMb"), "{answer}");
    assert_eq!(bucket.get(record).unwrap(), unset);

    cli(
        &daemon,
        &["app", "update", "shop", "--storage-warn-at-mb", "1"],
    );
    wait_use(&daemon, &bucket);
    let under = view(&daemon, "shop");
    assert_eq!(under["storageWarnAtMb"], 1, "{under}");
    assert_eq!(under.get("storageWarning"), None, "{under}");

    bucket.put("shop/kv/large", &"x".repeat(1024 * 1024 + 1));
    wait_use(&daemon, &bucket);
    let over = view(&daemon, "shop");
    assert_eq!(over["storageWarning"], true, "{over}");
    let (_, status) = daemon.request("GET", "/status", None);
    assert_eq!(status["apps"][0]["storageWarning"], true, "{status}");
    let table = cli(&daemon, &["status"]);
    assert!(table.contains("over 1MiB"), "{table}");
    let shown = cli(&daemon, &["app", "show", "shop"]);
    assert!(shown.contains("over 1MiB"), "{shown}");

    // Nothing is blocked, and no Instance was restarted by any of it.
    assert_eq!(daemon.app_get("shop", "/").0, 200);
    let now = view(&daemon, "shop")["instances"].clone();
    assert_eq!(now[0]["pid"], running[0]["pid"], "{now}");
    assert_eq!(now[0]["generation"], running[0]["generation"], "{now}");
    daemon.commit_artifact("shop", counter());
    for count in ["1", "2"] {
        assert_eq!(daemon.app_get("shop", "/?name=a"), (200, count.into()));
    }
    assert_eq!(view(&daemon, "shop")["storageWarning"], true);

    bucket.delete("shop/kv/large");
    wait_until("the warning to clear", WITHIN, || {
        view(&daemon, "shop")
            .get("storageWarning")
            .is_none()
            .then_some(())
    });

    cli(
        &daemon,
        &["app", "update", "shop", "--storage-warn-at-mb", "2"],
    );
    assert_eq!(view(&daemon, "shop")["storageWarnAtMb"], 2);
    let removed = cli(
        &daemon,
        &[
            "app",
            "update",
            "shop",
            "--storage-warn-at-mb",
            "none",
            "--json",
        ],
    );
    assert!(!removed.contains("storageWarn"), "{removed}");
    assert_eq!(
        without_nonce(&bucket.get(record).unwrap())["app"],
        without_nonce(&unset)["app"]
    );

    let created = daemon.create_app_with(json!({ "name": "vault", "storageWarnAtMb": 5 }));
    assert_eq!(created["storageWarnAtMb"], 5, "{created}");
    assert_eq!(created.get("storageWarning"), None, "{created}");
    let (code, answer) = daemon.request(
        "PATCH",
        "/apps/vault",
        Some(json!({ "storageWarnAtMb": null })),
    );
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer.get("storageWarnAtMb"), None, "{answer}");
}

#[test]
fn an_app_is_first_measured_soon_after_it_starts() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    // Measures about every 240 s, each App first within a twelfth of that.
    let config = || DaemonConfig {
        env: vec![("ORGANISM_TEST_STORAGE_USE_MS".into(), "240000".into())],
        ..measuring_often()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    let apps = ["shop", "vault", "blog"];
    for app in apps {
        daemon.create_app(app);
    }
    let all_measured = |daemon: &Daemon| {
        wait_until("every App's first turn", Duration::from_secs(40), || {
            apps.iter()
                .all(|app| view(daemon, app)["storageUse"].is_object())
                .then_some(())
        });
    };
    all_measured(&daemon);
    assert!(daemon.stop().success());
    all_measured(&harness.daemon_with(&bucket, config()));
}
