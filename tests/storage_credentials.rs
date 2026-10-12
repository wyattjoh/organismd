//! `storageCredentials`: in `prefix` mode each App's Nodes hold MinIO
//! credentials confined to its own Prefix, proved before they're used and
//! revoked with the App; `shared` keeps organismd's own.

mod harness;

use std::time::Duration;

use harness::{Daemon, DaemonConfig, Harness, TestBucket, greeter, process_environ};
use serde_json::{Value, json};

fn prefix_mode() -> Option<Value> {
    Some(json!({ "mode": "prefix", "backend": "minio" }))
}

/// The bucket credentials the App's Node runs with.
fn node_access_key(daemon: &Daemon, app: &str) -> String {
    let (status, view) = daemon.request("GET", &format!("/apps/{app}"), None);
    assert_eq!(status, 200, "{view}");
    let pid = view["nodes"][0]["pid"]
        .as_u64()
        .expect("the App has a Node") as u32;
    let environ = process_environ(pid).expect("read the Node's environment");
    environ
        .iter()
        .find_map(|entry| entry.strip_prefix("AWS_ACCESS_KEY_ID="))
        .expect("the Node holds bucket credentials")
        .to_string()
}

fn daemon(harness: &Harness, bucket: &TestBucket, storage: Option<Value>) -> Daemon {
    harness.daemon_with(
        bucket,
        DaemonConfig {
            storage_credentials: storage,
            ..DaemonConfig::default()
        },
    )
}

#[test]
fn prefix_mode_runs_each_app_on_credentials_confined_to_its_prefix() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let daemon = daemon(&harness, &bucket, prefix_mode());
    daemon.create_app("shop");
    daemon.create_app("shop-2");
    daemon.commit_artifact("shop", greeter("hello"));
    daemon.commit_artifact("shop-2", greeter("howdy"));
    assert_eq!(daemon.app_get("shop", "/"), (200, "hello".into()));
    assert_eq!(daemon.app_get("shop-2", "/"), (200, "howdy".into()));

    let mut users = bucket.scoped_users();
    users.sort();
    let resources = |app: &str| {
        vec![
            format!("arn:aws:s3:::{}/{app}/*", bucket.name),
            format!("arn:aws:s3:::{}", bucket.name),
        ]
    };
    assert_eq!(users.len(), 2, "{users:?}");
    let shop = node_access_key(&daemon, "shop");
    let shop_2 = node_access_key(&daemon, "shop-2");
    assert_ne!(shop, harness.minio.access_key);
    assert_ne!(shop, shop_2);
    for (app, key) in [("shop", &shop), ("shop-2", &shop_2)] {
        let (_, granted) = users
            .iter()
            .find(|(user, _)| user == key)
            .unwrap_or_else(|| panic!("App {app}'s Node holds an unknown key: {users:?}"));
        assert_eq!(granted, &resources(app), "{app}");
    }

    let (status, body) = daemon.request("DELETE", "/apps/shop", None);
    assert_eq!(status, 204, "{body}\n{}", daemon.logs());
    let left: Vec<_> = bucket
        .scoped_users()
        .into_iter()
        .map(|(user, _)| user)
        .collect();
    assert_eq!(left, [shop_2], "the deleted App's credentials are revoked");
    assert_eq!(daemon.app_get("shop-2", "/"), (200, "howdy".into()));
}

#[test]
fn a_restarted_daemon_issues_its_apps_new_credentials() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let data = tempfile::TempDir::new().unwrap();
    let config = || DaemonConfig {
        data_dir: Some(data.path().to_path_buf()),
        storage_credentials: prefix_mode(),
        ..DaemonConfig::default()
    };
    let mut daemon = harness.daemon_with(&bucket, config());
    daemon.create_app("shop");
    daemon.commit_artifact("shop", greeter("hello"));
    let key = node_access_key(&daemon, "shop");
    daemon.stop();

    let daemon = harness.daemon_with(&bucket, config());
    let (_, body) =
        harness::wait_until("the restored App to serve", Duration::from_secs(60), || {
            Some(daemon.app_get("shop", "/")).filter(|(status, _)| *status == 200)
        });
    assert_eq!(body, "hello");
    // The same user, with a secret only the new daemon knows.
    assert_eq!(node_access_key(&daemon, "shop"), key);
    assert_eq!(bucket.scoped_users().len(), 1);
}

#[test]
fn an_app_whose_credentials_fail_the_probe_is_not_created() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    let proxy = harness.proxy();
    let daemon = harness.daemon_with(
        &bucket,
        DaemonConfig {
            endpoint: Some(proxy.endpoint.clone()),
            storage_credentials: prefix_mode(),
            ..DaemonConfig::default()
        },
    );
    // The App's own key can't write its own Prefix.
    proxy.refuse_matching(Some("/shop/organism-credentials-probe"));
    let (status, body) = daemon.request("POST", "/apps", Some(json!({ "name": "shop" })));
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("can't write inside its Prefix")),
        "{body}"
    );
    assert!(
        bucket.scoped_users().is_empty(),
        "failed credentials are revoked"
    );
    let (status, _) = daemon.request("GET", "/apps/shop", None);
    assert_eq!(status, 404);

    proxy.refuse_matching(None);
    daemon.create_app("shop");
    assert_eq!(bucket.scoped_users().len(), 1);
}

#[test]
fn shared_mode_hands_every_app_organismds_own_credentials() {
    let harness = Harness::start();
    let bucket = harness.bucket();
    for storage in [None, Some(json!({ "mode": "shared" }))] {
        let daemon = daemon(&harness, &bucket, storage.clone());
        daemon.create_app("shop");
        assert_eq!(node_access_key(&daemon, "shop"), harness.minio.access_key);
        let warned = daemon
            .logs()
            .contains("every App's Nodes hold organismd's own bucket credentials");
        assert_eq!(warned, storage.is_none(), "{}", daemon.logs());
        let (status, body) = daemon.request("DELETE", "/apps/shop", None);
        assert_eq!(status, 204, "{body}");
    }
    assert!(bucket.scoped_users().is_empty());
}
