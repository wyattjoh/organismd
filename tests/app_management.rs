//! Manage a deployed App through organismctl and observe the real daemon's
//! API, its Instance's port, and bucket-visible cleanup. Requires Linux and devenv's SeaweedFS.

mod harness;

use std::time::Duration;

use harness::{Daemon, DaemonConfig, Harness, greeter, wait_until};
use serde_json::{Value, json};

fn app_json(daemon: &Daemon, args: &[&str]) -> Value {
    let output = daemon.organismctl(args);
    assert!(output.status.success(), "{output:?}\n{}", daemon.logs());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn app_level_exposure_settings_are_refused() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    daemon.create_app("shop");
    // Each Worker's Commit entry says where it is exposed, not the App.
    for (field, value) in [
        ("tailscale", json!({ "tags": ["tag:shop"] })),
        ("public", json!({})),
        ("workerServices", json!(["greeter"])),
    ] {
        for (method, path, mut body) in [
            ("POST", "/apps", json!({ "name": "other" })),
            ("PATCH", "/apps/shop", json!({})),
        ] {
            body[field] = value.clone();
            let (code, answer) = daemon.request(method, path, Some(body.clone()));
            assert_eq!(code, 400, "{method} {body}: {answer}");
            let error = answer["error"].as_str().unwrap_or_default();
            assert!(
                error.starts_with(&format!("{field}: ")) && error.contains("`workers`"),
                "{method} {body}: {answer}"
            );
        }
    }
    let (code, _) = daemon.request("GET", "/apps/other", None);
    assert_eq!(code, 404);
    let (_, app) = daemon.request("GET", "/apps/shop", None);
    for field in ["tailscale", "public", "workerServices"] {
        assert!(app.get(field).is_none(), "{app}");
    }
}

#[test]
fn a_deployed_app_can_be_inspected_updated_and_permanently_deleted() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = harness.daemon(&bucket);
    // Apps declare no Hosts: their Instance's port, or their Tailscale Service,
    // reaches them.
    let (code, body) = daemon.request(
        "POST",
        "/apps",
        Some(json!({ "name": "shop", "hosts": ["shop.test"] })),
    );
    assert_eq!(code, 400, "{body}");
    assert!(body.to_string().contains("unknown field `hosts`"), "{body}");
    daemon.create_app("shop");
    let worker = greeter("hello");
    let artifact = daemon.stage(worker.clone());
    let committed = daemon.commit("shop", &artifact);
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));

    let app = app_json(&daemon, &["app", "show", "shop", "--json"]);
    assert_eq!(app["version"], committed["version"]);
    assert_eq!(app["artifact"], artifact);
    let fetched = app_json(&daemon, &["app", "config", "shop"]);
    assert_eq!(fetched["config"], worker["config"]);
    assert_eq!(fetched["version"], committed["version"]);
    assert_eq!(fetched["artifact"], artifact);

    let updated = app_json(
        &daemon,
        &[
            "app",
            "update",
            "shop",
            "--env",
            "RUST_LOG=warn",
            "--timeout-seconds",
            "120",
            "--json",
        ],
    );
    assert_eq!(updated["instances"].as_array().unwrap().len(), 1);
    assert_eq!(updated["env"], json!({ "RUST_LOG": "warn" }));
    assert_eq!(updated["version"], committed["version"]);
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));

    bucket.put("shop/operator-data.txt", "App data");
    bucket.put("other/operator-data.txt", "unrelated data");
    let refused = daemon.organismctl(&["app", "delete", "shop"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 200);
    assert_eq!(
        bucket.get("shop/operator-data.txt").as_deref(),
        Some("App data")
    );

    let deleted = daemon.organismctl(&["app", "delete", "shop", "--yes"]);
    assert!(deleted.status.success(), "{deleted:?}\n{}", daemon.logs());
    assert!(String::from_utf8_lossy(&deleted.stdout).contains("Deleted App shop"));
    assert_eq!(daemon.request("GET", "/apps/shop", None).0, 404);
    assert!(bucket.keys("shop").is_empty());
    assert_eq!(
        bucket.get("other/operator-data.txt").as_deref(),
        Some("unrelated data")
    );
    // The deleted App's Instance exits for good, so nothing announces a restart.
    let logs = daemon.logs();
    assert!(
        !logs
            .lines()
            .any(|line| line.contains("[shop/") && line.contains("organism: restart")),
        "{logs}"
    );
}

#[test]
fn incomplete_cli_deletion_reports_pending_cleanup_and_recovers_in_the_daemon() {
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
    bucket.put("shop/operator-data.txt", "App data");
    proxy.refuse_matching(Some("prefix=shop%2F"));
    let output = daemon.organismctl(&["app", "delete", "shop", "--yes"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("deletion is pending"),
        "{output:?}"
    );
    let app = app_json(&daemon, &["app", "show", "shop", "--json"]);
    assert_eq!(app["deleting"], true);
    assert!(app["cleanupError"].is_string(), "{app}");
    assert_eq!(
        bucket.get("shop/operator-data.txt").as_deref(),
        Some("App data")
    );
    proxy.refuse_matching(None);
    wait_until("automatic App cleanup", Duration::from_secs(30), || {
        (daemon.request("GET", "/apps/shop", None).0 == 404).then_some(())
    });
    assert!(bucket.keys("shop").is_empty());
}
